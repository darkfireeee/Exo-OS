//! cache.rs — Dedicated demand-paging ELF blob cache to avoid SLUB pressure

use alloc::sync::Arc;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::ExofsError;
use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::syscall::object_store;
use crate::fs::exofs::syscall::blob_names;
use crate::fs::exofs::syscall::epoch_commit::commit_and_wait;
use crate::fs::exofs::syscall::path_resolve::blob_from_path_alone;
use crate::memory::core::AllocError;
use crate::process::lifecycle::exec::ElfLoadError;
use crate::security::integrity_check::system_files;
use spin::Mutex;

use super::registry::register_elf_blob;
use super::trace::{trace_blob, trace_path};

pub const ELF_BLOB_CACHE_SLOTS: usize = 32;

/// One cached ELF blob: path-derived `BlobId`, bytes, and the BLAKE3 of the
/// bytes once it has been asked for (executable identity, network policy).
pub type ElfBlobSlot = (BlobId, Arc<[u8]>, Option<[u8; 32]>);

pub struct ElfBlobCache {
    pub slots: [Option<ElfBlobSlot>; ELF_BLOB_CACHE_SLOTS],
    pub next: usize,
}

static ELF_BLOB_CACHE: Mutex<ElfBlobCache> = Mutex::new(ElfBlobCache {
    slots: [const { None }; ELF_BLOB_CACHE_SLOTS],
    next: 0,
});

/// Bytes of an ELF blob: dedicated ELF cache -> disk (read + hashed ONLY once,
/// then reused for all subsequent page faults).
///
/// FIX #25 (Audit 3.4) — We NO LONGER query `BLOB_CACHE.get()` at all.
/// Reason: each `BLOB_CACHE.get()` writes `last_accessed`/`access_count` onto
/// a SLUB BTreeMap node and can allocate an `Arc<[u8]>` via
/// `materialize_snapshot`. This SLUB pressure during child ELF demand-paging
/// can force the buddy allocator to yield an ambiguous page. By reading
/// directly from `object_store::load_blob_data_if_available`, we eliminate
/// the "persisting class" identified in the audit.
pub fn load_blob_cached(blob_id: &BlobId) -> Result<Arc<[u8]>, AllocError> {
    // 1. Hit in dedicated ELF cache (Arc<[u8]> — no SLUB BTreeMap).
    {
        let cache = ELF_BLOB_CACHE.lock();
        for slot in cache.slots.iter() {
            if let Some((id, arc, _)) = slot.as_ref() {
                if id == blob_id {
                    return Ok(Arc::clone(arc));
                }
            }
        }
    }
    // 2. Miss: direct read from object_store (NO BLOB_CACHE.get()).
    let data = object_store::load_blob_data_if_available(blob_id)
        .map_err(|_| AllocError::InvalidParams)?
        .ok_or(AllocError::InvalidParams)?;
    // Checked at every read: the disk may give something else the second time.
    let digest = system_files::are_checked().then(|| blake3_hash(&data));
    if digest.is_some_and(|digest| !system_files::is_known(&digest)) {
        return Err(AllocError::InvalidParams);
    }
    let arc: Arc<[u8]> = Arc::from(data.into_boxed_slice());
    // 3. Round-robin insertion (re-checks absence to avoid duplicates).
    {
        let mut cache = ELF_BLOB_CACHE.lock();
        let already = cache
            .slots
            .iter()
            .any(|s| s.as_ref().map_or(false, |(id, _, _)| id == blob_id));
        if !already {
            let idx = cache.next % ELF_BLOB_CACHE_SLOTS;
            cache.next = cache.next.wrapping_add(1);
            cache.slots[idx] = Some((blob_id.clone(), Arc::clone(&arc), digest));
        }
    }
    Ok(arc)
}

/// BLAKE3 of the exact bytes in `data` (the executable identity used by the
/// network policy). Memoised in the cache slot that holds these same bytes, so a
/// binary is hashed once per cache residency, not once per `execve`.
pub fn image_identity(blob_id: &BlobId, data: &Arc<[u8]>) -> [u8; 32] {
    {
        let cache = ELF_BLOB_CACHE.lock();
        for slot in cache.slots.iter().flatten() {
            if &slot.0 == blob_id && Arc::ptr_eq(&slot.1, data) {
                if let Some(hash) = slot.2 {
                    return hash;
                }
            }
        }
    }
    // Hash outside the lock: a large binary must not stall other loaders.
    let hash = blake3_hash(data);
    let mut cache = ELF_BLOB_CACHE.lock();
    for slot in cache.slots.iter_mut().flatten() {
        if &slot.0 == blob_id && Arc::ptr_eq(&slot.1, data) {
            slot.2 = Some(hash);
        }
    }
    hash
}

/// Finds the blob of a program through the directories, like every other access to a
/// file: a renamed or recreated program does not have the blob its path would suggest.
pub fn resolve_blob_id(path_bytes: &[u8]) -> Result<BlobId, ElfLoadError> {
    use crate::syscall::fs_bridge::{is_fs_ready, path_entry, resolve_path_with_symlinks, FsBridgeError};

    if is_fs_ready() {
        match resolve_path_with_symlinks(path_bytes, true, false).and_then(|path| path_entry(&path)) {
            Ok((blob_id, _)) => return Ok(blob_id),
            Err(FsBridgeError::NotFound) => return Err(ElfLoadError::NotFound),
            Err(FsBridgeError::PermDenied) => return Err(ElfLoadError::PermissionDenied),
            // A directory on the way cannot be read. The programs of the system image
            // still have the blob derived from their path: let the system start.
            Err(_) => {}
        }
    }
    blob_from_path_alone(path_bytes).map_err(|_| {
        trace_path(
            b"elf: resolve failed ",
            core::str::from_utf8(path_bytes).unwrap_or("<non-utf8>"),
        );
        ElfLoadError::NotFound
    })
}

/// Finds a program and registers it as started. From then on its file never changes (see
/// `fs_bridge::blob_to_change`), because its pages are read from the disk when needed.
///
/// A program not saved yet is saved first, for the same reason.
pub fn start_program(path_bytes: &[u8]) -> Result<(BlobId, u64), ElfLoadError> {
    // Nobody may replace or change the file between the search and the registration.
    let _names = blob_names::lock_names();
    let blob_id = resolve_blob_id(path_bytes)?;
    if !is_saved(&blob_id)? {
        // Its result covers every other file too: only this one matters here.
        let result = commit_and_wait();
        if !is_saved(&blob_id)? {
            trace_blob(b"elf: cannot save ", &blob_id);
            return Err(match result {
                Err(ExofsError::NoMemory) => ElfLoadError::OutOfMemory,
                _ => ElfLoadError::NotFound,
            });
        }
    }
    let file_id = register_elf_blob(blob_id).ok_or(ElfLoadError::OutOfMemory)?;
    Ok((blob_id, file_id))
}

/// True if the disk holds the current content of a program.
fn is_saved(blob_id: &BlobId) -> Result<bool, ElfLoadError> {
    let on_disk = object_store::lookup_mapping(blob_id)
        .map_err(|_| ElfLoadError::NotFound)?
        .is_some();
    Ok(on_disk && !BLOB_CACHE.is_dirty(blob_id))
}

/// Reads the full content of a blob from ExoFS disk.
///
/// FIX #25 (Audit 3.4) — We NO LONGER query `BLOB_CACHE.get()` at all.
pub fn read_blob_from_cache(blob_id: &BlobId) -> Result<Arc<[u8]>, ElfLoadError> {
    trace_blob(b"elf: cache read ", blob_id);
    load_blob_cached(blob_id).map_err(|_| {
        // The file was found before: with a signed system, its content is refused.
        if system_files::are_checked() { not_signed() } else { ElfLoadError::NotFound }
    })
}

/// Tells `exo_shield` who has tried to start a program that is not on the signed list.
fn not_signed() -> ElfLoadError {
    use crate::security::shield_feed::{file_refusal, file_refused, severity};
    file_refused(crate::syscall::fast_path::syscall_current_pid(), file_refusal::NOT_SIGNED, severity::HIGH);
    ElfLoadError::PermissionDenied
}

/// Bytes and identity of the program at `path`, if it may run there.
pub fn read_program(path: &[u8], blob_id: &BlobId) -> Result<(Arc<[u8]>, [u8; 32]), ElfLoadError> {
    let data = read_blob_from_cache(blob_id)?;
    let identity = image_identity(blob_id, &data);
    if !system_files::may_run(path, &identity) {
        trace_blob(b"elf: not a signed program: ", blob_id);
        return Err(not_signed());
    }
    Ok((data, identity))
}

/// The signed list of the programs of the system, as it is on the disk.
pub fn read_system_list() -> Option<alloc::vec::Vec<u8>> {
    let blob_id = resolve_blob_id(exo_verity::system_list::LIST_PATH.as_bytes()).ok()?;
    object_store::load_blob_data_if_available(&blob_id).ok()?
}
