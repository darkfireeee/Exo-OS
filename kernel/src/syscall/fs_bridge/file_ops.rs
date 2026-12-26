//! # syscall/fs_bridge/file_ops.rs

#![allow(unused_imports)]
use super::*;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::mem::size_of;
use spin::Mutex;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::{blob_load, blob_names, object_store};
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};

#[inline]
pub fn blob_len(blob_id: &BlobId) -> crate::fs::exofs::core::ExofsResult<usize> {
    if let Some(len) = BLOB_CACHE.len(blob_id) {
        return Ok(len);
    }
    Ok(object_store::persisted_size(blob_id)?.map_or(0, |len| len as usize))
}

#[inline]
pub fn ensure_blob_exists(blob_id: BlobId) -> Result<(), FsBridgeError> {
    blob_load::load_or_create(blob_id).map_err(exofs_to_bridge_error)
}

/// `ESPIPE` for a pipe, a socket, an `eventfd`…: what the kernel keeps for them must not be read or written as a file.
fn refuse_stream(blob_id: &BlobId) -> Result<(), FsBridgeError> {
    if KernelFdKind::classify(*blob_id).is_stream() { Err(FsBridgeError::IllegalSeek) } else { Ok(()) }
}

#[inline]
pub fn snapshot_blob(blob_id: &BlobId) -> Result<Vec<u8>, FsBridgeError> {
    blob_load::content(blob_id)
        .map_err(exofs_to_bridge_error)?
        .map(|data| data.to_vec())
        .ok_or(FsBridgeError::NotFound)
}

#[inline]
pub fn resize_regular_blob(blob_id: BlobId, length: u64) -> Result<(), FsBridgeError> {
    refuse_stream(&blob_id)?;
    if length > i64::MAX as u64 || length > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }

    ensure_blob_exists(blob_id)?;
    if blob_is_directory_by_id(&blob_id) {
        return Err(FsBridgeError::IsDir);
    }

    // S5A: Enforce `memfd` seals (`F_SEAL_SHRINK`, `F_SEAL_GROW`, `F_SEAL_WRITE`) and
    // structurally block shrinking a `memfd` that is currently `MAP_SHARED` by another
    // process (prevents SIGBUS DoS against `fb_server` / `exo_compositor`).
    if is_pseudo_blob(&blob_id, PSEUDO_MEMFD_TAG) {
        let cur_len = blob_len(&blob_id).map_err(exofs_to_bridge_error)? as u64;
        let seals = get_memfd_seals(&blob_id);
        if (seals & F_SEAL_WRITE) != 0 && length != cur_len {
            return Err(FsBridgeError::OpNotPermitted);
        }
        if length < cur_len {
            if (seals & F_SEAL_SHRINK) != 0 {
                return Err(FsBridgeError::OpNotPermitted);
            }
            let caller_pid = crate::syscall::fast_path::syscall_current_pid();
            let shared_by_other = SHARED_BLOB_FRAMES.lock().of(&blob_id).any(|p| {
                p.multi_mapped || (p.first_mapper_pid != 0 && p.first_mapper_pid != caller_pid)
            });
            if shared_by_other {
                return Err(FsBridgeError::OpNotPermitted);
            }
        }
        if length > cur_len && (seals & F_SEAL_GROW) != 0 {
            return Err(FsBridgeError::OpNotPermitted);
        }
    }

    blob_load::set_size(blob_id, length as usize).map_err(exofs_to_bridge_error)?;
    cut_shared_frames(&blob_id, length as usize);
    Ok(())
}

#[derive(Clone, Copy)]
pub struct SharedBlobPage {
    pub blob_id: BlobId,
    pub page_idx: u64,
    pub frame: crate::memory::core::Frame,
    pub first_mapper_pid: u32,
    pub multi_mapped: bool,
    /// How many areas show it. Without any, it goes back to the machine.
    pub users: u32,
}

/// Pages of a file that an area of a program shows. The last one lets them go.
struct PagesInUse {
    blob: BlobId,
    first: u64,
    count: u64,
}

/// Pages that nobody uses any more: they are written in their file, then given back, by the next one who maps a file or saves.
static UNUSED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Files whose pages somebody is reading, without the table: these pages stay.
static BEING_SAVED: Mutex<Vec<BlobId>> = Mutex::new(Vec::new());

struct Saving(BlobId);

impl Drop for Saving {
    fn drop(&mut self) {
        let mut all = BEING_SAVED.lock();
        if let Some(place) = all.iter().position(|blob| *blob == self.0) {
            all.swap_remove(place);
        }
    }
}

impl Drop for PagesInUse {
    fn drop(&mut self) {
        let mut table = SHARED_BLOB_FRAMES.lock();
        for (_, page) in table.0.range_mut((self.blob, self.first)..(self.blob, self.first + self.count)) {
            page.users = page.users.saturating_sub(1);
            if page.users == 0 {
                UNUSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
        }
    }
}

impl crate::memory::virt::vma::FilePages for PagesInUse {
    /// Never asked: an area that is shared has all its pages from the start.
    fn fill(&self, offset: u64, page: &mut [u8; 4096]) {
        page.fill(0);
        if let Ok(bytes) = read_with_memory(&self.blob, offset as usize, page.len()) {
            page[..bytes.len()].copy_from_slice(&bytes);
        }
    }
}

/// Gives back the pages that no program shows any more. What was written in them is in the file first.
fn let_go_of_unused_pages() {
    use core::sync::atomic::Ordering;
    if UNUSED.load(Ordering::Relaxed) == 0 {
        return;
    }
    UNUSED.store(0, Ordering::Relaxed);
    let mut blobs: Vec<BlobId> = Vec::new();
    for page in SHARED_BLOB_FRAMES.lock().0.values().filter(|page| page.users == 0) {
        // In the order of the files.
        if blobs.last() != Some(&page.blob_id) && blobs.try_reserve(1).is_ok() {
            blobs.push(page.blob_id);
        }
    }
    for blob in blobs {
        // Without its file, a page has no content that anybody could ask for.
        let is_gone = matches!(blob_len(&blob), Err(ExofsError::BlobNotFound));
        if !is_gone && sync_shared_frames_to_blob(&blob).is_err() {
            // Not written: it stays, until the next time.
            UNUSED.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let mut table = SHARED_BLOB_FRAMES.lock();
        if BEING_SAVED.lock().contains(&blob) {
            UNUSED.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let unused: Vec<u64> = table.of(&blob).filter(|page| page.users == 0).map(|page| page.page_idx).collect();
        for page in unused.iter().filter_map(|&index| table.0.remove(&(blob, index))) {
            // One page, taken alone: the allocator has no reason to refuse it.
            let _is_back = crate::memory::physical::allocator::buddy::free_pages(page.frame, 0).is_ok();
        }
    }
}

/// Pages of files that programs show in their memory, by file and by place. There may be as many as the machine has: nothing
/// goes through all of them for one file.
pub struct SharedFrames(BTreeMap<(BlobId, u64), SharedBlobPage>);

pub static SHARED_BLOB_FRAMES: Mutex<SharedFrames> = Mutex::new(SharedFrames(BTreeMap::new()));

impl SharedFrames {
    /// Those of one file, the first one first.
    pub fn of(&self, blob: &BlobId) -> impl Iterator<Item = &SharedBlobPage> {
        self.0.range((*blob, 0)..=(*blob, u64::MAX)).map(|(_, page)| page)
    }

    pub fn has_any_of(&self, blob: &BlobId) -> bool {
        self.of(blob).next().is_some()
    }

    #[cfg(test)]
    pub fn add(&mut self, page: SharedBlobPage) {
        self.0.insert((page.blob_id, page.page_idx), page);
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Kernel address of the first byte of a physical page.
#[cfg(not(test))]
fn page_address(frame: crate::memory::core::Frame) -> *mut u8 {
    crate::memory::core::phys_to_virt(frame.start_address()).as_u64() as *mut u8
}

/// Unit tests have no physical memory: the frame holds the address of an ordinary page.
#[cfg(test)]
fn page_address(frame: crate::memory::core::Frame) -> *mut u8 {
    frame.start_address().as_u64() as *mut u8
}

pub fn get_or_alloc_shared_blob_frame(
    blob_id: BlobId,
    page_idx: u64,
    mapper_pid: u32,
) -> Result<crate::memory::core::Frame, crate::memory::virt::mmap::MmapError> {
    use crate::memory::virt::mmap::MmapError;

    let offset = (page_idx as usize).saturating_mul(4096);
    let (mut table, content) = loop {
        // Before the lock is taken, since it may take long.
        let exists = blob_load::load_into_cache(&blob_id).map_err(|_| MmapError::AllocFailed)?;
        let mut table = SHARED_BLOB_FRAMES.lock();
        if let Some(entry) = table.0.get_mut(&(blob_id, page_idx)) {
            if mapper_pid != 0 && entry.first_mapper_pid != 0 && entry.first_mapper_pid != mapper_pid {
                entry.multi_mapped = true;
            } else if entry.first_mapper_pid == 0 {
                entry.first_mapper_pid = mapper_pid;
            }
            entry.users += 1;
            return Ok(entry.frame);
        }
        // Under the lock: a `write` made from now on also updates the page. An error stops
        // here, because a page of zeros would later be written back into the file.
        match BLOB_CACHE.read_at(&blob_id, offset, 4096) {
            Ok(content) => break (table, content),
            // Left the cache just after it was loaded: again.
            Err(ExofsError::BlobNotFound) if exists => {}
            Err(ExofsError::BlobNotFound) => break (table, Vec::new()),
            Err(_) => return Err(MmapError::AllocFailed),
        }
    };

    let frame = crate::memory::physical::allocator::buddy::alloc_pages(
        0,
        crate::memory::AllocFlags::ZEROED,
    )
    .map_err(|_| crate::memory::virt::mmap::MmapError::AllocFailed)?;

    if !content.is_empty() {
        // SAFETY: `page_address` points to a freshly allocated 4 KiB frame in the physmap.
        unsafe {
            core::ptr::copy_nonoverlapping(content.as_ptr(), page_address(frame), content.len().min(4096));
        }
    }

    table.0.insert((blob_id, page_idx), SharedBlobPage {
        blob_id,
        page_idx,
        frame,
        first_mapper_pid: mapper_pid,
        multi_mapped: false,
        users: 1,
    });
    Ok(frame)
}

/// Brings into a file what programs changed through its shared mappings. Bytes past the
/// end of the file are not part of it.
pub fn sync_shared_frames_to_blob(blob_id: &BlobId) -> Result<(), FsBridgeError> {
    let (pages, _saving) = {
        let table = SHARED_BLOB_FRAMES.lock();
        let mut pages: Vec<(u64, crate::memory::core::Frame)> = Vec::new();
        for page in table.of(blob_id) {
            pages.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
            pages.push((page.page_idx, page.frame));
        }
        if pages.is_empty() {
            return Ok(());
        }
        // Said before the table is free: from then on, somebody else may look for pages to give back.
        let mut all = BEING_SAVED.lock();
        all.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
        all.push(*blob_id);
        (pages, Saving(*blob_id))
    };
    let len = blob_len(blob_id).map_err(exofs_to_bridge_error)?;
    for (page_idx, frame) in pages {
        let start = (page_idx as usize).saturating_mul(4096);
        if start >= len {
            continue;
        }
        // SAFETY: a pinned 4 KiB physical frame, mapped in the kernel physmap.
        let page = unsafe { core::slice::from_raw_parts(page_address(frame), 4096) };
        let page = &page[..(len - start).min(4096)];
        let current =
            blob_load::read_at(blob_id, start, page.len()).map_err(exofs_to_bridge_error)?;
        // Writing it anyway would make every mapped file look changed at each save.
        if current != page {
            blob_load::write_at(*blob_id, start, page).map_err(exofs_to_bridge_error)?;
        }
    }
    Ok(())
}

/// A small part of a file with what programs have changed in it through their memory, that is not in the file yet.
pub fn read_with_memory(blob_id: &BlobId, offset: usize, count: usize) -> Result<Vec<u8>, FsBridgeError> {
    let mut bytes = blob_load::read_at(blob_id, offset, count).map_err(exofs_to_bridge_error)?;
    let first = (offset / 4096) as u64;
    let last = (offset.saturating_add(count) / 4096) as u64;
    for (_, page) in SHARED_BLOB_FRAMES.lock().0.range((*blob_id, first)..=(*blob_id, last)) {
        let start = (page.page_idx as usize).saturating_mul(4096);
        let (from, to) = (start.max(offset), (start.saturating_add(4096)).min(offset + bytes.len()));
        if from < to {
            // SAFETY: a pinned 4 KiB physical frame, mapped in the kernel physmap; the copy stays inside of it.
            let changed = unsafe { core::slice::from_raw_parts(page_address(page.frame).add(from - start), to - from) };
            bytes[from - offset..to - offset].copy_from_slice(changed);
        }
    }
    Ok(bytes)
}

/// Same for every file, before a save. Pseudo files are never saved. A file that cannot
/// be brought up to date does not prevent the others: the error is returned at the end.
pub fn sync_all_shared_frames() -> Result<(), FsBridgeError> {
    let_go_of_unused_pages();
    let mut blobs: Vec<BlobId> = Vec::new();
    {
        let table = SHARED_BLOB_FRAMES.lock();
        for page in table.0.values().filter(|p| !p.blob_id.is_volatile()) {
            // In the order of the files.
            if blobs.last() != Some(&page.blob_id) {
                blobs.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
                blobs.push(page.blob_id);
            }
        }
    }
    blobs
        .iter()
        .map(sync_shared_frames_to_blob)
        .fold(Ok(()), |all, one| all.and(one))
}

/// Clears what lies past the new end of a file in its shared mappings: otherwise the old
/// content would come back if the file gets longer again.
pub fn cut_shared_frames(blob_id: &BlobId, len: usize) {
    let table = SHARED_BLOB_FRAMES.lock();
    for page in table.of(blob_id) {
        let start = (page.page_idx as usize).saturating_mul(4096);
        let keep = len.saturating_sub(start).min(4096);
        // SAFETY: a pinned 4 KiB physical frame, mapped in the kernel physmap; `keep` is
        // at most its size.
        unsafe { core::ptr::write_bytes(page_address(page.frame).add(keep), 0, 4096 - keep) };
    }
}

pub fn sync_blob_write_to_shared_frames(blob_id: &BlobId, start: usize, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let end = start.saturating_add(bytes.len());
    let table = SHARED_BLOB_FRAMES.lock();
    let (first, last) = ((start / 4096) as u64, (end / 4096) as u64);
    for (_, entry) in table.0.range((*blob_id, first)..=(*blob_id, last)) {
        let page_start = (entry.page_idx as usize).saturating_mul(4096);
        let page_end = page_start.saturating_add(4096);
        let overlap_start = start.max(page_start);
        let overlap_end = end.min(page_end);
        if overlap_start < overlap_end {
            let src_off = overlap_start - start;
            let dst_off = overlap_start - page_start;
            let copy_len = overlap_end - overlap_start;
            // SAFETY: `dst_off + copy_len` is within the 4 KiB frame in the kernel physmap.
            unsafe {
                let dst = page_address(entry.frame).add(dst_off);
                core::ptr::copy_nonoverlapping(bytes[src_off..].as_ptr(), dst, copy_len);
            }
        }
    }
}

/// Verifies Zero-Trust execution integrity (`S2`) for a file-backed `mmap(..., PROT_EXEC)` request.
fn verify_file_exec_mapping(blob_id: &BlobId, prot: u32, pid: u32) -> Result<(), crate::memory::virt::mmap::MmapError> {
    use crate::fs::elf_loader_impl::cache::load_image;
    use crate::memory::virt::mmap::MmapError;
    use crate::security::integrity_check::system_files;

    let deny = |reason: u32| -> Result<(), MmapError> {
        let oid = inode_from_blob_id(blob_id);
        crate::security::exoledger::exo_ledger_append(
            crate::security::exoledger::ActionTag::AccessDenied { oid, rights: prot },
        );
        crate::security::shield_feed::push_event(
            pid,
            crate::security::shield_feed::event_type::MEMORY,
            crate::security::shield_feed::severity::HIGH,
            reason,
            oid,
            prot as u64,
        );
        Err(MmapError::PermissionDenied)
    };

    // Never execute anonymous in-memory blobs (memfd/pipe/socket).
    if is_pseudo_blob(blob_id, PSEUDO_MEMFD_TAG)
        || is_pseudo_blob(blob_id, PSEUDO_PIPE_TAG)
        || is_pseudo_blob(blob_id, PSEUDO_SOCKET_TAG)
    {
        return deny(0xE001);
    }

    let policy = blob_exec_policy_flags(blob_id);
    // Reject files coming from external `noexec` mounts (e.g., `/mnt/usb`).
    if (policy & BLOB_EXEC_NOEXEC_MOUNT) != 0 {
        return deny(0xE002);
    }

    // Reject unsigned / runtime-written files or files outside verified read-only system trees.
    let untrusted_file = (policy & BLOB_EXEC_WRITTEN_RUNTIME) != 0
        || (policy & BLOB_EXEC_TRUSTED_SYSTEM) == 0;
    if untrusted_file {
        return deny(0xE003);
    }

    // A signed system only has signed libraries. Reading one checks it.
    if system_files::are_checked() && load_image(blob_id).is_none() {
        return deny(0xE005);
    }

    // Enforce ExoSeal trust chain when verified at boot.
    if crate::security::is_chain_verified() {
        if crate::security::check_chain_of_trust().is_err() {
            #[cfg(feature = "strict_exec_signatures")]
            {
                return deny(0xE004);
            }
            #[cfg(not(feature = "strict_exec_signatures"))]
            {
                let oid = inode_from_blob_id(blob_id);
                crate::security::exoledger::exo_ledger_append(
                    crate::security::exoledger::ActionTag::AccessDenied { oid, rights: prot },
                );
            }
        }
    }

    Ok(())
}

/// Maps a file or `memfd` descriptor into the current process's virtual address space.
pub fn fs_mmap_file(
    addr: u64,
    len: usize,
    prot: u32,
    flags: u32,
    fd: u32,
    off: u64,
    pid: u32,
) -> Result<usize, crate::memory::virt::mmap::MmapError> {
    use crate::memory::virt::mmap::{
        do_mmap, do_mmap_shared_frames, do_mprotect, do_mprotect_verified_file_exec, do_munmap, mark_copy_of_file,
        MmapError,
    };

    if prot & !0x7 != 0 {
        return Err(MmapError::InvalidAddress);
    }
    if (prot & 0x2) != 0 && (prot & 0x4) != 0 {
        return Err(MmapError::PermissionDenied);
    }
    if (off & 0xFFF) != 0 {
        return Err(MmapError::InvalidAddress);
    }
    let resolved = resolve_fd(pid, fd).map_err(|_| MmapError::InvalidAddress)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(|_| MmapError::InvalidAddress)?;
    if removable::opened(&entry.blob_id).is_some() {
        // A stick is pulled out at any time, and nothing on it may be executed.
        return Err(MmapError::PermissionDenied);
    }
    if !open_flags::can_read(entry.flags) {
        return Err(MmapError::PermissionDenied);
    }
    // S5A: a write-sealed `memfd` is read-only, whatever the descriptor. The mapping keeps
    // this right: `mprotect` cannot add it later.
    let sealed = is_pseudo_blob(&entry.blob_id, PSEUDO_MEMFD_TAG)
        && (get_memfd_seals(&entry.blob_id) & F_SEAL_WRITE) != 0;
    let may_write = open_flags::can_write(entry.flags) && !sealed;
    if (flags & 0x01) != 0 && (prot & 0x02) != 0 && !may_write {
        return Err(MmapError::PermissionDenied);
    }

    // S2: Verify file signature / trust policy on every executable mapping (`PROT_EXEC`).
    if (prot & 0x4) != 0 {
        verify_file_exec_mapping(&entry.blob_id, prot, pid)?;
    }

    if KernelFdKind::classify(entry.blob_id).is_stream() {
        return Err(MmapError::InvalidAddress);
    }

    let n_pages = (len + 4095) / 4096;
    if flags & 0x01 != 0 {
        let mut frames = Vec::new();
        frames
            .try_reserve_exact(n_pages)
            .map_err(|_| MmapError::AllocFailed)?;
        let_go_of_unused_pages();
        let mut in_use = PagesInUse { blob: entry.blob_id, first: off / 4096, count: 0 };
        for i in 0..n_pages {
            frames.push(get_or_alloc_shared_blob_frame(entry.blob_id, in_use.first + i as u64, pid)?);
            in_use.count += 1;
        }
        let in_use = alloc::sync::Arc::try_new(in_use).map_err(|_| MmapError::AllocFailed)?;
        if let Some(was) = entry.was.filter(|_| may_write) {
            use crate::security::activity::{mapped, shape::Shape};
            mapped(entry.blob_id, Shape::from_number(was), pid);
        }
        return do_mmap_shared_frames(addr, len, prot, flags, &frames, in_use, may_write);
    }

    // MAP_PRIVATE file-backed mapping: map anonymous pages temporarily writable, populate from file,
    // then apply strict requested protections (`PROT_NONE` / `PROT_READ` / `PROT_READ|PROT_EXEC`).
    sync_shared_frames_to_blob(&entry.blob_id).map_err(|_| MmapError::AllocFailed)?;
    ensure_blob_exists(entry.blob_id).map_err(|_| MmapError::AllocFailed)?;
    let temp_prot = prot | 0x2; // Ensure writable during initial file copy
    let va = do_mmap(addr, len, temp_prot & 0x3, flags | 0x20, -1, 0)?;
    // An unreadable file must not look like a file full of zeros.
    if let Err(err) = copy_blob_to_user(&entry.blob_id, off as usize, va as u64, len) {
        let _ = do_munmap(va as u64, len);
        return Err(match err {
            FsBridgeError::Fault => MmapError::InvalidAddress,
            _ => MmapError::AllocFailed,
        });
    }
    if let Err(err) = mark_copy_of_file(va as u64, prot & 0x2 != 0) {
        let _ = do_munmap(va as u64, len);
        return Err(err);
    }
    if prot != (temp_prot & 0x3) {
        let res = if (prot & 0x4) != 0 {
            do_mprotect_verified_file_exec(va as u64, len, prot)
        } else {
            do_mprotect(va as u64, len, prot)
        };
        if let Err(err) = res {
            let _ = do_munmap(va as u64, len);
            return Err(err);
        }
    }
    Ok(va)
}

/// Copies up to `count` bytes of a blob to a program, in steps: a large read does not need
/// one buffer of the same size. Returns the length copied, less than `count` at the end of
/// the blob.
pub(crate) fn copy_blob_to_user(
    blob_id: &BlobId,
    offset: usize,
    dst: u64,
    count: usize,
) -> Result<usize, FsBridgeError> {
    const STEP: usize = 1024 * 1024;
    let mut done = 0usize;
    while done < count {
        let at = offset.checked_add(done).ok_or(FsBridgeError::Invalid)?;
        let step = (count - done).min(STEP);
        let data = blob_load::read_at(blob_id, at, step).map_err(exofs_to_bridge_error)?;
        if !data.is_empty() {
            copy_to_user((dst + done as u64) as *mut u8, data.as_ptr(), data.len())
                .map_err(|_| FsBridgeError::Fault)?;
        }
        done += data.len();
        if data.len() < step {
            break;
        }
    }
    Ok(done)
}

#[inline]
pub fn read_blob_at(
    blob_id: BlobId,
    offset: u64,
    buf_ptr: u64,
    count: usize,
) -> Result<i64, FsBridgeError> {
    refuse_stream(&blob_id)?;
    if buf_ptr == 0 && count != 0 {
        return Err(FsBridgeError::Fault);
    }
    if count == 0 {
        return Ok(0);
    }

    if offset > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }

    sync_shared_frames_to_blob(&blob_id)?;
    copy_blob_to_user(&blob_id, offset as usize, buf_ptr, count).map(|n| n as i64)
}

#[inline]
pub fn write_blob_at(
    blob_id: BlobId,
    offset: u64,
    buf_ptr: u64,
    count: usize,
) -> Result<i64, FsBridgeError> {
    refuse_stream(&blob_id)?;
    if buf_ptr == 0 && count != 0 {
        return Err(FsBridgeError::Fault);
    }
    if count == 0 {
        return Ok(0);
    }
    if offset > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }

    let input = read_user_bytes(buf_ptr, count)?;

    if is_pseudo_blob(&blob_id, PSEUDO_MEMFD_TAG) && (get_memfd_seals(&blob_id) & F_SEAL_WRITE) != 0
    {
        return Err(FsBridgeError::OpNotPermitted);
    }
    update_blob_exec_policy(blob_id, BLOB_EXEC_WRITTEN_RUNTIME, BLOB_EXEC_TRUSTED_SYSTEM);
    note_write(blob_id);

    let start = offset as usize;
    blob_load::write(blob_id, start, &input).map_err(exofs_to_bridge_error)?;
    sync_blob_write_to_shared_frames(&blob_id, start, &input);
    Ok(count as i64)
}

#[inline]
pub fn read_blob_bytes_at(
    blob_id: BlobId,
    offset: u64,
    count: usize,
) -> Result<Vec<u8>, FsBridgeError> {
    refuse_stream(&blob_id)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    if offset > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }
    sync_shared_frames_to_blob(&blob_id)?;
    blob_load::read_at(&blob_id, offset as usize, count).map_err(exofs_to_bridge_error)
}

#[inline]
pub fn write_blob_bytes_at(blob_id: BlobId, offset: u64, bytes: &[u8]) -> Result<i64, FsBridgeError> {
    refuse_stream(&blob_id)?;
    if bytes.is_empty() {
        return Ok(0);
    }
    if offset > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }
    if is_pseudo_blob(&blob_id, PSEUDO_MEMFD_TAG) && (get_memfd_seals(&blob_id) & F_SEAL_WRITE) != 0
    {
        return Err(FsBridgeError::OpNotPermitted);
    }
    update_blob_exec_policy(blob_id, BLOB_EXEC_WRITTEN_RUNTIME, BLOB_EXEC_TRUSTED_SYSTEM);
    note_write(blob_id);

    let start = offset as usize;
    blob_load::write(blob_id, start, bytes).map_err(exofs_to_bridge_error)?;
    sync_blob_write_to_shared_frames(&blob_id, start, bytes);
    Ok(bytes.len() as i64)
}

/// `read(fd, buf, count)` -> bytes read.
/// BRIDGE: `crate::fs::vfs::read(fd, buf_slice)` - enabled when `pub mod fs;`
#[inline]
pub fn fs_read(fd: u32, buf_ptr: u64, count: usize, pid: u32) -> Result<i64, FsBridgeError> {
    if buf_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if count == 0 {
        return Ok(0);
    }
    let resolved = resolve_fd(pid, fd)?;
    if is_tty_handle(resolved.handle) {
        if !fd_can_read_flags(resolved.flags) {
            return Err(FsBridgeError::BadFd);
        }
        return tty_read_bytes(buf_ptr, count, pid);
    }
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }

    let obj_fd = resolved.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return removable::read(&place, obj_fd, &entry, buf_ptr, count, None);
    }
    if !entry.can_read() {
        return Err(FsBridgeError::PermDenied);
    }
    if blob_is_directory_by_id(&entry.blob_id) {
        return Err(FsBridgeError::IsDir);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        return read_pipe_to_user(entry.blob_id, buf_ptr, count, nonblock);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG) {
        if count < size_of::<u64>() {
            return Err(FsBridgeError::Invalid);
        }
        return read_eventfd_to_user(entry.blob_id, buf_ptr);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_INOTIFY_TAG) {
        return Err(FsBridgeError::WouldBlock);
    }

    if let Some(result) = read_device(entry.blob_id, buf_ptr, count) {
        return result;
    }

    let block = ((resolved.flags | entry.flags) & O_NONBLOCK) == 0;
    if let Some(result) = read_event_fd(entry.blob_id, buf_ptr, count, block, pid) {
        return result;
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        return socket_read_to_user(entry.blob_id, buf_ptr, count, true, nonblock);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        let flags = if nonblock { 0x40 } else { 0 };
        return crate::syscall::net_bridge::net_recvfrom_blob(
            entry.blob_id,
            buf_ptr,
            count,
            flags,
            0,
            0,
        )
        .map_err(errno_to_fs_error);
    }

    sync_shared_frames_to_blob(&entry.blob_id)?;
    let start = entry.cursor as usize;
    let read_len = match copy_blob_to_user(&entry.blob_id, start, buf_ptr, count) {
        Ok(0) => return Ok(0),
        Ok(read_len) => read_len,
        Err(FsBridgeError::NotFound) if entry.size == 0 => return Ok(0),
        Err(err) => return Err(err),
    };
    OBJECT_TABLE
        .advance_cursor(obj_fd, read_len as u64)
        .map_err(exofs_to_bridge_error)?;
    Ok(read_len as i64)
}

/// `write(fd, buf, count)` -> bytes written.
#[inline]
pub fn fs_write(fd: u32, buf_ptr: u64, count: usize, pid: u32) -> Result<i64, FsBridgeError> {
    if buf_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if count == 0 {
        return Ok(0);
    }
    let resolved = resolve_fd(pid, fd)?;
    if is_tty_handle(resolved.handle) {
        if !fd_can_write_flags(resolved.flags) {
            return Err(FsBridgeError::BadFd);
        }
        return tty_write_from_user(pid, buf_ptr, count);
    }
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }

    let obj_fd = resolved.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return removable::write(&place, obj_fd, &entry, buf_ptr, count, None);
    }
    if !entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if blob_is_directory_by_id(&entry.blob_id) {
        return Err(FsBridgeError::IsDir);
    }

    if let Some(result) = write_device(entry.blob_id, buf_ptr, count) {
        return result;
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        let input = read_user_bytes(buf_ptr, count)?;
        return write_pipe_bytes(entry.blob_id, &input, nonblock, pid);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG) {
        if count < size_of::<u64>() {
            return Err(FsBridgeError::Invalid);
        }
        return write_eventfd_from_user(entry.blob_id, buf_ptr);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        let input = read_user_bytes(buf_ptr, count)?;
        return write_unix_socket_bytes(entry.blob_id, &input, 0, nonblock, pid);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        let flags = if nonblock { 0x40 } else { 0 };
        return crate::syscall::net_bridge::net_sendto_blob(
            entry.blob_id,
            buf_ptr,
            count,
            flags,
            0,
            0,
        )
        .map_err(errno_to_fs_error);
    }

    let input = read_user_bytes(buf_ptr, count)?;

    let start = if entry.flags & open_flags::O_APPEND != 0 {
        blob_len(&entry.blob_id).map_err(exofs_to_bridge_error)?
    } else {
        entry.cursor as usize
    };
    let end = start.checked_add(count).ok_or(FsBridgeError::NoSpace)?;
    note_write(entry.blob_id);
    blob_load::write(entry.blob_id, start, &input).map_err(exofs_to_bridge_error)?;
    sync_blob_write_to_shared_frames(&entry.blob_id, start, &input);
    OBJECT_TABLE
        .set_cursor(obj_fd, end as u64)
        .map_err(exofs_to_bridge_error)?;
    OBJECT_TABLE
        .set_size(obj_fd, end as u64)
        .map_err(exofs_to_bridge_error)?;
    let _ = pid;
    Ok(count as i64)
}

/// `pread64(fd, buf, count, offset)` without moving the shared file cursor.
#[inline]
pub fn fs_pread64(
    fd: u32,
    buf_ptr: u64,
    count: usize,
    offset: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = pid;
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return removable::read(&place, obj_fd, &entry, buf_ptr, count, Some(offset));
    }
    if !entry.can_read() {
        return Err(FsBridgeError::PermDenied);
    }
    if blob_is_directory_by_id(&entry.blob_id) {
        return Err(FsBridgeError::IsDir);
    }
    read_blob_at(entry.blob_id, offset, buf_ptr, count)
}

/// `pwrite64(fd, buf, count, offset)` without moving the shared file cursor.
#[inline]
pub fn fs_pwrite64(
    fd: u32,
    buf_ptr: u64,
    count: usize,
    offset: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = pid;
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return removable::write(&place, obj_fd, &entry, buf_ptr, count, Some(offset));
    }
    if !entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if blob_is_directory_by_id(&entry.blob_id) {
        return Err(FsBridgeError::IsDir);
    }
    let written = write_blob_at(entry.blob_id, offset, buf_ptr, count)?;
    let new_size = offset.saturating_add(written as u64).max(entry.size);
    OBJECT_TABLE
        .set_size(obj_fd, new_size)
        .map_err(exofs_to_bridge_error)?;
    Ok(written)
}

/// `readv(fd, iov, iovcnt)`.
#[inline]
pub fn fs_readv(fd: u32, iov_ptr: u64, iovcnt: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if let Some(result) = crate::syscall::net_bridge::net_vectored(fd, iov_ptr, iovcnt, pid, false) {
        return result.map_err(errno_to_fs_error);
    }
    vectored_io(iov_ptr, iovcnt, |base, len| fs_read(fd, base, len, pid))
}

/// `writev(fd, iov, iovcnt)`.
#[inline]
pub fn fs_writev(fd: u32, iov_ptr: u64, iovcnt: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if let Some(result) = crate::syscall::net_bridge::net_vectored(fd, iov_ptr, iovcnt, pid, true) {
        return result.map_err(errno_to_fs_error);
    }
    vectored_io(iov_ptr, iovcnt, |base, len| fs_write(fd, base, len, pid))
}

/// `preadv(fd, iov, iovcnt, offset)`.
#[inline]
pub fn fs_preadv(
    fd: u32,
    iov_ptr: u64,
    iovcnt: u32,
    offset: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    let mut pos = offset;
    vectored_io(iov_ptr, iovcnt, |base, len| {
        let n = fs_pread64(fd, base, len, pos, pid)?;
        pos = pos.saturating_add(n as u64);
        Ok(n)
    })
}

/// `pwritev(fd, iov, iovcnt, offset)`.
#[inline]
pub fn fs_pwritev(
    fd: u32,
    iov_ptr: u64,
    iovcnt: u32,
    offset: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    let mut pos = offset;
    vectored_io(iov_ptr, iovcnt, |base, len| {
        let n = fs_pwrite64(fd, base, len, pos, pid)?;
        pos = pos.saturating_add(n as u64);
        Ok(n)
    })
}

/// `lseek(fd, offset, whence)` -> new position.
#[inline]
pub fn fs_lseek(fd: u32, offset: i64, whence: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_INOTIFY_TAG)
        || matches!(KernelFdKind::classify(entry.blob_id), KernelFdKind::Event(_))
    {
        return Err(FsBridgeError::IllegalSeek);
    }
    let base = match whence {
        SEEK_SET => 0i64,
        SEEK_CUR => entry.cursor as i64,
        SEEK_END => match removable::stat_opened(&entry.blob_id) {
            Some(stat) => stat?.st_size,
            None => blob_len(&entry.blob_id).map_err(exofs_to_bridge_error)? as i64,
        },
        _ => return Err(FsBridgeError::Invalid),
    };
    let new_pos = base.checked_add(offset).ok_or(FsBridgeError::Invalid)?;
    if new_pos < 0 {
        return Err(FsBridgeError::Invalid);
    }
    OBJECT_TABLE
        .set_cursor(obj_fd, new_pos as u64)
        .map_err(exofs_to_bridge_error)?;
    Ok(new_pos)
}

/// `truncate(path, length)`.
#[inline]
pub fn fs_truncate(path: &[u8], length: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(place) = removable::find(path, true) {
        return removable::set_size(&place, length, pid);
    }
    let _names = blob_names::lock_names();
    let normalized_path = resolve_path_with_symlinks(path, true, false)?;
    let existing = path_entry(&normalized_path)?.0;
    check_content_change(&normalized_path, &existing, pid)?;
    let was = crate::security::activity::opening(&normalized_path, Some(&existing), false, true, pid);
    let blob_id = blob_to_change(&normalized_path, true, pid)?;
    let done = resize_regular_blob(blob_id, length);
    if let Some(was) = was {
        crate::security::activity::closed(&blob_id, was, pid);
    }
    done.map(|()| 0)
}

/// `ftruncate(fd, length)`.
#[inline]
pub fn fs_ftruncate(fd: u32, length: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return if entry.can_write() { removable::set_size(&place, length, pid) } else { Err(FsBridgeError::Invalid) };
    }
    if !entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_INOTIFY_TAG)
    {
        return Err(FsBridgeError::Invalid);
    }
    resize_regular_blob(entry.blob_id, length)?;
    OBJECT_TABLE
        .set_size(obj_fd, length)
        .map_err(exofs_to_bridge_error)?;
    Ok(0)
}

/// `fsync(fd)` / `fdatasync(fd)`.
///
/// Both save everything that changed: a file is only safe together with the directories
/// that lead to it, and a full save is a single atomic step anyway.
#[inline]
pub fn fs_fsync(fd: u32, data_only: bool, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = data_only;
    let entry = OBJECT_TABLE
        .get(resolve_fd(pid, fd)?.handle)
        .map_err(exofs_to_bridge_error)?;
    if let Some((place, _)) = removable::opened(&entry.blob_id) {
        return removable::sync(&place);
    }
    save_now()
}

/// `copy_file_range`.
#[inline]
pub fn fs_copy_file_range(
    fd_in: u32,
    off_in_ptr: u64,
    fd_out: u32,
    off_out_ptr: u64,
    len: usize,
    flags: u32,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if flags != 0 {
        return Err(FsBridgeError::Invalid);
    }
    let in_fd = resolve_fd(pid, fd_in)?.handle;
    let out_fd = resolve_fd(pid, fd_out)?.handle;
    let in_entry = OBJECT_TABLE.get(in_fd).map_err(exofs_to_bridge_error)?;
    let out_entry = OBJECT_TABLE.get(out_fd).map_err(exofs_to_bridge_error)?;
    if !in_entry.can_read() || !out_entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if [&in_entry, &out_entry].into_iter().any(|entry| removable::opened(&entry.blob_id).is_some()) {
        // Programs then read and write.
        return Err(FsBridgeError::Errno(exo_abi::errno::EXDEV as i16));
    }
    if [&in_entry, &out_entry].into_iter().any(|entry| KernelFdKind::classify(entry.blob_id).is_stream()) {
        return Err(FsBridgeError::Invalid);
    }

    let in_offset = if off_in_ptr == 0 {
        in_entry.cursor
    } else {
        read_signed_offset(off_in_ptr)?
    };
    let out_offset = if off_out_ptr == 0 {
        out_entry.cursor
    } else {
        read_signed_offset(off_out_ptr)?
    };

    let data = read_blob_bytes_at(in_entry.blob_id, in_offset, len)?;
    if data.is_empty() {
        return Ok(0);
    }
    let written = write_blob_bytes_at(out_entry.blob_id, out_offset, &data)? as u64;
    if off_in_ptr == 0 {
        OBJECT_TABLE
            .set_cursor(in_fd, in_offset.saturating_add(written))
            .map_err(exofs_to_bridge_error)?;
    } else {
        write_user_typed(off_in_ptr, (in_offset.saturating_add(written)) as i64)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    if off_out_ptr == 0 {
        OBJECT_TABLE
            .set_cursor(out_fd, out_offset.saturating_add(written))
            .map_err(exofs_to_bridge_error)?;
    } else {
        write_user_typed(off_out_ptr, (out_offset.saturating_add(written)) as i64)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    OBJECT_TABLE
        .set_size(
            out_fd,
            blob_len(&out_entry.blob_id).map_err(exofs_to_bridge_error)? as u64,
        )
        .map_err(exofs_to_bridge_error)?;
    Ok(written as i64)
}

/// `sendfile(out_fd, in_fd, offset, count)`.
#[inline]
pub fn fs_sendfile(
    out_fd: u32,
    in_fd: u32,
    offset_ptr: u64,
    count: usize,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let in_fd = resolve_fd(pid, in_fd)?.handle;
    let out_fd = resolve_fd(pid, out_fd)?.handle;
    let in_entry = OBJECT_TABLE.get(in_fd).map_err(exofs_to_bridge_error)?;
    let out_entry = OBJECT_TABLE.get(out_fd).map_err(exofs_to_bridge_error)?;
    if !in_entry.can_read() || !out_entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    let not_a_file = |blob: &BlobId| removable::opened(blob).is_some() || KernelFdKind::classify(*blob).is_stream();
    if not_a_file(&in_entry.blob_id) || not_a_file(&out_entry.blob_id) {
        // Programs then read and write.
        return Err(FsBridgeError::Invalid);
    }
    let in_offset = if offset_ptr == 0 {
        in_entry.cursor
    } else {
        read_signed_offset(offset_ptr)?
    };
    let out_offset = out_entry.cursor;
    let data = read_blob_bytes_at(in_entry.blob_id, in_offset, count)?;
    if data.is_empty() {
        return Ok(0);
    }
    let written = write_blob_bytes_at(out_entry.blob_id, out_offset, &data)? as u64;
    if offset_ptr == 0 {
        OBJECT_TABLE
            .set_cursor(in_fd, in_offset.saturating_add(written))
            .map_err(exofs_to_bridge_error)?;
    } else {
        write_user_typed(offset_ptr, (in_offset.saturating_add(written)) as i64)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    OBJECT_TABLE
        .set_cursor(out_fd, out_offset.saturating_add(written))
        .map_err(exofs_to_bridge_error)?;
    OBJECT_TABLE
        .set_size(
            out_fd,
            blob_len(&out_entry.blob_id).map_err(exofs_to_bridge_error)? as u64,
        )
        .map_err(exofs_to_bridge_error)?;
    Ok(written as i64)
}

/// `fallocate(fd, mode, offset, len)`.
#[inline]
pub fn fs_fallocate(
    fd: u32,
    mode: u32,
    offset: u64,
    len: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if len == 0 || mode & !FALLOC_FL_KEEP_SIZE != 0 {
        return Err(FsBridgeError::Invalid);
    }
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if !entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if removable::opened(&entry.blob_id).is_some() {
        return Err(FsBridgeError::OpNotSupp);
    }
    refuse_stream(&entry.blob_id)?;
    let end = offset.checked_add(len).ok_or(FsBridgeError::Invalid)?;
    if mode & FALLOC_FL_KEEP_SIZE == 0
        && end > blob_len(&entry.blob_id).map_err(exofs_to_bridge_error)? as u64
    {
        resize_regular_blob(entry.blob_id, end)?;
        OBJECT_TABLE
            .set_size(obj_fd, end)
            .map_err(exofs_to_bridge_error)?;
    } else {
        ensure_blob_exists(entry.blob_id)?;
    }
    Ok(0)
}

/// `posix_fadvise/fadvise64`.
#[inline]
pub fn fs_fadvise64(
    fd: u32,
    offset: u64,
    len: u64,
    advice: u32,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = (offset, len);
    if advice > 5 {
        return Err(FsBridgeError::Invalid);
    }
    let _ = OBJECT_TABLE
        .get(resolve_fd(pid, fd)?.handle)
        .map_err(exofs_to_bridge_error)?;
    Ok(0)
}

/// `ioctl(fd, request, arg)`.
#[inline]
pub fn fs_ioctl(fd: u32, request: u64, arg: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let resolved = resolve_fd(pid, fd)?;

    // FIONBIO (0x5421): toggle O_NONBLOCK on any descriptor (files, pipes, sockets, TTY).
    if request == FIONBIO {
        if arg == 0 {
            return Err(FsBridgeError::Fault);
        }
        let nonblock_flag = read_user_typed::<i32>(arg).map_err(|_| FsBridgeError::Fault)?;
        let cur_flags = fs_fcntl(fd, F_GETFL, 0, pid)? as u32;
        let next_flags = if nonblock_flag != 0 {
            cur_flags | O_NONBLOCK
        } else {
            cur_flags & !O_NONBLOCK
        };
        let _ = fs_fcntl(fd, F_SETFL, next_flags as u64, pid)?;
        return Ok(0);
    }

    if is_tty_handle(resolved.handle) {
        if request == 0x5413 {
            // TIOCGWINSZ: struct winsize { u16 ws_row, ws_col, ws_xpixel, ws_ypixel }
            if arg == 0 {
                return Err(FsBridgeError::Fault);
            }
            let (px_w, px_h) = crate::arch::x86_64::framebuffer_early::user_framebuffer_info()
                .map(|(_, w, h, _, _, _, _)| (w, h))
                .unwrap_or((1920, 1080));
            let rows = (px_h.saturating_sub(240) / 16).clamp(24, u16::MAX as u32) as u16;
            let cols = (px_w.saturating_sub(520) / 8).clamp(80, u16::MAX as u32) as u16;
            let ws: [u16; 4] = [
                rows,
                cols,
                px_w.min(u16::MAX as u32) as u16,
                px_h.min(u16::MAX as u32) as u16,
            ];
            write_user_typed(arg, ws).map_err(|_| FsBridgeError::Fault)?;
            return Ok(0);
        }
        if request == 0x5401 {
            // TCGETS: query real line discipline state from tty_server and populate Linux termios (60 bytes).
            if arg == 0 {
                return Err(FsBridgeError::Fault);
            }
            let mut req = special::TtyRequestWire::zeroed();
            req.sender_pid = pid;
            req.msg_type = TTY_MSG_IOCTL;
            req.a = request;
            req.b = 0;
            let reply = special::tty_call(&req)?;
            if reply.status < 0 {
                return Err(errno_to_fs_error(reply.status));
            }
            let mode_bits = reply.signal; // bit 0 = echo, bit 1 = canonical
            let mut termios = [0u8; 60];
            let c_iflag: u32 = 0x0100; // ICRNL
            let c_oflag: u32 = 0x0001 | 0x0004; // OPOST | ONLCR
            let c_cflag: u32 = 0x0030 | 0x0080 | 0x000f; // CS8 | CREAD | B38400
            let mut c_lflag: u32 = 0x0001; // ISIG
            if (mode_bits & 1) != 0 {
                c_lflag |= 0x0008; // ECHO
            }
            if (mode_bits & 2) != 0 {
                c_lflag |= 0x0002; // ICANON
            }
            termios[0..4].copy_from_slice(&c_iflag.to_ne_bytes());
            termios[4..8].copy_from_slice(&c_oflag.to_ne_bytes());
            termios[8..12].copy_from_slice(&c_cflag.to_ne_bytes());
            termios[12..16].copy_from_slice(&c_lflag.to_ne_bytes());
            // c_cc starts at offset 17 in Linux x86_64 termios
            termios[17 + 0] = 3; // VINTR = ^C
            termios[17 + 1] = 28; // VQUIT = ^\
            termios[17 + 2] = 127; // VERASE = DEL
            termios[17 + 3] = 21; // VKILL = ^U
            termios[17 + 4] = 4; // VEOF = ^D
            termios[17 + 6] = 1; // VMIN = 1
            copy_to_user(arg as *mut u8, termios.as_ptr(), termios.len())
                .map_err(|_| FsBridgeError::Fault)?;
            return Ok(0);
        }
        if request == 0x5402 || request == 0x5403 || request == 0x5404 {
            if !special::owns_keyboard(pid) {
                return Err(special::NOT_IN_FRONT);
            }
            // TCSETS/TCSETSW/TCSETSF: accept either Linux termios* (>= 0x1000) or exosh raw mode bits (<= 3).
            let mode_bits = if arg <= 3 {
                arg
            } else {
                let mut termios = [0u8; 60];
                copy_from_user(termios.as_mut_ptr(), arg as *const u8, termios.len())
                    .map_err(|_| FsBridgeError::Fault)?;
                let c_lflag = u32::from_ne_bytes([
                    termios[12],
                    termios[13],
                    termios[14],
                    termios[15],
                ]);
                let echo = if (c_lflag & 0x0008) != 0 { 1u64 } else { 0 };
                let canon = if (c_lflag & 0x0002) != 0 { 2u64 } else { 0 };
                echo | canon
            };
            let mut req = special::TtyRequestWire::zeroed();
            req.sender_pid = pid;
            req.msg_type = TTY_MSG_IOCTL;
            req.a = request;
            req.b = mode_bits;
            let reply = special::tty_call(&req)?;
            if reply.status < 0 {
                return Err(errno_to_fs_error(reply.status));
            }
            return Ok(reply.status);
        }
        if request == 0x5410 {
            let group = u32::try_from(arg).map_err(|_| FsBridgeError::Invalid)?;
            special::set_foreground(pid, group)?;
            let mut req = special::TtyRequestWire::zeroed();
            req.sender_pid = pid;
            req.msg_type = TTY_MSG_IOCTL;
            req.a = request;
            req.b = arg;
            let reply = special::tty_call(&req)?;
            if reply.status < 0 {
                return Err(errno_to_fs_error(reply.status));
            }
            return Ok(reply.status);
        }
        return Err(FsBridgeError::NotTty);
    }
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    match request {
        FIONREAD => {
            if arg == 0 {
                return Err(FsBridgeError::Fault);
            }
            let available = if is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG) {
                eventfd_state(entry.blob_id)
                    .map(|(value, _)| if value == 0 { 0 } else { 8 })
                    .unwrap_or(0)
            } else if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG) {
                byte_queue::len(&entry.blob_id)
            } else if is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
                if socket_is_dgram(entry.blob_id) {
                    dgram_next_packet_len(entry.blob_id)
                } else {
                    socket_payload_len(entry.blob_id)
                }
            } else if is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG) {
                crate::syscall::net_bridge::net_available_bytes_for_blob(entry.blob_id)
            } else {
                blob_len(&entry.blob_id)
                    .map_err(exofs_to_bridge_error)?
                    .saturating_sub(entry.cursor as usize)
            };
            write_user_typed(arg, available as i32).map_err(|_| FsBridgeError::Fault)?;
            Ok(0)
        }
        _ => Err(FsBridgeError::NotTty),
    }
}
