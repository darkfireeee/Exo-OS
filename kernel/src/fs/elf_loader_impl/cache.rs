//! cache.rs — The content of the programs, from the disk to the areas of memory that show it

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::ExofsError;
use crate::fs::exofs::core::blob_id::blake3_hash_in_pieces;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::store;
use crate::fs::exofs::syscall::blob_names;
use crate::fs::exofs::syscall::saving::save_and_wait;
use crate::fs::exofs::syscall::path_resolve::blob_from_path_alone;
use crate::memory::core::PAGE_SIZE;
use crate::memory::virt::vma::FilePages;
use crate::process::lifecycle::exec::ElfLoadError;
use crate::security::integrity_check::system_files;
use crate::syscall::fast_path::syscall_current_pid;
use crate::syscall::fs_bridge;
use spin::Mutex;

use super::trace::{trace_blob, trace_path};

/// The bytes of a program, and their BLAKE3: its identity for the network policy.
#[derive(Clone)]
pub struct Image {
    pub bytes: Arc<Vec<u8>>,
    pub identity: [u8; 32],
}

/// The last programs read, to start them again without the disk.
struct Recent {
    slots: [Option<(BlobId, Image)>; 32],
    next: usize,
}

static RECENT: Mutex<Recent> = Mutex::new(Recent { slots: [const { None }; 32], next: 0 });

/// The content of a program or of a library on the disk, `None` if it is not there or not on the signed list.
///
/// Read around the cache: programs are large, and it would keep them twice.
pub fn load_image(blob_id: &BlobId) -> Option<Image> {
    let known = |recent: &Recent| recent.slots.iter().flatten().find(|(id, _)| id == blob_id).map(|(_, image)| image.clone());
    if let Some(image) = known(&RECENT.lock()) {
        return Some(image);
    }
    let bytes = store::saved_content(blob_id).ok()??;
    // Checked at every read: the disk may give something else the second time.
    let identity = blake3_hash_in_pieces(&bytes, || {
        crate::exophoenix::stall_watch::still_working();
        // Whoever starts a program has the names, that others wait for by sleeping.
        crate::scheduler::core::switch::make_room(1);
    });
    if !system_files::is_known(&identity) {
        return None;
    }
    let image = Image { bytes: Arc::try_new(bytes).ok()?, identity };
    let mut recent = RECENT.lock();
    if known(&recent).is_none() {
        let slot = recent.next % recent.slots.len();
        recent.next = slot + 1;
        recent.slots[slot] = Some((*blob_id, image.clone()));
    }
    Some(image)
}

/// The content of this file is about to change.
pub fn forget_image(blob_id: &BlobId) {
    RECENT.lock().slots.iter_mut().filter(|slot| slot.as_ref().is_some_and(|(id, _)| id == blob_id)).for_each(|slot| *slot = None);
}

/// A program as it was when it started. The areas of memory of its processes keep it: it never changes for them,
/// whatever happens to the file.
pub struct StartedProgram {
    pub blob_id: BlobId,
    pub image: Image,
}

/// The programs that run.
static RUNNING: Mutex<BTreeMap<BlobId, Weak<StartedProgram>>> = Mutex::new(BTreeMap::new());

/// True if a process runs this program. A new version of the file then gets another blob: see
/// `fs_bridge::blob_to_change`.
pub fn is_running(blob_id: &BlobId) -> bool {
    RUNNING.lock().get(blob_id).is_some_and(|program| program.strong_count() != 0)
}

#[cfg(test)]
pub fn forget_all() {
    RUNNING.lock().clear();
    RECENT.lock().slots = [const { None }; 32];
}

/// A part of the file of a program, as its header describes it.
pub struct ProgramPart {
    pub program: Arc<StartedProgram>,
    /// Bytes of the file that are in this part. The others are 0.
    pub start: usize,
    pub end: usize,
}

impl FilePages for ProgramPart {
    fn fill(&self, offset: u64, page: &mut [u8; PAGE_SIZE]) {
        page.fill(0);
        let Ok(offset) = usize::try_from(offset) else { return };
        let bytes = &self.program.image.bytes;
        let from = offset.max(self.start);
        let to = offset.saturating_add(PAGE_SIZE).min(self.end).min(bytes.len());
        if from < to {
            page[from - offset..to - offset].copy_from_slice(&bytes[from..to]);
        }
    }
}

/// The path of a program without its links, and its blob: found through the directories, like every other access to a
/// file. A renamed or recreated program does not have the blob that its path would suggest.
pub fn resolve_program(path: &[u8]) -> Result<(Vec<u8>, BlobId), ElfLoadError> {
    use fs_bridge::{find_path, is_fs_ready, FsBridgeError};

    if is_fs_ready() {
        // What the tree answers is the answer. One exception: a signed system whose directory cannot be read still
        // starts the programs of its image, that are found by their path and checked against the signed list.
        match find_path(path, true).and_then(|found| Ok((found.existing()?.0, found.path))).map(|(blob, path)| (path, blob)) {
            Ok(found) => return Ok(found),
            Err(FsBridgeError::Io) if system_files::are_checked() => {}
            Err(FsBridgeError::PermDenied) => return Err(ElfLoadError::PermissionDenied),
            Err(_) => return Err(ElfLoadError::NotFound),
        }
    }
    blob_from_path_alone(path).map(|blob| (path.to_vec(), blob)).map_err(|_| {
        trace_path(b"elf: resolve failed ", core::str::from_utf8(path).unwrap_or("<non-utf8>"));
        ElfLoadError::NotFound
    })
}

/// Finds a program for the current process, if it may start it. Also returns its path, without links.
///
/// A program not saved yet is saved first: what runs is what the disk has.
pub fn start_program(path: &[u8]) -> Result<(Arc<StartedProgram>, Vec<u8>), ElfLoadError> {
    let pid = syscall_current_pid();
    // The content changes between the look and the start: rare, or an attack that would go on.
    for _ in 0..3 {
        if let Some(started) = start_if_known(path, pid)? {
            return Ok(started);
        }
    }
    Err(ElfLoadError::Busy)
}

/// `None`: the file has changed since somebody has looked at it.
fn start_if_known(path: &[u8], pid: u32) -> Result<Option<(Arc<StartedProgram>, Vec<u8>)>, ElfLoadError> {
    use crate::security::activity::files::{self, Known};
    // With a signed system, the list of programs says it all. Otherwise somebody has to look at those of people, and the
    // other programs do not wait for it.
    let stranger = {
        let _names = blob_names::lock_names();
        let found = resolve_program(path)?;
        Some(found).filter(|(_, blob)| !system_files::are_checked() && !fs_bridge::rights::came_with_the_system(blob))
    };
    let known = stranger.as_ref().map(|(path, blob)| files::may_start(path, blob, pid));
    match known {
        Some(Known::Refused) => return Err(ElfLoadError::PermissionDenied),
        Some(Known::BeingWritten) => return Err(ElfLoadError::Busy),
        Some(Known::Clean | Known::Nothing) | None => {}
    }
    // Nobody may replace or change the file between the search and the start.
    let _names = blob_names::lock_names();
    let (path, blob_id) = resolve_program(path)?;
    if stranger.is_some_and(|(_, blob)| blob != blob_id) {
        return Err(ElfLoadError::Busy);
    }
    if known == Some(Known::Clean) && !files::is_clean(&blob_id) {
        return Ok(None);
    }
    fs_bridge::check_start(&path, &blob_id, pid).map_err(|_| ElfLoadError::PermissionDenied)?;
    if let Some(program) = RUNNING.lock().get(&blob_id).and_then(Weak::upgrade) {
        let is_allowed = system_files::may_run(&path, &program.image.identity);
        return if is_allowed { Ok(Some((program, path))) } else { Err(not_signed(&blob_id)) };
    }
    if files::is_being_written(&blob_id) {
        return Err(ElfLoadError::Busy);
    }
    // What was written through the memory of a program that has ended may not be in the file yet: what starts is what was read.
    fs_bridge::sync_shared_frames_to_blob(&blob_id).map_err(|_| ElfLoadError::OutOfMemory)?;
    if !is_saved(&blob_id)? {
        // Its result covers every other file too: only this one matters here.
        let result = save_and_wait();
        if !is_saved(&blob_id)? {
            trace_blob(b"elf: cannot save ", &blob_id);
            return Err(match result {
                Err(ExofsError::NoMemory) => ElfLoadError::OutOfMemory,
                _ => ElfLoadError::NotFound,
            });
        }
    }
    trace_blob(b"elf: read ", &blob_id);
    // The file was found: with a signed system, it is its content that is refused.
    let refused = || if system_files::are_checked() { not_signed(&blob_id) } else { ElfLoadError::NotFound };
    let image = load_image(&blob_id).ok_or_else(refused)?;
    if !system_files::may_run(&path, &image.identity) {
        return Err(not_signed(&blob_id));
    }
    let program = Arc::new(StartedProgram { blob_id, image });
    let mut running = RUNNING.lock();
    running.retain(|_, program| program.strong_count() != 0);
    running.insert(blob_id, Arc::downgrade(&program));
    Ok(Some((program, path)))
}

/// True if the disk holds the current content of a program.
fn is_saved(blob_id: &BlobId) -> Result<bool, ElfLoadError> {
    let on_disk = store::has(blob_id).map_err(|_| ElfLoadError::NotFound)?;
    Ok(on_disk && !BLOB_CACHE.is_dirty(blob_id))
}

/// Tells `exo_shield` who has tried to start a program that is not on the signed list.
fn not_signed(blob_id: &BlobId) -> ElfLoadError {
    use crate::security::shield_feed::{file_refusal, file_refused, severity};
    trace_blob(b"elf: not a signed program: ", blob_id);
    file_refused(syscall_current_pid(), file_refusal::NOT_SIGNED, severity::HIGH);
    ElfLoadError::PermissionDenied
}

/// The signed list of the programs of the system, as it is on the disk.
pub fn read_system_list() -> Option<Vec<u8>> {
    let (_, blob_id) = resolve_program(exo_verity::system_list::LIST_PATH.as_bytes()).ok()?;
    store::saved_content(&blob_id).ok()?
}
