//! # syscall/fs_bridge/cwd.rs

#![allow(unused_imports)]
use super::*;
use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;
use spin::Mutex as SpinMutex;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};
use crate::fs::exofs::path::path_component::{PathComponent, PathComponentBuf};
use crate::fs::exofs::path::path_index::{
    PathIndex, PathIndexHeader, PATH_INDEX_MAGIC, PATH_INDEX_VERSION,
};
use crate::fs::exofs::path::symlink::{
    invalidate_symlink, is_valid_symlink_target, register_symlink, SYMLINK_MAX_DEPTH,
};
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::object_store;
use crate::ipc::core::types::{EndpointId, IpcError};
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};

pub const CWD_MAX_LEN: usize = 256;

pub const CWD_MAP_SIZE: usize = 512; // max simultaneous PIDs in the map

static DIR_PATHS: SpinMutex<Option<alloc::collections::BTreeMap<BlobId, Vec<u8>>>> = SpinMutex::new(None);

pub fn register_dir_path(blob_id: BlobId, path: &[u8]) {
    let mut lock = DIR_PATHS.lock();
    let map = lock.get_or_insert_with(alloc::collections::BTreeMap::new);
    if map.len() < 1024 {
        map.insert(blob_id, path.to_vec());
    }
}

#[cfg(test)]
pub fn forget_dir_paths() {
    *DIR_PATHS.lock() = None;
}

/// Updates the paths remembered for open directories and working directories after
/// `old` was renamed to `new`: they follow the directory, not its former name.
pub fn directory_renamed(old: &[u8], new: &[u8]) {
    let moved = |path: &[u8]| -> Option<Vec<u8>> {
        let rest = path.strip_prefix(old)?;
        if !rest.is_empty() && rest[0] != b'/' {
            return None;
        }
        let mut out = new.to_vec();
        out.extend_from_slice(rest);
        Some(out)
    };
    if let Some(map) = DIR_PATHS.lock().as_mut() {
        for path in map.values_mut() {
            if let Some(updated) = moved(path) {
                *path = updated;
            }
        }
    }
    let _guard = CWD_LOCK.lock();
    // SAFETY: exclusive access guaranteed by CWD_LOCK.
    let map = unsafe { &mut *core::ptr::addr_of_mut!(CWD_MAP) };
    for slot in map.slots.iter_mut().filter(|slot| slot.pid != 0) {
        let updated = moved(&slot.path[..slot.len as usize]);
        // Too long for the slot: the process keeps a path that no longer exists.
        if let Some(path) = updated.filter(|path| path.len() < CWD_MAX_LEN) {
            slot.path = [0u8; CWD_MAX_LEN];
            slot.path[..path.len()].copy_from_slice(&path);
            slot.len = path.len() as u32;
        }
    }
}

pub fn dir_path_for_blob(blob_id: &BlobId) -> Option<Vec<u8>> {
    if *blob_id == BlobId::from_bytes_blake3(b"/") {
        return Some(alloc::vec![b'/']);
    }
    let lock = DIR_PATHS.lock();
    lock.as_ref().and_then(|m| m.get(blob_id).cloned())
}

#[repr(C, align(64))]
pub struct CwdEntry {
    pub path: [u8; CWD_MAX_LEN],
    pub len: u32,
    pub pid: u32, // 0 = free slot
}

impl CwdEntry {
    pub const fn empty() -> Self {
        Self {
            path: [0u8; CWD_MAX_LEN],
            len: 0,
            pid: 0,
        }
    }
}

pub struct CwdMap {
    pub slots: [CwdEntry; CWD_MAP_SIZE],
}

// SAFETY: access protected by `CWD_LOCK` below.
unsafe impl Sync for CwdMap {}

pub static mut CWD_MAP: CwdMap = CwdMap {
    slots: [const { CwdEntry::empty() }; CWD_MAP_SIZE],
};

pub static CWD_LOCK: SpinMutex<()> = SpinMutex::new(());

/// Gets CWD slot index for `pid`. Creates slot if absent.
pub fn cwd_slot_for_pid(pid: u32) -> Option<usize> {
    // SAFETY: called under CWD_LOCK.
    let map = unsafe { &mut *core::ptr::addr_of_mut!(CWD_MAP) };
    // Search existing slot
    for (i, slot) in map.slots.iter().enumerate() {
        if slot.pid == pid {
            return Some(i);
        }
    }
    // Allocate free slot
    for (i, slot) in map.slots.iter_mut().enumerate() {
        if slot.pid == 0 {
            slot.pid = pid;
            // Initialize to "/"
            slot.path[0] = b'/';
            slot.len = 1;
            return Some(i);
        }
    }
    None // table full
}

/// Releases CWD slot of a process (called by do_exit).
pub fn cwd_release_pid(pid: u32) {
    let _guard = CWD_LOCK.lock();
    let map = unsafe { &mut *core::ptr::addr_of_mut!(CWD_MAP) };
    for slot in map.slots.iter_mut() {
        if slot.pid == pid {
            slot.pid = 0;
            slot.len = 0;
            slot.path[0] = 0;
            return;
        }
    }
}

#[inline]
pub fn process_umask(pid: u32) -> u32 {
    crate::process::core::registry::PROCESS_REGISTRY
        .find_by_pid(crate::process::core::pid::Pid(pid))
        .map(|pcb| pcb.umask())
        .unwrap_or_else(|| POSIX_UMASK.load(Ordering::Acquire))
}

#[inline]
pub fn swap_process_umask(pid: u32, mask: u32) -> u32 {
    match crate::process::core::registry::PROCESS_REGISTRY
        .find_by_pid(crate::process::core::pid::Pid(pid))
    {
        Some(pcb) => pcb.swap_umask(mask),
        None => POSIX_UMASK.swap(mask & 0o777, Ordering::AcqRel),
    }
}

#[inline]
pub fn apply_umask(mode: u32, default_perms: u32, pid: u32) -> u32 {
    let requested = if mode & 0o777 != 0 {
        mode & 0o777
    } else {
        default_perms
    };
    requested & !process_umask(pid) & 0o777
}

/// `getcwd(buf, size)` POSIX compliant (ERANGE if size < path_len + 1, EINVAL if size == 0).
#[inline]
pub fn fs_getcwd(buf_ptr: u64, size: usize, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if size == 0 {
        return Err(FsBridgeError::Invalid);
    }
    if buf_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    // FIX-FND-5: read real path from CWD_MAP instead of returning fixed "/".
    let (path_bytes, path_len) = {
        let _guard = CWD_LOCK.lock();
        let map = unsafe { core::ptr::addr_of!(CWD_MAP).as_ref().unwrap_unchecked() };
        // Find slot of current PID
        let mut found_path = [0u8; CWD_MAX_LEN];
        let mut found_len = 1usize;
        found_path[0] = b'/'; // fallback
        for slot in map.slots.iter() {
            if slot.pid == pid && slot.len > 0 {
                let len = slot.len as usize;
                found_path[..len].copy_from_slice(&slot.path[..len]);
                found_len = len;
                break;
            }
        }
        (found_path, found_len)
    };
    // POSIX ERANGE: buffer must be sufficient to hold full path and null terminator.
    if size < path_len + 1 {
        return Err(FsBridgeError::Range);
    }
    // Copy to userspace (path + null terminator)
    copy_to_user(buf_ptr as *mut u8, path_bytes.as_ptr(), path_len)
        .map_err(|_| FsBridgeError::Fault)?;
    // Write null terminator
    copy_to_user(
        (buf_ptr + path_len as u64) as *mut u8,
        &[0u8] as *const u8,
        1,
    )
    .map_err(|_| FsBridgeError::Fault)?;
    Ok((path_len + 1) as i64)
}

/// Returns current CWD of a process as a `Vec<u8>`.
pub fn current_cwd_for_pid(pid: u32) -> alloc::vec::Vec<u8> {
    let _guard = CWD_LOCK.lock();
    let map = unsafe { core::ptr::addr_of!(CWD_MAP).as_ref().unwrap_unchecked() };
    for slot in map.slots.iter() {
        if slot.pid == pid && slot.len > 0 {
            let len = slot.len as usize;
            return slot.path[..len].to_vec();
        }
    }
    alloc::vec![b'/']
}

/// `chdir(path)` — FIX-FND-5: saves CWD in CWD_MAP.
#[inline]
pub fn fs_chdir(path: &[u8], pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    // 1. Validate path (must exist and be a directory)
    let normalized_path = resolve_path_with_symlinks(path, true, false)?;
    let (_, kind) = path_entry(&normalized_path)?;
    if kind != PATH_INDEX_KIND_DIR {
        return Err(FsBridgeError::NotDir);
    }
    // 2. FIX-FND-5: save normalized path in CWD_MAP.
    // The previous implementation validated path but never stored it,
    // leaving getcwd() always returning "/" even after chdir("/tmp").
    // FIX: normalized_path is Vec<u8> — use .as_slice() and not .as_bytes()
    let path_bytes: &[u8] = normalized_path.as_slice();
    if path_bytes.len() >= CWD_MAX_LEN {
        return Err(FsBridgeError::BadPath);
    }
    let (blob_id, _) = path_entry(&normalized_path)?;
    register_dir_path(blob_id, path_bytes);
    {
        let _guard = CWD_LOCK.lock();
        // SAFETY: exclusive access guaranteed by CWD_LOCK.
        let map = unsafe { &mut *core::ptr::addr_of_mut!(CWD_MAP) };
        let idx = match cwd_slot_for_pid(pid) {
            Some(i) => i,
            None => return Err(FsBridgeError::NoMemory), // CWD_MAP full
        };
        let len = path_bytes.len();
        map.slots[idx].path[..len].copy_from_slice(path_bytes);
        map.slots[idx].len = len as u32;
        // Always null-terminate
        map.slots[idx].path[len] = 0;
    }
    Ok(0)
}

/// `fchdir(fd)`.
#[inline]
pub fn fs_fchdir(fd: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let entry = OBJECT_TABLE
        .get(resolve_fd(pid, fd)?.handle)
        .map_err(exofs_to_bridge_error)?;
    if !blob_is_directory_by_id(&entry.blob_id) {
        return Err(FsBridgeError::NotDir);
    }
    let path = dir_path_for_blob(&entry.blob_id).unwrap_or_else(|| alloc::vec![b'/']);
    if path.len() >= CWD_MAX_LEN {
        return Err(FsBridgeError::BadPath);
    }
    {
        let _guard = CWD_LOCK.lock();
        let map = unsafe { &mut *core::ptr::addr_of_mut!(CWD_MAP) };
        let idx = match cwd_slot_for_pid(pid) {
            Some(i) => i,
            None => return Err(FsBridgeError::NoMemory),
        };
        let len = path.len();
        map.slots[idx].path[..len].copy_from_slice(&path);
        map.slots[idx].len = len as u32;
        map.slots[idx].path[len] = 0;
    }
    Ok(0)
}

/// `umask(mask)`.
#[inline]
pub fn fs_umask(mask: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let old = swap_process_umask(pid, mask);
    Ok(old as i64)
}

/// `getrlimit(resource, rlim)`.
#[inline]
pub fn fs_getrlimit(resource: u32, rlim_ptr: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = pid;
    if resource >= RLIMIT_NLIMITS {
        return Err(FsBridgeError::Invalid);
    }
    if rlim_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    let limit = if resource == RLIMIT_NOFILE {
        LinuxRlimit {
            rlim_cur: 65_536,
            rlim_max: 65_536,
        }
    } else {
        LinuxRlimit {
            rlim_cur: u64::MAX,
            rlim_max: u64::MAX,
        }
    };
    write_user_typed(rlim_ptr, limit).map_err(|_| FsBridgeError::Fault)?;
    Ok(0)
}

/// `setrlimit(resource, rlim)`.
#[inline]
pub fn fs_setrlimit(resource: u32, rlim_ptr: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = pid;
    if resource >= RLIMIT_NLIMITS {
        return Err(FsBridgeError::Invalid);
    }
    if rlim_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    let limit = read_user_typed::<LinuxRlimit>(rlim_ptr).map_err(|_| FsBridgeError::Fault)?;
    if limit.rlim_cur > limit.rlim_max {
        return Err(FsBridgeError::Invalid);
    }
    Ok(0)
}

