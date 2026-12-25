//! # syscall/fs_bridge/path_ops/metadata.rs — Directory reading, attributes, permissions and statx

use super::super::*;
use super::operations::fs_open;
use super::resolution::*;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::path::path_index::PathIndex;
use crate::fs::exofs::syscall::attributes;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::syscall::validation::{copy_to_user, write_user_typed};

/// `getdents64(fd, dirp, count)`.
#[inline]
pub fn fs_getdents64(fd: u32, dirp: u64, count: usize, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let obj_fd = resolve_fd(pid, fd)?.handle;
    if dirp == 0 {
        return Err(FsBridgeError::Fault);
    }
    if count < DIRENT64_HEADER_SIZE + 2 {
        return Err(FsBridgeError::Invalid);
    }

    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    match removable::opened(&entry.blob_id) {
        Some((place, true)) => return removable::list(&place, obj_fd, &entry, dirp, count),
        Some(_) => return Err(FsBridgeError::NotDir),
        None => {}
    }
    if !blob_is_directory_by_id(&entry.blob_id) {
        return Err(FsBridgeError::NotDir);
    }
    let data = snapshot_blob(&entry.blob_id)?;

    let index = PathIndex::from_bytes(&data).map_err(exofs_to_bridge_error)?;
    let entries = index.entries();
    let mut cursor = entry.cursor as usize;
    let mut written = 0usize;
    while cursor < entries.len() {
        let entry_ref = &entries[cursor];
        let name = entry_ref.name_bytes();
        let raw_size = DIRENT64_HEADER_SIZE
            .checked_add(name.len())
            .and_then(|v| v.checked_add(1))
            .ok_or(FsBridgeError::NoSpace)?;
        let reclen = (raw_size + 7) & !7usize;
        if written.saturating_add(reclen) > count {
            break;
        }

        let header = LinuxDirent64 {
            d_ino: inode_from_object_id(&entry_ref.oid),
            d_off: (cursor + 1) as i64,
            d_reclen: reclen as u16,
            d_type: dirent_type_from_kind(entry_ref.kind),
        };

        // SAFETY: LinuxDirent64 is #[repr(C)] and POD.
        let header_bytes = unsafe {
            core::slice::from_raw_parts(
                &header as *const LinuxDirent64 as *const u8,
                DIRENT64_HEADER_SIZE,
            )
        };

        let base = dirp.saturating_add(written as u64);
        copy_to_user(base as *mut u8, header_bytes.as_ptr(), header_bytes.len())
            .map_err(|_| FsBridgeError::Fault)?;
        copy_to_user(
            base.saturating_add(DIRENT64_HEADER_SIZE as u64) as *mut u8,
            name.as_ptr(),
            name.len(),
        )
        .map_err(|_| FsBridgeError::Fault)?;

        let zero = [0u8; 8];
        copy_to_user(
            base.saturating_add((DIRENT64_HEADER_SIZE + name.len()) as u64) as *mut u8,
            zero.as_ptr(),
            1,
        )
        .map_err(|_| FsBridgeError::Fault)?;

        let pad = reclen.saturating_sub(raw_size);
        if pad != 0 {
            copy_to_user(
                base.saturating_add(raw_size as u64) as *mut u8,
                zero.as_ptr(),
                pad,
            )
            .map_err(|_| FsBridgeError::Fault)?;
        }

        written = written.saturating_add(reclen);
        cursor += 1;
    }
    // Then the volumes that are plugged in, if this is the directory where they show.
    let directory = dir_path_for_blob(&entry.blob_id).unwrap_or_default();
    for (i, name) in removable::names_in(&directory).enumerate() {
        if cursor == entries.len() + i {
            let (to, room) = (dirp.saturating_add(written as u64), count - written);
            let number = inode_from_blob_id(&blob_id_for_path(name)?);
            let Some(size) = removable::put_name(to, room, name, PATH_INDEX_KIND_DIR, number, cursor as u64 + 1)? else { break };
            written += size;
            cursor += 1;
        }
    }

    if written == 0 {
        return Ok(0);
    }

    OBJECT_TABLE
        .set_cursor(obj_fd, cursor as u64)
        .map_err(exofs_to_bridge_error)?;
    Ok(written as i64)
}

/// `access(path, mode)`.
#[inline]
pub fn fs_access(path: &[u8], mode: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if mode & !0x7 != 0 {
        return Err(FsBridgeError::Invalid);
    }
    if stat_device(path).is_some() {
        return if mode & 1 == 0 { Ok(0) } else { Err(FsBridgeError::PermDenied) };
    }
    if let Some(place) = removable::find(path, true) {
        return removable::access(&place, mode, pid);
    }
    let normalized_path = resolve_path_with_symlinks(path, true, false)?;
    let (blob_id, kind) = path_entry(&normalized_path)?;
    if mode == 0 {
        return Ok(0);
    }

    let is_dir = kind == PATH_INDEX_KIND_DIR;
    let file_mode = stat_mode_for_blob(&blob_id, kind, is_dir);

    let euid = if pid == 0 || pid == 1 {
        0
    } else {
        crate::process::core::registry::PROCESS_REGISTRY
            .find_by_pid(crate::process::core::pid::Pid(pid))
            .map(|pcb| pcb.creds.lock().euid)
            .unwrap_or(0)
    };

    if euid == 0 {
        if (mode & 1 != 0) && !is_dir && (file_mode & 0o111 == 0) {
            return Err(FsBridgeError::PermDenied);
        }
        return Ok(0);
    }

    let (uid, gid) = caller_ids(pid);
    let rights = attributes::Attributes { mode: file_mode, ..attributes::get(&blob_id).unwrap_or_default() };
    if !rights.permits(uid, gid, mode) {
        return Err(FsBridgeError::PermDenied);
    }
    Ok(0)
}

/// `statfs(path, buf)`.
#[inline]
pub fn fs_statfs(path: &[u8], statfs_ptr: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = pid;
    if statfs_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if let Some(place) = removable::find(path, true) {
        let space = removable::space(&place)?;
        return write_user_typed(statfs_ptr, space).map(|()| 0).map_err(|_| FsBridgeError::Fault);
    }
    let normalized_path = resolve_path_with_symlinks(path, true, false)?;
    let _ = path_entry(&normalized_path)?;
    write_user_typed(statfs_ptr, statfs_snapshot()).map_err(|_| FsBridgeError::Fault)?;
    Ok(0)
}

/// `fstatfs(fd, buf)`.
#[inline]
pub fn fs_fstatfs(fd: u32, statfs_ptr: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if statfs_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    let entry = OBJECT_TABLE
        .get(resolve_fd(pid, fd)?.handle)
        .map_err(exofs_to_bridge_error)?;
    if let Some((place, _)) = removable::opened(&entry.blob_id) {
        let space = removable::space(&place)?;
        return write_user_typed(statfs_ptr, space).map(|()| 0).map_err(|_| FsBridgeError::Fault);
    }
    write_user_typed(statfs_ptr, statfs_snapshot()).map_err(|_| FsBridgeError::Fault)?;
    Ok(0)
}

/// Metadata permission calls are accepted once the target exists; ExoFS uses
/// capabilities rather than Unix ownership bits for enforcement.
#[inline]
pub fn fs_chmod(path: &[u8], mode: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(place) = removable::find(path, false) {
        return removable::keep_rights(&place);
    }
    let normalized_path = resolve_path_with_symlinks(path, false, false)?;
    let (blob_id, kind) = path_entry(&normalized_path)?;
    if !may_change_rights(&blob_id, pid) {
        return Err(FsBridgeError::OpNotPermitted);
    }
    let is_dir = kind == PATH_INDEX_KIND_DIR;
    let type_bits = default_stat_mode_for_kind(kind, is_dir) & S_IFMT;
    upsert_mode(blob_id, type_bits | (mode & 0o7777));
    Ok(0)
}

#[inline]
pub fn fs_fchmod(fd: u32, mode: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let entry = OBJECT_TABLE
        .get(resolve_fd(pid, fd)?.handle)
        .map_err(exofs_to_bridge_error)?;
    if removable::opened(&entry.blob_id).is_some() {
        return Ok(0);
    }
    if !may_change_rights(&entry.blob_id, pid) {
        return Err(FsBridgeError::OpNotPermitted);
    }
    let type_bits = stored_mode(&entry.blob_id)
        .map(|m| m & S_IFMT)
        .filter(|&t| t != 0)
        .unwrap_or_else(|| {
            if blob_is_directory_by_id(&entry.blob_id) {
                S_IFDIR
            } else {
                S_IFREG
            }
        });
    upsert_mode(entry.blob_id, type_bits | (mode & 0o7777));
    Ok(0)
}

#[inline]
pub fn fs_chown(path: &[u8], uid: u32, gid: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(place) = removable::find(path, false) {
        return removable::keep_rights(&place);
    }
    let normalized_path = resolve_path_with_symlinks(path, false, false)?;
    let (blob_id, _) = path_entry(&normalized_path)?;
    // Giving a file away is for `root` only.
    if !caller_has_root_creds(pid) {
        return Err(FsBridgeError::OpNotPermitted);
    }
    set_owner(blob_id, uid, gid);
    Ok(0)
}

#[inline]
pub fn fs_fchown(fd: u32, uid: u32, gid: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let entry = OBJECT_TABLE
        .get(resolve_fd(pid, fd)?.handle)
        .map_err(exofs_to_bridge_error)?;
    if removable::opened(&entry.blob_id).is_some() {
        return Ok(0);
    }
    if !caller_has_root_creds(pid) {
        return Err(FsBridgeError::OpNotPermitted);
    }
    set_owner(entry.blob_id, uid, gid);
    Ok(0)
}

/// `mknod(path, mode, dev)` for regular files/FIFOs in the ExoFS namespace.
#[inline]
pub fn fs_mknod(path: &[u8], mode: u32, dev: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = dev;
    let kind = mode & S_IFMT;
    if kind != 0 && kind != S_IFREG && kind != S_IFIFO {
        return Err(FsBridgeError::Invalid);
    }
    let fd = fs_open(
        path,
        open_flags::O_CREAT | open_flags::O_EXCL | open_flags::O_RDWR,
        mode,
        pid,
    )? as u32;
    if kind == S_IFIFO {
        if let Ok(resolved) = resolve_fd(pid, fd) {
            if let Ok(entry) = OBJECT_TABLE.get(resolved.handle) {
                let effective = S_IFIFO | apply_umask(mode, 0o666, pid);
                upsert_mode(entry.blob_id, effective);
            }
        }
    }
    let _ = fs_close(fd, pid);
    Ok(0)
}

/// `mknodat(dirfd, path, mode, dev)`.
#[inline]
pub fn fs_mknodat(
    dirfd: i32,
    path: &[u8],
    mode: u32,
    dev: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let resolved = resolve_dirfd_path(dirfd, path, pid)?;
    fs_mknod(&resolved, mode, dev, pid)
}

/// `sync_file_range(fd, offset, nbytes, flags)`.
#[inline]
pub fn fs_sync_file_range(
    fd: u32,
    offset: u64,
    nbytes: u64,
    flags: u32,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = (offset, nbytes, pid);
    let allowed = SYNC_FILE_RANGE_WAIT_BEFORE | SYNC_FILE_RANGE_WRITE | SYNC_FILE_RANGE_WAIT_AFTER;
    if flags & !allowed != 0 {
        return Err(FsBridgeError::Invalid);
    }
    fs_fsync(fd, false, pid)
}

/// `sync()`.
#[inline]
pub fn fs_sync(pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = pid;

    let sticks = removable::sync_all();
    save_now()?;
    sticks.map(|()| 0)
}

/// Saves every change made before the call. Success means they are on the disk: a save
/// already running does not count, since it may have started before the last change.
pub fn save_now() -> Result<i64, FsBridgeError> {
    if !crate::fs::exofs::storage::virtio_adapter::has_global_disk() {
        return Ok(0);
    }
    // If a mapped file cannot be read, the others are saved before it is reported.
    let mapped = sync_all_shared_frames();
    let saved = if BLOB_CACHE.has_dirty() {
        crate::fs::exofs::syscall::epoch_commit::commit_and_wait().map(|_| ())
    } else {
        // Saved, but maybe still in the write cache of the disk.
        crate::fs::exofs::storage::virtio_adapter::flush_global_disk()
    };
    saved.map_err(exofs_to_bridge_error)?;
    mapped.map(|()| 0)
}

/// `statx(dirfd, path, flags, mask, statxbuf)`.
#[inline]
pub fn fs_statx(
    dirfd: i32,
    path: &[u8],
    flags: u32,
    mask: u32,
    statx_ptr: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    pub const AT_EMPTY_PATH: u32 = 0x1000;
    let _ = mask;
    if statx_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return Err(FsBridgeError::Invalid);
    }

    if let Some(stat) = stat_device(path) {
        write_user_typed(statx_ptr, linux_statx_from_stat(stat)).map_err(|_| FsBridgeError::Fault)?;
        return Ok(0);
    }
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let give = |stat| write_user_typed(statx_ptr, linux_statx_from_stat(stat)).map(|()| 0).map_err(|_| FsBridgeError::Fault);
    if !path.is_empty() || dirfd == AT_FDCWD {
        let path = if path.is_empty() { b".".to_vec() } else { resolve_dirfd_path(dirfd, path, pid)? };
        if let Some(place) = removable::find(&path, follow) {
            return give(removable::stat(&place)?);
        }
    }

    if flags & AT_EMPTY_PATH != 0 && path.is_empty() {
        if dirfd >= 0 {
            let handle = resolve_fd(pid, dirfd as u32)?.handle;
            let entry = OBJECT_TABLE.get(handle).map_err(exofs_to_bridge_error)?;
            if let Some(stat) = removable::stat_opened(&entry.blob_id) {
                return give(stat?);
            }
            if let Some(stat) = device_stat(entry.blob_id).or_else(|| stream_stat(entry.blob_id)) {
                write_user_typed(statx_ptr, linux_statx_from_stat(stat)).map_err(|_| FsBridgeError::Fault)?;
                return Ok(0);
            }
            let is_dir = blob_is_directory_by_id(&entry.blob_id);
            let kind = if is_dir {
                PATH_INDEX_KIND_DIR
            } else {
                PATH_INDEX_KIND_FILE
            };
            let statx = linux_statx_for_blob_meta(
                entry.blob_id,
                blob_len(&entry.blob_id).map_err(exofs_to_bridge_error)? as u64,
                kind,
                is_dir,
            );
            write_user_typed(statx_ptr, statx).map_err(|_| FsBridgeError::Fault)?;
            return Ok(0);
        } else if dirfd == AT_FDCWD {
            let normalized_path = resolve_path_with_symlinks(b".", true, false)?;
            let (blob_id, kind) = path_entry(&normalized_path)?;
            let statx = linux_statx_for_blob_meta(
                blob_id,
                blob_len(&blob_id).map_err(exofs_to_bridge_error)? as u64,
                kind,
                kind == PATH_INDEX_KIND_DIR,
            );
            write_user_typed(statx_ptr, statx).map_err(|_| FsBridgeError::Fault)?;
            return Ok(0);
        } else {
            return Err(FsBridgeError::Invalid);
        }
    }

    if path.is_empty() {
        return Err(FsBridgeError::NotFound);
    }

    let resolved_path = resolve_dirfd_path(dirfd, path, pid)?;
    let normalized_path = resolve_path_with_symlinks(&resolved_path, follow, false)?;
    let (blob_id, kind) = path_entry(&normalized_path)?;
    let statx = linux_statx_for_blob_meta(
        blob_id,
        blob_len(&blob_id).map_err(exofs_to_bridge_error)? as u64,
        kind,
        kind == PATH_INDEX_KIND_DIR,
    );
    write_user_typed(statx_ptr, statx).map_err(|_| FsBridgeError::Fault)?;
    Ok(0)
}

/// `utimensat(dirfd, pathname, times, flags)` and `futimens(fd, times)`.
pub fn fs_utimensat(
    dirfd: i32,
    path: Option<&[u8]>,
    times_ptr: u64,
    flags: u32,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const UTIME_NOW: i64 = (1 << 30) - 1;
    const UTIME_OMIT: i64 = (1 << 30) - 2;

    if flags & !AT_SYMLINK_NOFOLLOW != 0 {
        return Err(FsBridgeError::Invalid);
    }

    let blob_id = match path {
        None => {
            if dirfd < 0 {
                return Err(FsBridgeError::BadFd);
            }
            let handle = resolve_fd(pid, dirfd as u32)?.handle;
            let entry = OBJECT_TABLE.get(handle).map_err(exofs_to_bridge_error)?;
            if removable::opened(&entry.blob_id).is_some() {
                return Ok(0);
            }
            entry.blob_id
        }
        Some(p) => {
            if p.is_empty() {
                return Err(FsBridgeError::NotFound);
            }
            let resolved_path = resolve_dirfd_path(dirfd, p, pid)?;
            let follow = (flags & AT_SYMLINK_NOFOLLOW) == 0;
            if let Some(place) = removable::find(&resolved_path, follow) {
                return removable::keep_rights(&place);
            }
            let normalized = resolve_path_with_symlinks(&resolved_path, follow, false)?;
            let (bid, _) = path_entry(&normalized)?;
            bid
        }
    };

    if !may_change_rights(&blob_id, pid) {
        return Err(FsBridgeError::OpNotPermitted);
    }

    let now_ns = crate::scheduler::timer::clock::realtime_ns();
    let now_ts = LinuxTimespec {
        tv_sec: (now_ns / 1_000_000_000) as i64,
        tv_nsec: (now_ns % 1_000_000_000) as i64,
    };

    let (atim, mtim) = if times_ptr == 0 {
        (Some(now_ts), Some(now_ts))
    } else {
        let times =
            crate::syscall::validation::read_user_typed::<[LinuxTimespec; 2]>(times_ptr)
                .map_err(|_| FsBridgeError::Fault)?;
        let parse_ts = |ts: LinuxTimespec| -> Result<Option<LinuxTimespec>, FsBridgeError> {
            if ts.tv_nsec == UTIME_OMIT {
                Ok(None)
            } else if ts.tv_nsec == UTIME_NOW {
                Ok(Some(now_ts))
            } else if ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
                Err(FsBridgeError::Invalid)
            } else {
                Ok(Some(ts))
            }
        };
        (parse_ts(times[0])?, parse_ts(times[1])?)
    };

    upsert_times(blob_id, atim, mtim);
    Ok(0)
}

/// `memfd_create(name, flags)` -> anonymous in-memory file descriptor.
pub fn fs_memfd_create(_name: &[u8], flags: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    const MFD_CLOEXEC: u32 = 0x0001;
    const MFD_ALLOW_SEALING: u32 = 0x0002;
    const MFD_HUGETLB: u32 = 0x0004;
    const MFD_NOEXEC_SEAL: u32 = 0x0008;
    const MFD_EXEC: u32 = 0x0010;
    let allowed = MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_HUGETLB | MFD_NOEXEC_SEAL | MFD_EXEC;
    if (flags & !allowed) != 0 {
        return Err(FsBridgeError::Invalid);
    }

    let blob_id = next_pseudo_blob(PSEUDO_MEMFD_TAG);
    BLOB_CACHE
        .insert(blob_id, alloc::vec::Vec::new())
        .map_err(exofs_to_bridge_error)?;
    if let Err(err) = init_memfd_seals(blob_id, (flags & MFD_ALLOW_SEALING) != 0) {
        BLOB_CACHE.invalidate(&blob_id);
        return Err(err);
    }
    let handle = OBJECT_TABLE
        .open(blob_id, open_flags::O_RDWR, 0, 0, 0)
        .map_err(exofs_to_bridge_error)?;

    let fd_flags = open_flags::O_RDWR
        | if (flags & MFD_CLOEXEC) != 0 {
            O_CLOEXEC
        } else {
            0
        };
    if process_has_fd_table(pid) {
        if let Some(fd) = install_process_fd(pid, handle as u64, fd_flags) {
            return Ok(fd as i64);
        }
        let _ = OBJECT_TABLE.close(handle);
        return Err(FsBridgeError::NoMemory);
    }
    Ok(handle as i64)
}
