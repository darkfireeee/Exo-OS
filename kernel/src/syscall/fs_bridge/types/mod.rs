//! # syscall/fs_bridge/types

#![allow(unused_imports)]

mod errors;
mod exec_policy;
mod linux;
mod memfd;
mod numbers;
mod stat;
mod steps;
mod unlinked;

pub use errors::{
    FsBridgeError, bridge_result, errno_to_fs_error, exofs_to_bridge_error, ipc_to_fs_error,
};
pub use exec_policy::{
    BLOB_EXEC_NOEXEC_MOUNT, BLOB_EXEC_POLICY, BLOB_EXEC_TRUSTED_SYSTEM, BLOB_EXEC_WRITTEN_RUNTIME,
    BlobExecPolicyRecord, blob_exec_policy_flags, is_noexec_mount_path, is_trusted_system_exec_path,
    note_written_file, remove_blob_exec_policy, update_blob_exec_policy,
};
pub use linux::{
    LinuxDirent64, LinuxEpollEvent, LinuxFlock, LinuxIovec, LinuxPollFd, LinuxRlimit, LinuxStat,
    LinuxStatFs, LinuxStatx, LinuxStatxTimestamp, LinuxTimespec, LinuxTimeval,
};
pub use memfd::{
    F_ADD_SEALS, F_GET_SEALS, F_SEAL_ALL, F_SEAL_GROW, F_SEAL_SEAL, F_SEAL_SHRINK, F_SEAL_WRITE,
    MAX_MEMFD_SEALS_ENTRIES, MEMFD_SEALS, MemfdSealRecord, add_memfd_seals, get_memfd_seals,
    init_memfd_seals, remove_memfd_seals,
};
pub use numbers::{
    AT_FDCWD, DIRENT64_HEADER_SIZE, DT_DIR, DT_LNK, DT_REG, DT_UNKNOWN, EFD_SEMAPHORE, EPOLLERR,
    EPOLLET, EPOLLHUP, EPOLLIN, EPOLLONESHOT, EPOLLOUT, EPOLLRDHUP, EPOLL_CLOEXEC, EPOLL_CTL_ADD,
    EPOLL_CTL_DEL, EPOLL_CTL_MOD, EXOFS_STATFS_MAGIC, FALLOC_FL_KEEP_SIZE, FD_CLOEXEC,
    FD_NO_DELEGATE, FIONBIO, FIONREAD, F_DUPFD, F_DUPFD_CLOEXEC, F_GETFD, F_GETFL, F_GETLK, F_RDLCK,
    F_SETFD, F_SETFL, F_SETLK, F_SETLKW, F_UNLCK, F_WRLCK, LOCK_EX, LOCK_NB, LOCK_SH, LOCK_UN,
    O_CLOEXEC, O_NONBLOCK, PATH_INDEX_KIND_DIR, PATH_INDEX_KIND_FILE, PATH_INDEX_KIND_SYMLINK,
    POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, POLLRDHUP, PSEUDO_DEVICE_TAG, PSEUDO_EPOLL_TAG,
    PSEUDO_EVENTFD_TAG, PSEUDO_INOTIFY_TAG, PSEUDO_MEMFD_TAG, PSEUDO_NET_SOCKET_TAG,
    PSEUDO_PIDFD_TAG, PSEUDO_PIPE_TAG, PSEUDO_REMOVABLE_TAG, PSEUDO_SIGNALFD_TAG, PSEUDO_SOCKET_TAG,
    PSEUDO_TIMERFD_TAG, RLIMIT_NLIMITS, RLIMIT_NOFILE, SEEK_CUR, SEEK_END, SEEK_SET,
    STAT_BLOCK_SIZE, STAT_MODE_DIR, STAT_MODE_FILE, STAT_MODE_SYMLINK, SYNC_FILE_RANGE_WAIT_AFTER,
    SYNC_FILE_RANGE_WAIT_BEFORE, SYNC_FILE_RANGE_WRITE, S_IFDIR, S_IFIFO, S_IFMT, S_IFREG, S_IFSOCK,
    TTY_LINE_MAX, TTY_MSG_IOCTL, TTY_MSG_READ_LINE, TTY_MSG_WRITE, TTY_PTS0_HANDLE,
    TTY_SEND_TIMEOUT_NS, TTY_SERVER_ENDPOINT_NAME,
};
#[cfg(test)]
pub use numbers::STAT_MODE_MASK;
pub use stat::{
    blocks_for_size, default_stat_mode_for_kind, dirent_type_from_kind, inode_from_blob_id,
    inode_from_object_id, linux_stat_for_blob_meta, linux_statx_for_blob_meta,
    linux_statx_from_stat, stat_mode_for_blob, statfs_snapshot, stream_stat,
};
pub use steps::{
    NEXT_PSEUDO_ID, POSIX_UMASK, TTY_ENDPOINT_CACHE, TTY_STDIN, close_exec_handles_for_pid,
    close_handle_on_exit, dup_handle_for_fork, fs_link_with_follow, read_signed_offset,
    read_user_bytes, vec_with_zeroes, vectored_io,
};
pub use unlinked::{
    DEFERRED_UNLINK_BLOBS, MAX_DEFERRED_UNLINKS_GLOBAL, MAX_DEFERRED_UNLINKS_PER_PID,
    NEXT_UNLINK_GEN, is_deferred_unlink, mark_deferred_unlink_for_pid, take_deferred_unlink,
};

use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::security::capability::files;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::ipc::core::types::IpcError;
use crate::syscall::validation::{copy_from_user, read_user_typed};

use super::{TtyReplyWire, TtyRequestWire};

const _: () = assert!(size_of::<TtyRequestWire>() == 216);

const _: () = assert!(size_of::<TtyReplyWire>() == 200);

const _: () = assert!(size_of::<LinuxStat>() == 144);
const _: () = assert!(DIRENT64_HEADER_SIZE == 19);

const _: () = assert!(size_of::<LinuxIovec>() == 16);

const _: () = assert!(size_of::<LinuxFlock>() == 32);

const _: () = assert!(size_of::<LinuxStatFs>() == 120);

const _: () = assert!(size_of::<LinuxPollFd>() == 8);

const _: () = assert!(size_of::<LinuxEpollEvent>() == 12);

const _: () = assert!(size_of::<LinuxRlimit>() == 16);

const _: () = assert!(size_of::<LinuxStatx>() == 256);
