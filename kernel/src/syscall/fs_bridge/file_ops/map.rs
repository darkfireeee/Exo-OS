//! `mmap` of a file, and which files may be run.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::mem::size_of;
use spin::Mutex;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::{blob_load, blob_names, object_store};
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};
use super::super::{
    BLOB_EXEC_NOEXEC_MOUNT, BLOB_EXEC_TRUSTED_SYSTEM, BLOB_EXEC_WRITTEN_RUNTIME, F_SEAL_WRITE,
    FsBridgeError, KernelFdKind, PSEUDO_MEMFD_TAG, PSEUDO_PIPE_TAG, PSEUDO_SOCKET_TAG,
    blob_exec_policy_flags, fd, get_memfd_seals, inode_from_blob_id, is_pseudo_blob, removable,
    resolve_fd, rights,
};
use super::blobs::{blob_len, copy_blob_to_user, ensure_blob_exists};
use crate::memory::physical::allocator::buddy;
use crate::memory::AllocFlags;
use super::shared::{
    PagesInUse, Writer, get_or_alloc_shared_blob_frame, let_go_of_unused_pages, sync_shared_frames_to_blob,
};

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

/// Refuses, before anything is done, what would take the pages of the kernel.
fn room_for(pages: u64) -> Result<(), crate::memory::virt::mmap::MmapError> {
    let is_there = crate::process::oom::has_room_for(pages);
    is_there.then_some(()).ok_or(crate::memory::virt::mmap::MmapError::AllocFailed)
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

    let n_pages = len.div_ceil(4096) as u64;
    let file_len = blob_len(&entry.blob_id).map_err(|_| MmapError::AllocFailed)? as u64;
    if flags & 0x01 != 0 {
        let_go_of_unused_pages();
        let at_once = PagesInUse::at_once(n_pages, off / 4096, file_len);
        room_for(at_once)?;
        let mut frames = Vec::new();
        frames
            .try_reserve_exact(at_once as usize)
            .map_err(|_| MmapError::AllocFailed)?;
        let mut in_use = PagesInUse { blob: entry.blob_id, first: off / 4096, count: 0, later: Default::default(), mapper: pid, _writer: may_write.then(|| Writer::new(entry.blob_id)) };
        // The last pages belong to the kernel.
        let give = || {
            crate::process::oom::user_page_available()
                .then(|| buddy::alloc_pages(0, AllocFlags::ZEROED).ok())
                .flatten()
        };
        for i in 0..at_once {
            frames.push(get_or_alloc_shared_blob_frame(entry.blob_id, in_use.first + i, pid, &give)?);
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
    // What the file holds is copied now.
    room_for(n_pages.min(file_len.saturating_sub(off).div_ceil(4096)))?;
    let temp_prot = prot | 0x2; // Ensure writable during initial file copy
    let va = do_mmap(addr, len, temp_prot & 0x3, flags | 0x20, -1, 0)?;
    // An unreadable file must not look like a file full of zeros. In one piece: what may be executed is what was checked,
    // and the other threads do not get to write there before it is closed.
    if let Err(err) = copy_blob_to_user(&entry.blob_id, off as usize, va as u64, len, &|| ()) {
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
