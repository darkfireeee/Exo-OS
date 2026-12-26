//! # syscall/fs_bridge/cwd.rs

#![allow(unused_imports)]
use super::*;
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use alloc::sync::Arc;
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

static DIR_PATHS: SpinMutex<Option<alloc::collections::BTreeMap<BlobId, Vec<u8>>>> = SpinMutex::new(None);

pub fn register_dir_path(blob_id: BlobId, path: &[u8]) {
    let mut lock = DIR_PATHS.lock();
    let map = lock.get_or_insert_with(alloc::collections::BTreeMap::new);
    if map.len() >= 1024 && map.len() % 1024 == 0 {
        // Only an open descriptor asks for the path of its directory.
        let mut all = core::mem::take(map);
        OBJECT_TABLE.for_each_open(|blob_id| map.extend(all.remove_entry(blob_id)));
    }
    map.insert(blob_id, path.to_vec());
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
    PROCESS_REGISTRY.for_each(|pcb| {
        let path = pcb.working_directory.lock().clone();
        if let Some(path) = path.and_then(|path| moved(&path)) {
            let _old = pcb.working_directory.lock().replace(Arc::new(path));
        }
    });
}

pub fn dir_path_for_blob(blob_id: &BlobId) -> Option<Vec<u8>> {
    if *blob_id == BlobId::from_bytes_blake3(b"/") {
        return Some(alloc::vec![b'/']);
    }
    let lock = DIR_PATHS.lock();
    lock.as_ref().and_then(|m| m.get(blob_id).cloned())
}

#[inline]
pub fn process_umask(pid: u32) -> u32 {
    PROCESS_REGISTRY
        .find_by_pid(Pid(pid))
        .map(|pcb| pcb.umask())
        .unwrap_or_else(|| POSIX_UMASK.load(Ordering::Acquire))
}

#[inline]
pub fn swap_process_umask(pid: u32, mask: u32) -> u32 {
    match PROCESS_REGISTRY
        .find_by_pid(Pid(pid))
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
    let mut path = current_cwd_for_pid(pid);
    path.push(0);
    if size < path.len() {
        return Err(FsBridgeError::Range);
    }
    copy_to_user(buf_ptr as *mut u8, path.as_ptr(), path.len()).map_err(|_| FsBridgeError::Fault)?;
    Ok(path.len() as i64)
}

/// The working directory of a process: the root until it chooses another one.
pub fn current_cwd_for_pid(pid: u32) -> Vec<u8> {
    let path = PROCESS_REGISTRY.with_pinned_pid(Pid(pid), |pcb| pcb.working_directory.lock().clone());
    path.flatten().map_or_else(|| b"/".to_vec(), |path| path.to_vec())
}

/// `chdir(path)`.
#[inline]
pub fn fs_chdir(path: &[u8], pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(place) = removable::find(path, true) {
        if removable::stat(&place)?.st_mode & S_IFMT != S_IFDIR {
            return Err(FsBridgeError::NotDir);
        }
        return set_cwd(pid, place.full_path());
    }
    let normalized_path = resolve_path_with_symlinks(path, true, false)?;
    let (blob_id, kind) = path_entry(&normalized_path)?;
    if kind != PATH_INDEX_KIND_DIR {
        return Err(FsBridgeError::NotDir);
    }
    Walker::new(pid).enter(&blob_id)?;
    register_dir_path(blob_id, &normalized_path);
    set_cwd(pid, normalized_path)
}

/// It belongs to the process: its children start there, and it goes away with it.
fn set_cwd(pid: u32, path: Vec<u8>) -> Result<i64, FsBridgeError> {
    let path = Arc::try_new(path).map_err(|_| FsBridgeError::NoMemory)?;
    let set = PROCESS_REGISTRY.with_pinned_pid(Pid(pid), |pcb| pcb.working_directory.lock().replace(path));
    set.map(|_| 0).ok_or(FsBridgeError::NotFound)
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
    match removable::opened(&entry.blob_id) {
        Some((place, true)) => return set_cwd(pid, place.full_path()),
        Some(_) => return Err(FsBridgeError::NotDir),
        None => {}
    }
    if !blob_is_directory_by_id(&entry.blob_id) {
        return Err(FsBridgeError::NotDir);
    }
    let path = dir_path_for_blob(&entry.blob_id).unwrap_or_else(|| alloc::vec![b'/']);
    set_cwd(pid, path)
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

