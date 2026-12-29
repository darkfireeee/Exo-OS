//! What `stat` says of a file.

use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::security::capability::files;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};
use crate::fs::exofs::store::BLOCK;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::ipc::core::types::IpcError;
use crate::syscall::validation::{copy_from_user, read_user_typed};
use super::super::{KernelFdKind, stored_mode, stored_times};
use super::linux::{LinuxStat, LinuxStatFs, LinuxStatx, LinuxStatxTimestamp};
use super::numbers::{
    DT_DIR, DT_LNK, DT_REG, DT_UNKNOWN, EXOFS_STATFS_MAGIC, PATH_INDEX_KIND_DIR,
    PATH_INDEX_KIND_FILE, PATH_INDEX_KIND_SYMLINK, STAT_BLOCK_SIZE, STAT_MODE_DIR, STAT_MODE_FILE,
    STAT_MODE_SYMLINK, S_IFIFO, S_IFSOCK,
};

#[inline]
pub fn statfs_snapshot() -> LinuxStatFs {
    let bsize = STAT_BLOCK_SIZE as u64;
    let store = crate::fs::exofs::store::mounted();
    let (total, free, files) = match store {
        Ok(Some(store)) => {
            let room = store.room();
            let free = room.for_files(BLOB_CACHE.unsaved());
            (room.total * BLOCK as u64, free * BLOCK as u64, room.contents)
        }
        // Without a disk, files live in memory.
        _ => (BLOB_CACHE.max_bytes(), BLOB_CACHE.max_bytes().saturating_sub(BLOB_CACHE.used_bytes()), BLOB_CACHE.n_entries() as u64),
    };
    let (blocks, free) = (total / bsize, free / bsize);

    LinuxStatFs {
        f_type: EXOFS_STATFS_MAGIC,
        f_bsize: bsize,
        f_blocks: blocks,
        f_bfree: free,
        f_bavail: free,
        f_files: files,
        f_ffree: u64::MAX / 2,
        f_fsid: [0x4558, 0x4F46],
        f_namelen: 255,
        f_frsize: bsize,
        f_flags: 0,
        f_spare: [0; 4],
    }
}

#[inline]
pub fn dirent_type_from_kind(kind: u8) -> u8 {
    match kind {
        PATH_INDEX_KIND_DIR => DT_DIR,
        PATH_INDEX_KIND_FILE => DT_REG,
        PATH_INDEX_KIND_SYMLINK => DT_LNK,
        _ => DT_UNKNOWN,
    }
}

#[inline]
pub fn inode_from_object_id(object_id: &ObjectId) -> u64 {
    let bytes = object_id.as_bytes();
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

pub fn default_stat_mode_for_kind(kind: u8, is_dir: bool) -> u32 {
    match kind {
        PATH_INDEX_KIND_DIR => STAT_MODE_DIR,
        PATH_INDEX_KIND_SYMLINK => STAT_MODE_SYMLINK,
        _ if is_dir => STAT_MODE_DIR,
        _ => STAT_MODE_FILE,
    }
}

pub fn stat_mode_for_blob(blob_id: &BlobId, kind: u8, is_dir: bool) -> u32 {
    stored_mode(blob_id).unwrap_or_else(|| default_stat_mode_for_kind(kind, is_dir))
}

#[inline]
pub fn inode_from_blob_id(blob_id: &BlobId) -> u64 {
    let bytes = blob_id.as_bytes();
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

#[inline]
pub fn blocks_for_size(size: u64) -> i64 {
    size.saturating_add(511).saturating_div(512) as i64
}

#[inline]
pub fn linux_stat_for_blob_meta(
    blob_id: BlobId,
    size: u64,
    kind: u8,
    is_dir: bool,
) -> LinuxStat {
    let (atim, mtim) = stored_times(&blob_id);
    let owner = crate::fs::exofs::syscall::attributes::get(&blob_id).unwrap_or_default();
    LinuxStat {
        st_dev: 0,
        st_ino: inode_from_blob_id(&blob_id),
        // 0 for a file without a name, that somebody still has open. A folder has only one.
        st_nlink: crate::fs::exofs::syscall::attributes::names(&blob_id).unwrap_or(1).into(),
        st_mode: stat_mode_for_blob(&blob_id, kind, is_dir),
        st_uid: owner.uid,
        st_gid: owner.gid,
        __pad0: 0,
        st_rdev: 0,
        st_size: size as i64,
        st_blksize: STAT_BLOCK_SIZE,
        st_blocks: blocks_for_size(size),
        st_atim: atim,
        st_mtim: mtim,
        st_ctim: mtim,
        __unused: [0; 3],
    }
}

/// What `fstat` says of a pipe, a socket or an `eventfd`. `None` for a file.
pub fn stream_stat(blob_id: BlobId) -> Option<LinuxStat> {
    let mode = match KernelFdKind::classify(blob_id) {
        KernelFdKind::Pipe(_) => S_IFIFO | 0o600,
        KernelFdKind::UnixSocket(_) | KernelFdKind::NetSocket(_) => S_IFSOCK | 0o777,
        kind if kind.is_stream() => 0o600,
        _ => return None,
    };
    Some(LinuxStat { st_mode: mode, ..linux_stat_for_blob_meta(blob_id, 0, PATH_INDEX_KIND_FILE, false) })
}

#[inline]
pub fn linux_statx_for_blob_meta(
    blob_id: BlobId,
    size: u64,
    kind: u8,
    is_dir: bool,
) -> LinuxStatx {
    let stat = linux_stat_for_blob_meta(blob_id, size, kind, is_dir);
    linux_statx_from_stat(stat)
}

#[inline]
pub fn linux_statx_from_stat(stat: LinuxStat) -> LinuxStatx {
    LinuxStatx {
        stx_mask: 0x0000_1FFF,
        stx_blksize: stat.st_blksize as u32,
        stx_attributes: 0,
        stx_nlink: stat.st_nlink as u32,
        stx_uid: stat.st_uid,
        stx_gid: stat.st_gid,
        stx_mode: stat.st_mode as u16,
        __spare0: 0,
        stx_ino: stat.st_ino,
        stx_size: stat.st_size as u64,
        stx_blocks: stat.st_blocks as u64,
        stx_attributes_mask: 0,
        stx_atime: LinuxStatxTimestamp {
            tv_sec: stat.st_atim.tv_sec,
            tv_nsec: stat.st_atim.tv_nsec as u32,
            __reserved: 0,
        },
        stx_btime: LinuxStatxTimestamp::default(),
        stx_ctime: LinuxStatxTimestamp {
            tv_sec: stat.st_ctim.tv_sec,
            tv_nsec: stat.st_ctim.tv_nsec as u32,
            __reserved: 0,
        },
        stx_mtime: LinuxStatxTimestamp {
            tv_sec: stat.st_mtim.tv_sec,
            tv_nsec: stat.st_mtim.tv_nsec as u32,
            __reserved: 0,
        },
        stx_rdev_major: 0,
        stx_rdev_minor: 0,
        stx_dev_major: 0,
        stx_dev_minor: 0,
        stx_mnt_id: 1,
        stx_dio_mem_align: 0,
        stx_dio_offset_align: 0,
        __spare3: [0; 12],
    }
}
