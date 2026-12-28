//! Small steps that several calls share: vectors, offsets, bytes of a program, files at a fork and at an exit.

use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::security::capability::files;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::ipc::core::types::IpcError;
use crate::scheduler::sync::spinlock::SpinLock;
use crate::syscall::validation::{IO_BUF_MAX, copy_from_user, read_user_typed};
use super::super::{
    TtyInputBuffer, check_name_change, check_open, close_handle_of,
    close_object_handle_with_cleanup, find_path, give_name, is_fs_ready, is_tty_handle_u64,
    may_change_rights, removable,
};
use super::errors::FsBridgeError;
use super::linux::LinuxIovec;
use super::numbers::PATH_INDEX_KIND_DIR;

pub static NEXT_PSEUDO_ID: AtomicU64 = AtomicU64::new(1);

pub static POSIX_UMASK: AtomicU32 = AtomicU32::new(0o022);

pub static TTY_ENDPOINT_CACHE: AtomicU64 = AtomicU64::new(0);

pub static TTY_STDIN: Mutex<TtyInputBuffer> = Mutex::new(TtyInputBuffer::new());

#[inline]
pub fn vectored_io<F>(iov_ptr: u64, iovcnt: u32, mut op: F) -> Result<i64, FsBridgeError>
where
    F: FnMut(u64, usize) -> Result<i64, FsBridgeError>,
{
    if iovcnt > 1024 {
        return Err(FsBridgeError::Invalid);
    }
    if iovcnt == 0 {
        return Ok(0);
    }
    if iov_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }

    let mut total = 0i64;
    let mut i = 0u32;
    while i < iovcnt {
        let addr = iov_ptr
            .checked_add((i as u64).saturating_mul(size_of::<LinuxIovec>() as u64))
            .ok_or(FsBridgeError::Fault)?;
        let iov = read_user_typed::<LinuxIovec>(addr).map_err(|_| FsBridgeError::Fault)?;
        if iov.iov_len != 0 {
            if iov.iov_len > isize::MAX as u64 {
                return Err(FsBridgeError::Invalid);
            }
            // One call moves `IO_BUF_MAX` bytes at most, in all: the kernel may hold them at once. A shorter count
            // than asked for is what POSIX allows.
            let room = IO_BUF_MAX - total as usize;
            if room == 0 {
                break;
            }
            let n = op(iov.iov_base, (iov.iov_len as usize).min(room))?;
            total = total.checked_add(n).ok_or(FsBridgeError::Invalid)?;
            if n == 0 || n < iov.iov_len as i64 {
                break;
            }
        }
        i = i.wrapping_add(1);
    }
    Ok(total)
}

/// Duplicate an opaque handle in OBJECT_TABLE during `fork()`. `None`: no room. The child must not have the same
/// handle: closing it once would close it for both.
pub fn dup_handle_for_fork(handle: u64) -> Option<u64> {
    if is_tty_handle_u64(handle) {
        return Some(handle);
    }
    OBJECT_TABLE.dup_checked_for_owner(u32::try_from(handle).ok()?, 0).ok().map(u64::from)
}

/// Close the opaque handles removed from a PCB by execve(O_CLOEXEC).
pub fn close_exec_handles_for_pid(pid: u32, handles: &[u64]) {
    for &handle in handles {
        close_handle_of(pid, handle);
    }
}

#[inline]
pub fn fs_link_with_follow(
    old_path: &[u8],
    new_path: &[u8],
    follow_last: bool,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    // From here to the end, no other program changes a name.
    let _names = crate::fs::exofs::syscall::blob_names::lock_names();
    if removable::find(old_path, follow_last).or_else(|| removable::find(new_path, false)).is_some() {
        return Err(FsBridgeError::OpNotPermitted);
    }
    let old = find_path(old_path, follow_last)?;
    let (src_blob_id, src_kind) = old.existing()?;
    let new = find_path(new_path, false)?;
    if new.is_root() {
        return Err(FsBridgeError::PermDenied);
    }
    if new.entry.is_some() {
        return Err(FsBridgeError::Exists);
    }

    if src_kind == PATH_INDEX_KIND_DIR {
        return Err(FsBridgeError::PermDenied);
    }

    check_name_change(&new.path, &new.folder, None, pid)?;
    // A name keeps the file for ever, even once its owner has removed it.
    if !may_change_rights(&src_blob_id, pid) {
        check_open(&src_blob_id, true, true, pid)?;
    }
    // Its new name may be in a folder that this program was given.
    files::check(pid, &old.path, Some(&src_blob_id), files::wanted(true, true))?;
    give_name(&new.folder, new.name(), src_blob_id, src_kind)?;
    Ok(0)
}

#[inline]
pub fn vec_with_zeroes(len: usize) -> Result<Vec<u8>, FsBridgeError> {
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| FsBridgeError::NoMemory)?;
    out.resize(len, 0);
    Ok(out)
}

/// Bytes of a program, copied into the memory of the kernel.
pub struct UserBytes(Vec<u8>);

/// Buffers that wait for the next write: most writes are small, and there are many of them.
static SPARE: SpinLock<[Option<Vec<u8>>; 8]> = SpinLock::new([const { None }; 8]);

impl UserBytes {
    /// Size of a buffer that is used again.
    const SMALL: usize = 16 << 10;
}

impl core::ops::Deref for UserBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for UserBytes {
    fn drop(&mut self) {
        if self.0.capacity() == Self::SMALL {
            let mut buffer = core::mem::take(&mut self.0);
            buffer.clear();
            if let Some(place) = SPARE.lock().iter_mut().find(|place| place.is_none()) {
                *place = Some(buffer);
            }
        }
    }
}

#[inline]
pub fn read_user_bytes(ptr: u64, len: usize) -> Result<UserBytes, FsBridgeError> {
    if ptr == 0 && len != 0 {
        return Err(FsBridgeError::Fault);
    }
    let spare = if len <= UserBytes::SMALL { SPARE.lock().iter_mut().find_map(Option::take) } else { None };
    let mut input = UserBytes(spare.unwrap_or_default());
    if input.0.capacity() < len {
        input.0.try_reserve_exact(len.max(UserBytes::SMALL)).map_err(|_| FsBridgeError::NoMemory)?;
    }
    if len != 0 {
        copy_from_user(input.0.as_mut_ptr(), ptr as *const u8, len)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    // SAFETY: the capacity is `len` at least, and all of these bytes were just written.
    unsafe { input.0.set_len(len) };
    Ok(input)
}

#[inline]
pub fn read_signed_offset(ptr: u64) -> Result<u64, FsBridgeError> {
    let value = read_user_typed::<i64>(ptr).map_err(|_| FsBridgeError::Fault)?;
    if value < 0 {
        return Err(FsBridgeError::Invalid);
    }
    Ok(value as u64)
}
