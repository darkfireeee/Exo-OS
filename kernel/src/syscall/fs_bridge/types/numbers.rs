//! Numbers of the calls: options, limits, and the kinds of pseudo-files.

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
use super::super::{OF_THE_SYSTEM};
use super::linux::LinuxDirent64;

pub const SEEK_SET: u32 = 0;

pub const SEEK_CUR: u32 = 1;

pub const SEEK_END: u32 = 2;

pub const AT_FDCWD: i32 = -100;

pub const F_DUPFD: u32 = 0;

pub const F_DUPFD_CLOEXEC: u32 = 1030;

pub const F_GETFD: u32 = 1;

pub const F_SETFD: u32 = 2;

pub const F_GETFL: u32 = 3;

pub const F_SETFL: u32 = 4;

pub const F_GETLK: u32 = 5;

pub const F_SETLK: u32 = 6;

pub const F_SETLKW: u32 = 7;

pub const F_RDLCK: i16 = 0;

pub const F_WRLCK: i16 = 1;

pub const F_UNLCK: i16 = 2;

pub const FD_CLOEXEC: u64 = 1;

pub const O_CLOEXEC: u32 = 0o2000000;

pub const O_NONBLOCK: u32 = 0x0800;

pub const EFD_SEMAPHORE: u32 = 0x0001;

pub const LOCK_SH: u32 = 1;

pub const LOCK_EX: u32 = 2;

pub const LOCK_NB: u32 = 4;

pub const LOCK_UN: u32 = 8;

pub const POLLIN: i16 = 0x0001;

pub const POLLOUT: i16 = 0x0004;

pub const POLLERR: i16 = 0x0008;

pub const POLLHUP: i16 = 0x0010;

pub const POLLNVAL: i16 = 0x0020;

pub const POLLRDHUP: i16 = 0x2000;

pub const EPOLL_CLOEXEC: u32 = O_CLOEXEC;

pub const EPOLL_CTL_ADD: i32 = 1;

pub const EPOLL_CTL_DEL: i32 = 2;

pub const EPOLL_CTL_MOD: i32 = 3;

pub const EPOLLIN: u32 = 0x0001;
pub const EPOLLOUT: u32 = 0x0004;
pub const EPOLLERR: u32 = 0x0008;
pub const EPOLLHUP: u32 = 0x0010;
pub const EPOLLRDHUP: u32 = 0x2000;
pub const EPOLLONESHOT: u32 = 1 << 30;
pub const EPOLLET: u32 = 1 << 31;

pub const FIONREAD: u64 = 0x541B;

pub const FIONBIO: u64 = 0x5421;

pub const FALLOC_FL_KEEP_SIZE: u32 = 0x01;

pub const SYNC_FILE_RANGE_WAIT_BEFORE: u32 = 0x01;

pub const SYNC_FILE_RANGE_WRITE: u32 = 0x02;

pub const SYNC_FILE_RANGE_WAIT_AFTER: u32 = 0x04;

pub const RLIMIT_NOFILE: u32 = 7;

pub const RLIMIT_NLIMITS: u32 = 16;

pub const STAT_BLOCK_SIZE: i64 = 4096;

pub const EXOFS_STATFS_MAGIC: u64 = 0x4558_4F46;

pub const STAT_MODE_DIR: u32 = 0o040000 | 0o755;

pub const STAT_MODE_FILE: u32 = 0o100000 | OF_THE_SYSTEM;

pub const STAT_MODE_SYMLINK: u32 = 0o120000 | 0o777;

pub const TTY_PTS0_HANDLE: u32 = 0xffff_ff01;

pub const TTY_SERVER_ENDPOINT_NAME: &[u8] = b"tty_server";

pub const TTY_MSG_READ_LINE: u32 = 0x131;

pub const TTY_MSG_WRITE: u32 = 0x132;

pub const TTY_MSG_IOCTL: u32 = 0x133;

pub const TTY_LINE_MAX: usize = 184;

// PATCH-TTY-01: timeout reduced from 5 s to 500 ms.
// A user write() waiting 5 s on a slow tty_server freezes the shell.
// 500 ms is sufficient to absorb normal IPC contention.
pub const TTY_SEND_TIMEOUT_NS: u64 = 500_000_000;

pub const PATH_INDEX_KIND_DIR: u8 = 0;

pub const PATH_INDEX_KIND_FILE: u8 = 1;

pub const PATH_INDEX_KIND_SYMLINK: u8 = 2;

pub const DT_UNKNOWN: u8 = 0;

pub const DT_DIR: u8 = 4;

pub const DT_REG: u8 = 8;

pub const DT_LNK: u8 = 10;

pub const PSEUDO_PIPE_TAG: u8 = 0xF1;

pub const PSEUDO_EVENTFD_TAG: u8 = 0xE7;

pub const PSEUDO_EPOLL_TAG: u8 = 0xE9;

pub const PSEUDO_TIMERFD_TAG: u8 = 0xE1;

pub const PSEUDO_DEVICE_TAG: u8 = 0xDE;

pub const PSEUDO_SIGNALFD_TAG: u8 = 0xE3;

pub const PSEUDO_PIDFD_TAG: u8 = 0xE5;

pub const PSEUDO_INOTIFY_TAG: u8 = 0x1D;

pub const PSEUDO_SOCKET_TAG: u8 = 0x5C;

pub const PSEUDO_NET_SOCKET_TAG: u8 = 0x5E;

pub const PSEUDO_MEMFD_TAG: u8 = 0xFD;

/// File of a USB stick: see `removable`.
pub const PSEUDO_REMOVABLE_TAG: u8 = 0xB5;

/// A local socket that has a name.
pub const S_IFSOCK: u32 = 0o140_000;

pub const S_IFMT: u32 = 0o170000;

pub const S_IFIFO: u32 = 0o010000;

pub const S_IFDIR: u32 = 0o040000;

pub const S_IFREG: u32 = 0o100000;

#[cfg(test)]
pub const STAT_MODE_MASK: u32 = 0o170000;

pub const DIRENT64_HEADER_SIZE: usize = size_of::<LinuxDirent64>();
/// Descriptor flag preventing `SCM_RIGHTS` delegation (S3).
pub const FD_NO_DELEGATE: u32 = 0x8000_0000;
