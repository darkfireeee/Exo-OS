//! validation.rs — Userspace<->kernel helpers for ExoFS syscalls (no_std).
//!
//! RULE 9  : copy_from_user() for EVERY incoming userspace pointer.
//! RULE 10 : PATH_MAX buffers allocated on the heap (Vec), never on the stack.
//! RECUR-01: zero `for` loops, `while` only.
//! OOM-02  : try_reserve() before every push().
//! ARITH-02: saturating_*/checked_div/wrapping_* only.

#![allow(clippy::let_and_return)]

use crate::fs::exofs::core::rights::{
    ALL_RIGHTS, RIGHT_CREATE, RIGHT_DELETE, RIGHT_GC_TRIGGER, RIGHT_INSPECT_CONTENT, RIGHT_LIST,
    RIGHT_READ, RIGHT_RELATION_CREATE, RIGHT_SETMETA, RIGHT_SNAPSHOT_CREATE, RIGHT_STAT,
    RIGHT_WRITE,
};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::syscall::validation::{SyscallError, UserStr};
use alloc::vec::Vec;
use core::mem::{self, MaybeUninit};

// ─────────────────────────────────────────────────────────────────────────────
// Bounds constants
// ─────────────────────────────────────────────────────────────────────────────

pub const EXOFS_PATH_MAX: usize = 4_096;
pub const EXOFS_NAME_MAX: usize = 255;
pub const EXOFS_BLOB_MAX: usize = 16 * 1_024 * 1_024;
pub const EXOFS_META_MAX: usize = 1_024;
pub const EXOFS_LIST_MAX: usize = 256 * 32;
pub const EXOFS_SNAP_LIST_MAX: usize = 128;
pub const EXOFS_SNAP_NAME_MAX: usize = 64;
pub const EXOFS_FD_INVALID: u32 = u32::MAX;
pub const EXOFS_FD_MIN: u32 = 4;
pub const EXOFS_FD_MAX: u32 = 65_535;

// ─────────────────────────────────────────────────────────────────────────────
// POSIX errno codes
// ─────────────────────────────────────────────────────────────────────────────

pub const EPERM: i64 = -1;
pub const ENOENT: i64 = -2;
pub const EIO: i64 = -5;
pub const EBADF: i64 = -9;
pub const ENOMEM: i64 = -12;
pub const EACCES: i64 = -13;
pub const EFAULT: i64 = -14;
pub const EBUSY: i64 = -16;
pub const EEXIST: i64 = -17;
pub const ENODIR: i64 = -20;
pub const EINVAL: i64 = -22;
pub const ENOSPC: i64 = -28;
pub const ENOSYS: i64 = -38;
pub const ERANGE: i64 = -34;
pub const EPROTO: i64 = -71;
pub const EBADMSG: i64 = -74;
pub const EOVERFLOW: i64 = -75;
pub const ENOTSUP: i64 = -95;
pub const EKEYREV: i64 = -126;
pub const ENOEPOCH: i64 = -130;
pub const EGCFULL: i64 = -131;
pub const EQUOTA: i64 = -132;
pub const EEPOCHFULL: i64 = -133;
pub const ECOMMIT: i64 = -134;

/// Checks the Zero-Trust MLS file access policy for the current process.
pub(crate) fn check_exofs_zt_access(check_read: bool, check_write: bool) -> Result<(), i64> {
    let tcb = crate::scheduler::core::switch::current_thread_raw();
    let pid = if !tcb.is_null() {
        // SAFETY: current_thread_raw() returns the active TCB on this CPU during the syscall.
        unsafe { (*tcb).pid.0 }
    } else {
        0u32
    };
    if pid == 0 {
        return Ok(());
    }
    let ctx = crate::security::zero_trust::context_for_caller(pid, 0);
    let label = crate::security::zero_trust::SecurityLabel::user_default();
    if check_read && crate::security::zero_trust::verify_file_read(&ctx, label, 0).is_err() {
        return Err(EACCES);
    }
    if check_write && crate::security::zero_trust::verify_file_write(&ctx, label, 0).is_err() {
        return Err(EACCES);
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// ExofsError -> POSIX errno
// ─────────────────────────────────────────────────────────────────────────────

#[inline]
pub fn exofs_err_to_errno(e: ExofsError) -> i64 {
    match e {
        ExofsError::NoMemory => ENOMEM,
        ExofsError::NoSpace => ENOSPC,
        ExofsError::IoError => EIO,
        ExofsError::PartialWrite => EIO,
        ExofsError::OffsetOverflow => EOVERFLOW,
        ExofsError::InvalidMagic => EBADMSG,
        ExofsError::ChecksumMismatch => EBADMSG,
        ExofsError::IncompatibleVersion => EPROTO,
        ExofsError::CorruptedStructure => EBADMSG,
        ExofsError::CorruptedChain => EBADMSG,
        ExofsError::ObjectNotFound => ENOENT,
        ExofsError::BlobNotFound => ENOENT,
        ExofsError::ObjectAlreadyExists => EEXIST,
        ExofsError::WrongObjectKind => EINVAL,
        ExofsError::WrongObjectClass => EINVAL,
        ExofsError::InvalidPathComponent => EINVAL,
        ExofsError::PathTooLong => ERANGE,
        ExofsError::TooManySymlinks => ERANGE,
        ExofsError::DirectoryNotEmpty => EBUSY,
        ExofsError::NotADirectory => ENODIR,
        ExofsError::PermissionDenied => EACCES,
        ExofsError::QuotaExceeded => EQUOTA,
        ExofsError::SecretBlobIdLeakPrevented => EACCES,
        ExofsError::NoValidEpoch => ENOEPOCH,
        ExofsError::EpochFull => EEPOCHFULL,
        ExofsError::CommitInProgress => ECOMMIT,
        ExofsError::GcQueueFull => EGCFULL,
        ExofsError::RefCountUnderflow => EIO,
        ExofsError::NotSupported => ENOTSUP,
        ExofsError::InvalidArgument => EINVAL,
        ExofsError::InternalError => EIO,
        _ => EIO,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Capability checks (Phase 2)
// ─────────────────────────────────────────────────────────────────────────────

/// Capability type expected by an ExoFS handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityType {
    ExoFsPathResolve,
    ExoFsOpenRead,
    ExoFsOpenWrite,
    ExoFsObjectRead,
    ExoFsObjectWrite,
    ExoFsObjectCreate,
    ExoFsObjectDelete,
    ExoFsObjectStat,
    ExoFsObjectSetMeta,
    ExoFsGetContentHash,
    ExoFsSnapshotCreate,
    ExoFsSnapshotMount,
    ExoFsRelationCreate,
    ExoFsRelationQuery,
    ExoFsGcTrigger,
    ExoFsEpochCommit,
    ExoFsOpenByPathRead,
    ExoFsOpenByPathWrite,
    ExoFsReaddir,
}

#[inline]
pub const fn required_right_for(cap: CapabilityType) -> u32 {
    match cap {
        CapabilityType::ExoFsPathResolve => RIGHT_READ,
        CapabilityType::ExoFsOpenRead => RIGHT_READ,
        CapabilityType::ExoFsOpenWrite => RIGHT_WRITE,
        CapabilityType::ExoFsObjectRead => RIGHT_READ,
        CapabilityType::ExoFsObjectWrite => RIGHT_WRITE,
        CapabilityType::ExoFsObjectCreate => RIGHT_CREATE,
        CapabilityType::ExoFsObjectDelete => RIGHT_DELETE,
        CapabilityType::ExoFsObjectStat => RIGHT_STAT,
        CapabilityType::ExoFsObjectSetMeta => RIGHT_SETMETA,
        CapabilityType::ExoFsGetContentHash => RIGHT_INSPECT_CONTENT,
        CapabilityType::ExoFsSnapshotCreate => RIGHT_SNAPSHOT_CREATE,
        CapabilityType::ExoFsSnapshotMount => RIGHT_READ,
        CapabilityType::ExoFsRelationCreate => RIGHT_RELATION_CREATE,
        CapabilityType::ExoFsRelationQuery => RIGHT_READ,
        CapabilityType::ExoFsGcTrigger => RIGHT_GC_TRIGGER,
        CapabilityType::ExoFsEpochCommit => RIGHT_WRITE,
        CapabilityType::ExoFsOpenByPathRead => RIGHT_READ,
        CapabilityType::ExoFsOpenByPathWrite => RIGHT_WRITE,
        CapabilityType::ExoFsReaddir => RIGHT_LIST,
    }
}

/// Checks ExoFS capability rights.
///
/// `cap_rights_raw` is interpreted as an ExoFS rights bitmask (u32).
/// Returns `EPERM` if the required right is missing.
#[inline]
pub fn verify_cap(cap_rights_raw: u64, cap: CapabilityType) -> Result<(), i64> {
    let effective = (cap_rights_raw as u32) & ALL_RIGHTS;
    let required = required_right_for(cap);
    if effective & required == required {
        Ok(())
    } else {
        Err(EPERM)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// copy_from_user / copy_to_user
// ─────────────────────────────────────────────────────────────────────────────

/// Copies `len` bytes from userspace (`src`) into kernel buffer `dst`.
///
/// # Safety
/// `dst` must be a valid kernel buffer >= `len` bytes.
/// `src` is a non-null userspace address (verified by the caller).
#[inline]
pub unsafe fn copy_from_user(dst: *mut u8, src: *const u8, len: usize) -> ExofsResult<()> {
    if src.is_null() || dst.is_null() {
        return Err(ExofsError::InvalidArgument);
    }
    let src_addr = src as u64;
    if src_addr >= crate::syscall::validation::USER_ADDR_MAX
        || src_addr.checked_add(len as u64).map_or(true, |end| end > crate::syscall::validation::USER_ADDR_MAX)
    {
        return Err(ExofsError::InvalidArgument);
    }
    // The range alone proves nothing: the kernel itself is mapped below USER_ADDR_MAX.
    // The common copy checks that every page belongs to the program.
    crate::syscall::validation::copy_from_user(dst, src, len).map_err(|_| ExofsError::InvalidArgument)
}

/// Copies `len` bytes from kernel buffer `src` to userspace `dst`.
///
/// # Safety
/// `src` must be a valid kernel buffer >= `len` bytes.
/// `dst` is a non-null userspace address (verified by the caller).
#[inline]
pub unsafe fn copy_to_user(dst: *mut u8, src: *const u8, len: usize) -> ExofsResult<()> {
    if dst.is_null() || src.is_null() {
        return Err(ExofsError::InvalidArgument);
    }
    let dst_addr = dst as u64;
    if dst_addr >= crate::syscall::validation::USER_ADDR_MAX
        || dst_addr.checked_add(len as u64).map_or(true, |end| end > crate::syscall::validation::USER_ADDR_MAX)
    {
        return Err(ExofsError::InvalidArgument);
    }
    // Same as `copy_from_user`; every page must also be writable by the program.
    crate::syscall::validation::copy_to_user(dst, src, len).map_err(|_| ExofsError::InvalidArgument)
}

/// Copies a struct `T` from userspace.
///
/// # Safety
/// `ptr` must be aligned to `align_of::<T>()` and point to at least
/// `size_of::<T>()` valid bytes in userspace.
#[inline]
pub unsafe fn copy_struct_from_user<T: Copy>(ptr: u64) -> ExofsResult<T> {
    if ptr == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    if (ptr as usize) % mem::align_of::<T>() != 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let mut val = mem::MaybeUninit::<T>::uninit();
    copy_from_user(
        val.as_mut_ptr() as *mut u8,
        ptr as *const u8,
        mem::size_of::<T>(),
    )?;
    Ok(val.assume_init())
}

/// Writes a struct `T` to userspace.
///
/// # Safety
/// `ptr` must point to an aligned userspace buffer.
#[inline]
pub unsafe fn copy_struct_to_user<T: Copy>(ptr: u64, val: &T) -> ExofsResult<()> {
    if ptr == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    if (ptr as usize) % mem::align_of::<T>() != 0 {
        return Err(ExofsError::InvalidArgument);
    }
    copy_to_user(
        ptr as *mut u8,
        val as *const T as *const u8,
        mem::size_of::<T>(),
    )
}

/// Writes a struct `T` to userspace and converts the error to errno.
#[inline]
pub fn write_user_struct<T: Copy>(dst: u64, val: &T) -> Result<(), i64> {
    if dst == 0 {
        return Err(EFAULT);
    }
    // SAFETY: `copy_struct_to_user` validates alignment and copies exactly
    // `size_of::<T>()` bytes from a valid kernel reference.
    unsafe { copy_struct_to_user::<T>(dst, val).map_err(|_| EFAULT) }
}

/// Copies a POD struct from a kernel slice.
#[inline]
pub fn read_kernel_struct_from_bytes<T: Copy>(src: &[u8]) -> ExofsResult<T> {
    let size = mem::size_of::<T>();
    if src.len() < size {
        return Err(ExofsError::CorruptedStructure);
    }
    let mut out = MaybeUninit::<T>::uninit();
    // SAFETY: `src` is bounded to at least `size_of::<T>()`; `out` points to
    // an uninitialized region of the same size and does not overlap `src`.
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), out.as_mut_ptr() as *mut u8, size);
        Ok(out.assume_init())
    }
}

/// Copies a kernel slice into an existing POD struct.
#[inline]
pub fn copy_kernel_bytes_to_struct<T: Copy>(dst: &mut T, src: &[u8]) -> ExofsResult<()> {
    let size = mem::size_of::<T>();
    if src.len() < size {
        return Err(ExofsError::CorruptedStructure);
    }
    // SAFETY: `dst` is a valid kernel reference of `size_of::<T>()` bytes,
    // and `src` has been bounded to at least that size.
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut T as *mut u8, size);
    }
    Ok(())
}

/// Serializes a POD struct into a byte array.
#[inline]
pub fn kernel_struct_to_bytes<T: Copy, const N: usize>(val: &T) -> [u8; N] {
    let mut out = [0u8; N];
    if mem::size_of::<T>() != N {
        return out;
    }
    // SAFETY: `out` has the exact size of `T`; byte-by-byte read without
    // creating an aliased typed reference.
    unsafe {
        core::ptr::copy_nonoverlapping(val as *const T as *const u8, out.as_mut_ptr(), N);
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Heap-allocated helpers (RULE 10)
// ─────────────────────────────────────────────────────────────────────────────

/// Reads a C-string path from userspace into a heap-allocated `Vec`.
/// Returns the length (excluding NUL).
pub fn read_user_path_heap(ptr: u64, out: &mut Vec<u8>) -> Result<usize, i64> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    // Stops at the NUL: the memory after a short path may not belong to the program.
    let path = UserStr::from_user(ptr, EXOFS_PATH_MAX).map_err(|e| match e {
        SyscallError::TooBig => ERANGE,
        _ => EFAULT,
    })?;
    if path.is_empty() {
        return Err(EINVAL);
    }
    out.clear();
    out.try_reserve(path.len()).map_err(|_| ENOMEM)?;
    out.extend_from_slice(path.as_bytes());
    Ok(path.len())
}

/// Reads a short name (<= `max`, <= EXOFS_NAME_MAX) from userspace.
pub fn read_user_name_heap(ptr: u64, max: usize, out: &mut Vec<u8>) -> Result<usize, i64> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let cap = max.min(EXOFS_NAME_MAX).saturating_add(1);
    out.clear();
    out.try_reserve(cap).map_err(|_| ENOMEM)?;
    out.resize(cap, 0u8);
    // SAFETY: security invariant verified by the calling function's preconditions.
    unsafe {
        copy_from_user(out.as_mut_ptr(), ptr as *const u8, cap).map_err(|_| EFAULT)?;
    }
    let mut i = 0usize;
    while i < cap {
        if out[i] == 0 {
            break;
        }
        i = i.wrapping_add(1);
    }
    if i == 0 {
        return Err(EINVAL);
    }
    Ok(i)
}

/// Reads a bounded binary buffer from userspace.
pub fn read_user_buf(ptr: u64, len: u64, out: &mut Vec<u8>) -> Result<(), i64> {
    let len = len as usize;
    if ptr == 0 {
        return Err(EFAULT);
    }
    if len == 0 {
        return Err(EINVAL);
    }
    if len > EXOFS_BLOB_MAX {
        return Err(ERANGE);
    }
    out.clear();
    out.try_reserve(len).map_err(|_| ENOMEM)?;
    out.resize(len, 0u8);
    // SAFETY: security invariant verified by the calling function's preconditions.
    unsafe {
        copy_from_user(out.as_mut_ptr(), ptr as *const u8, len).map_err(|_| EFAULT)?;
    }
    Ok(())
}

/// Writes a kernel buffer to userspace.
pub fn write_user_buf(dst: u64, src: &[u8]) -> Result<(), i64> {
    if dst == 0 {
        return Err(EFAULT);
    }
    if src.is_empty() {
        return Ok(());
    }
    // SAFETY: security invariant verified by the calling function's preconditions.
    unsafe {
        copy_to_user(dst as *mut u8, src.as_ptr(), src.len()).map_err(|_| EFAULT)?;
    }
    Ok(())
}

/// Writes an optional u64 to userspace (no-op if null pointer).
#[inline]
pub fn write_user_u64_opt(dst: u64, val: u64) -> Result<(), i64> {
    if dst == 0 {
        return Ok(());
    }
    write_user_buf(dst, &val.to_le_bytes())
}

/// Writes an optional u32 to userspace.
#[inline]
pub fn write_user_u32_opt(dst: u64, val: u32) -> Result<(), i64> {
    if dst == 0 {
        return Ok(());
    }
    write_user_buf(dst, &val.to_le_bytes())
}

/// Writes an optional i64 to userspace.
#[inline]
pub fn write_user_i64_opt(dst: u64, val: i64) -> Result<(), i64> {
    if dst == 0 {
        return Ok(());
    }
    write_user_buf(dst, &val.to_le_bytes())
}

// ─────────────────────────────────────────────────────────────────────────────
// Syscall argument validators
// ─────────────────────────────────────────────────────────────────────────────

/// Validates an ExoFS fd number (4 <= fd <= 65535).
#[inline]
pub fn validate_fd(fd: u64) -> Result<u32, i64> {
    if fd < EXOFS_FD_MIN as u64 || fd > EXOFS_FD_MAX as u64 {
        return Err(EBADF);
    }
    Ok(fd as u32)
}

/// The open object that the number `fd` of the calling program leads to. The numbers of the table of objects mean
/// nothing to a program: another one may have opened them.
pub fn own_handle(fd: u64) -> Result<u32, i64> {
    let pid = crate::syscall::fast_path::syscall_current_pid();
    if pid == 0 {
        // The kernel, and the unit tests.
        return validate_fd(fd);
    }
    let fd = u32::try_from(fd).map_err(|_| EBADF)?;
    crate::syscall::fs_bridge::resolve_fd(pid, fd).map(|found| found.handle).map_err(|_| EBADF)
}

/// Gives an object that was just opened to the calling program, under a number of its own.
pub fn give_to_caller(handle: u32, flags: u32) -> Result<u32, i64> {
    use crate::syscall::fs_bridge::fd::{fd_table_flags, install_process_fd};
    let pid = crate::syscall::fast_path::syscall_current_pid();
    if pid == 0 {
        return Ok(handle);
    }
    match install_process_fd(pid, handle.into(), fd_table_flags(flags, flags)) {
        Some(fd) => Ok(fd as u32),
        None => {
            super::object_fd::OBJECT_TABLE.close(handle);
            Err(crate::syscall::errno::EMFILE)
        }
    }
}

/// Validates a transfer count (1 <= count <= EXOFS_BLOB_MAX).
#[inline]
pub fn validate_count(count: u64) -> Result<usize, i64> {
    if count == 0 {
        return Err(EINVAL);
    }
    if count > EXOFS_BLOB_MAX as u64 {
        return Err(ERANGE);
    }
    Ok(count as usize)
}

/// Validates a disk offset (<= 2^48 - 1).
#[inline]
pub fn validate_offset(offset: u64) -> Result<u64, i64> {
    const MAX_OFFSET: u64 = (1u64 << 48).wrapping_sub(1);
    if offset > MAX_OFFSET {
        return Err(EOVERFLOW);
    }
    Ok(offset)
}

/// Validates ExoFS open flags.
#[inline]
pub fn validate_open_flags(flags: u64) -> Result<u32, i64> {
    const VALID_FLAGS: u32 = 0x0000_07FF;
    let f = flags as u32;
    if f & !VALID_FLAGS != 0 {
        return Err(EINVAL);
    }
    Ok(f)
}

/// Validates a non-null userspace pointer aligned to `align`.
#[inline]
pub fn validate_user_ptr(ptr: u64, align: usize) -> Result<(), i64> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    if align > 1 && (ptr as usize) % align != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates that a 32-byte identifier is neither all-FF nor all-zero.
#[inline]
pub fn validate_id32(bytes: &[u8; 32]) -> Result<(), i64> {
    let mut all_ff = true;
    let mut all_zero = true;
    let mut i = 0usize;
    while i < 32 {
        if bytes[i] != 0xFF {
            all_ff = false;
        }
        if bytes[i] != 0x00 {
            all_zero = false;
        }
        i = i.wrapping_add(1);
    }
    if all_ff || all_zero {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates a metadata length (1 <= len <= EXOFS_META_MAX).
#[inline]
pub fn validate_meta_len(len: u64) -> Result<usize, i64> {
    if len == 0 {
        return Err(EINVAL);
    }
    if len > EXOFS_META_MAX as u64 {
        return Err(ERANGE);
    }
    Ok(len as usize)
}

// ─────────────────────────────────────────────────────────────────────────────
// UserPtr<T>
// ─────────────────────────────────────────────────────────────────────────────

/// Semantic wrapper for a typed userspace pointer.
#[derive(Copy, Clone, Debug)]
pub struct UserPtr<T> {
    addr: u64,
    _phantom: core::marker::PhantomData<*mut T>,
}

impl<T: Copy> UserPtr<T> {
    #[inline]
    pub fn new(addr: u64) -> Self {
        Self {
            addr,
            _phantom: core::marker::PhantomData,
        }
    }

    #[inline]
    pub fn addr(self) -> u64 {
        self.addr
    }

    #[inline]
    pub fn is_null(self) -> bool {
        self.addr == 0
    }

    /// # Safety — valid userspace address of size `size_of::<T>()`.
    pub unsafe fn read(self) -> ExofsResult<T> {
        copy_struct_from_user::<T>(self.addr)
    }

    /// # Safety — valid userspace address of size `size_of::<T>()`.
    pub unsafe fn write(self, val: &T) -> ExofsResult<()> {
        copy_struct_to_user::<T>(self.addr, val)
    }
}

unsafe impl<T> Send for UserPtr<T> {}
unsafe impl<T> Sync for UserPtr<T> {}

// ─────────────────────────────────────────────────────────────────────────────
// Syscall return helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the syscall value from a Result<i64, i64>.
#[inline]
pub fn syscall_ret(r: Result<i64, i64>) -> i64 {
    match r {
        Ok(v) => v,
        Err(e) => e,
    }
}

/// Converts an ExofsResult<i64> into a syscall return code.
#[inline]
pub fn exofs_ret(r: ExofsResult<i64>) -> i64 {
    match r {
        Ok(v) => v,
        Err(e) => exofs_err_to_errno(e),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_errno_nomem() {
        assert_eq!(exofs_err_to_errno(ExofsError::NoMemory), ENOMEM);
    }

    #[test]
    fn test_errno_nospace() {
        assert_eq!(exofs_err_to_errno(ExofsError::NoSpace), ENOSPC);
    }

    #[test]
    fn test_errno_notfound() {
        assert_eq!(exofs_err_to_errno(ExofsError::ObjectNotFound), ENOENT);
        assert_eq!(exofs_err_to_errno(ExofsError::BlobNotFound), ENOENT);
    }

    #[test]
    fn test_errno_perm() {
        assert_eq!(exofs_err_to_errno(ExofsError::PermissionDenied), EACCES);
    }

    #[test]
    fn test_errno_quota() {
        assert_eq!(exofs_err_to_errno(ExofsError::QuotaExceeded), EQUOTA);
    }

    #[test]
    fn test_errno_epoch() {
        assert_eq!(exofs_err_to_errno(ExofsError::NoValidEpoch), ENOEPOCH);
        assert_eq!(exofs_err_to_errno(ExofsError::EpochFull), EEPOCHFULL);
        assert_eq!(exofs_err_to_errno(ExofsError::CommitInProgress), ECOMMIT);
    }

    #[test]
    fn test_validate_fd_ok() {
        assert_eq!(validate_fd(4).test_unwrap(), 4u32);
        assert_eq!(validate_fd(65535).test_unwrap(), 65535u32);
    }

    #[test]
    fn test_validate_fd_low() {
        assert_eq!(validate_fd(0).unwrap_err(), EBADF);
        assert_eq!(validate_fd(3).unwrap_err(), EBADF);
    }

    #[test]
    fn test_validate_fd_high() {
        assert_eq!(validate_fd(65536).unwrap_err(), EBADF);
    }

    #[test]
    fn test_validate_count_ok() {
        assert_eq!(validate_count(1).test_unwrap(), 1);
        assert_eq!(validate_count(4096).test_unwrap(), 4096);
    }

    #[test]
    fn test_validate_count_zero() {
        assert_eq!(validate_count(0).unwrap_err(), EINVAL);
    }

    #[test]
    fn test_validate_count_overflow() {
        assert_eq!(
            validate_count(EXOFS_BLOB_MAX as u64 + 1).unwrap_err(),
            ERANGE
        );
    }

    #[test]
    fn test_validate_offset_ok() {
        assert!(validate_offset(0).is_ok());
        assert!(validate_offset(1u64 << 40).is_ok());
    }

    #[test]
    fn test_validate_offset_overflow() {
        assert_eq!(validate_offset(u64::MAX).unwrap_err(), EOVERFLOW);
    }

    #[test]
    fn test_validate_flags_ok() {
        assert!(validate_open_flags(0x0001).is_ok());
        assert!(validate_open_flags(0x0002).is_ok());
    }

    #[test]
    fn test_validate_flags_bad() {
        assert_eq!(validate_open_flags(0x8000_0000).unwrap_err(), EINVAL);
    }

    #[test]
    fn test_validate_id32_invalid() {
        let ff = [0xFFu8; 32];
        let zz = [0x00u8; 32];
        assert_eq!(validate_id32(&ff).unwrap_err(), EINVAL);
        assert_eq!(validate_id32(&zz).unwrap_err(), EINVAL);
    }

    #[test]
    fn test_validate_id32_valid() {
        let mut id = [0xFFu8; 32];
        id[0] = 0x01;
        assert!(validate_id32(&id).is_ok());
    }

    #[test]
    fn test_write_user_u64_opt_null() {
        assert!(write_user_u64_opt(0, 42).is_ok());
    }

    #[test]
    fn test_write_user_u32_opt_null() {
        assert!(write_user_u32_opt(0, 77).is_ok());
    }

    #[test]
    fn test_validate_user_ptr_null() {
        assert_eq!(validate_user_ptr(0, 1).unwrap_err(), EFAULT);
    }

    #[test]
    fn test_validate_user_ptr_misaligned() {
        assert_eq!(validate_user_ptr(3, 8).unwrap_err(), EINVAL);
    }

    #[test]
    fn test_validate_user_ptr_ok() {
        assert!(validate_user_ptr(0x1000, 8).is_ok());
    }

    #[test]
    fn test_syscall_ret() {
        assert_eq!(syscall_ret(Ok(42)), 42);
        assert_eq!(syscall_ret(Err(EINVAL)), EINVAL);
    }

    #[test]
    fn test_exofs_ret() {
        assert_eq!(exofs_ret(Ok(0)), 0);
        assert_eq!(exofs_ret(Err(ExofsError::NoMemory)), ENOMEM);
    }

    #[test]
    fn test_userptr_null() {
        let p: UserPtr<u64> = UserPtr::new(0);
        assert!(p.is_null());
    }

    #[test]
    fn test_userptr_not_null() {
        let p: UserPtr<u64> = UserPtr::new(0x8000);
        assert!(!p.is_null());
        assert_eq!(p.addr(), 0x8000);
    }

    #[test]
    fn test_validate_meta_len_ok() {
        assert_eq!(validate_meta_len(1).test_unwrap(), 1);
        assert_eq!(
            validate_meta_len(EXOFS_META_MAX as u64).test_unwrap(),
            EXOFS_META_MAX
        );
    }

    #[test]
    fn test_validate_meta_len_bad() {
        assert_eq!(validate_meta_len(0).unwrap_err(), EINVAL);
        assert_eq!(
            validate_meta_len(EXOFS_META_MAX as u64 + 1).unwrap_err(),
            ERANGE
        );
    }

    #[test]
    fn test_verify_cap_ok() {
        assert!(verify_cap(RIGHT_READ as u64, CapabilityType::ExoFsObjectRead).is_ok());
    }

    #[test]
    fn test_verify_cap_denied() {
        assert_eq!(
            verify_cap(0, CapabilityType::ExoFsObjectRead).unwrap_err(),
            EPERM
        );
    }

    #[test]
    fn test_copy_from_user_kernel_addr_rejected() {
        let mut dst = [0u8; 8];
        // SAFETY: copy_from_user rejects addresses >= USER_ADDR_MAX before dereferencing src.
        let res = unsafe {
            copy_from_user(
                dst.as_mut_ptr(),
                0xFFFF_8000_0000_1000usize as *const u8,
                dst.len(),
            )
        };
        assert_eq!(res.unwrap_err(), ExofsError::InvalidArgument);
    }

    #[test]
    fn test_copy_to_user_kernel_addr_rejected() {
        let src = [0xAAu8; 8];
        // SAFETY: copy_to_user rejects addresses >= USER_ADDR_MAX before dereferencing dst.
        let res = unsafe {
            copy_to_user(
                0xFFFF_8000_0000_1000usize as *mut u8,
                src.as_ptr(),
                src.len(),
            )
        };
        assert_eq!(res.unwrap_err(), ExofsError::InvalidArgument);
    }

    #[test]
    fn test_copy_from_user_boundary_overflow() {
        let mut dst = [0u8; 8];
        let boundary_src = (crate::syscall::validation::USER_ADDR_MAX - 4) as usize as *const u8;
        // SAFETY: copy_from_user rejects ranges crossing USER_ADDR_MAX before dereferencing src.
        let res = unsafe { copy_from_user(dst.as_mut_ptr(), boundary_src, dst.len()) };
        assert_eq!(res.unwrap_err(), ExofsError::InvalidArgument);
    }
}
