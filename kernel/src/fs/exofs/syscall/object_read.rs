//! object_read.rs — SYS_EXOFS_OBJECT_READ (502) — ExoFS object read.
//!
//! RULE 9  : copy_to_user() for writing to userspace.
//! RULE 10 : read buffer on the heap.
//! RECUR-01: while, no for.
//! OOM-02  : try_reserve before any allocation.
//! ARITH-02: saturating_*/checked_div for offset calculations.

use super::object_fd::OBJECT_TABLE;
use super::validation::{
    exofs_err_to_errno, validate_count, validate_offset, write_user_buf,
    CapabilityType, EFAULT, ENOMEM,
};
use crate::fs::exofs::cache::blob_cache::BlobSnapshot;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum size of a single exofs_object_read() call.
pub const READ_MAX_BYTES: usize = 8 * 1_024 * 1_024; // 8 MiB.

// ─────────────────────────────────────────────────────────────────────────────
// Optional extended arguments
// ─────────────────────────────────────────────────────────────────────────────

/// Extended read arguments optionally passed via `args_ptr`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ReadArgs {
    /// Read offset in the blob. Ignored if `use_cursor != 0`.
    pub offset: u64,
    /// Maximum number of bytes to read.
    pub count: u64,
    /// If non-zero, uses and advances the fd cursor.
    pub use_cursor: u32,
    /// Optional flags (0 = default).
    pub flags: u32,
}

const _: () = assert!(core::mem::size_of::<ReadArgs>() == 24);

impl ReadArgs {
    #[cfg(test)]
    fn defaults(offset: u64, count: u64) -> Self {
        Self {
            offset,
            count,
            use_cursor: 0,
            flags: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Read result
// ─────────────────────────────────────────────────────────────────────────────

/// Result of a read operation.
pub struct ReadResult {
    /// Number of bytes actually read.
    pub bytes_read: usize,
    /// New offset after the read.
    pub new_offset: u64,
    /// True if EOF was reached.
    pub eof: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// Read logic
// ─────────────────────────────────────────────────────────────────────────────

fn resolve_blob_data(blob_id: BlobId) -> ExofsResult<BlobSnapshot> {
    super::blob_load::freeze(&blob_id)?.ok_or(ExofsError::BlobNotFound)
}

/// Reads `count` bytes from blob `blob_id` starting at `offset`.
///
/// Fills `buf` and returns the number of bytes read.
/// If `offset >= blob_size`, returns Ok(0) (EOF).
///
/// OOM-02: the buffer is provided by the caller (allocated via try_reserve).
fn read_blob(
    blob_id: BlobId,
    offset: u64,
    count: usize,
    buf: &mut [u8],
) -> ExofsResult<ReadResult> {
    // Fetch the blob from the cache.
    let data = resolve_blob_data(blob_id)?;
    let blob_size = data.len();

    if offset >= blob_size as u64 {
        return Ok(ReadResult {
            bytes_read: 0,
            new_offset: offset,
            eof: true,
        });
    }

    let start = offset as usize;
    // ARITH-02: checked_add to avoid overflow.
    let end = start
        .checked_add(count)
        .map(|e| e.min(blob_size))
        .unwrap_or(blob_size);
    let n = end.saturating_sub(start);

    data.read_into(start, &mut buf[..n]);

    let new_offset = start.wrapping_add(n) as u64;
    Ok(ReadResult {
        bytes_read: n,
        new_offset,
        eof: new_offset >= blob_size as u64,
    })
}

/// Performs a full read from an fd.
///
/// If `use_cursor`, the current fd offset is used and the cursor is advanced.
fn read_fd(
    fd: u32,
    offset: u64,
    count: usize,
    use_cursor: bool,
    buf: &mut Vec<u8>,
) -> ExofsResult<ReadResult> {
    // Check rights.
    OBJECT_TABLE.check_readable(fd)?;

    // Fetch the blob_id.
    let entry = OBJECT_TABLE.get(fd)?;
    let blob_id = entry.blob_id;

    // Determine the effective offset.
    let effective_offset = if use_cursor { entry.cursor } else { offset };

    // Ensure the buffer is large enough (OOM-02).
    if buf.len() < count {
        buf.try_reserve(count.saturating_sub(buf.len()))
            .map_err(|_| ExofsError::NoMemory)?;
        buf.resize(count, 0u8);
    }

    // Read the blob.
    let result = read_blob(blob_id, effective_offset, count, &mut buf[..count])?;

    // Advance the cursor if requested.
    if use_cursor && result.bytes_read > 0 {
        OBJECT_TABLE.set_cursor(fd, result.new_offset)?;
    }

    Ok(result)
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler syscall SYS_EXOFS_OBJECT_READ (502)
// ─────────────────────────────────────────────────────────────────────────────

/// `exofs_object_read(fd, buf_ptr, count, offset, args_ptr, _) -> bytes_read or errno`
///
/// - `fd`       : ExoFS file descriptor (>= 4).
/// - `buf_ptr`  : userspace pointer to destination buffer.
/// - `count`    : number of bytes to read.
/// - `offset`   : offset in the blob (ignored if ReadArgs.use_cursor != 0).
/// - `args_ptr` : optional pointer to `ReadArgs`.
pub fn sys_exofs_object_read(
    fd: u64,
    buf_ptr: u64,
    count: u64,
    offset: u64,
    args_ptr: u64,
    cap_rights: u64,
) -> i64 {
    // 1. Validate basic arguments.
    let fd_u32 = match super::validation::own_handle(fd) {
        Ok(f) => f,
        Err(e) => return e,
    };
    if buf_ptr == 0 {
        return EFAULT;
    }
    let count_usize = match validate_count(count) {
        Ok(c) => c.min(READ_MAX_BYTES),
        Err(e) => return e,
    };
    let offset_val = match validate_offset(offset) {
        Ok(o) => o,
        Err(e) => return e,
    };

    // 2. Read optional ReadArgs.
    let (effective_offset, effective_count, use_cursor) = if args_ptr != 0 {
        // SAFETY: security invariant verified by the calling function's preconditions.
        match unsafe { super::validation::copy_struct_from_user::<ReadArgs>(args_ptr) } {
            Ok(a) => {
                let off = if a.use_cursor != 0 {
                    offset_val
                } else {
                    a.offset
                };
                let cnt = (a.count as usize).min(READ_MAX_BYTES);
                (off, cnt, a.use_cursor != 0)
            }
            Err(_) => return EFAULT,
        }
    } else {
        (offset_val, count_usize, false)
    };

    if effective_count == 0 {
        return 0;
    }

    // FIX-SEC-T0.4: REAL capability check (the process must hold a READ cap on
    // the fd's object — obtained on open). Replaces the fake verify_cap (bitmask).
    let _ = cap_rights;
    if let Err(e) = super::captable::check_fd(fd_u32, CapabilityType::ExoFsObjectRead) {
        return e;
    }

    // 3. Allocate the read buffer on the heap (RULE 10, OOM-02).
    let mut read_buf: Vec<u8> = Vec::new();
    read_buf
        .try_reserve(effective_count)
        .map_err(|_| ENOMEM as i64)
        .and_then(|_| {
            read_buf.resize(effective_count, 0u8);
            // 4. Read from the fd.
            read_fd(
                fd_u32,
                effective_offset,
                effective_count,
                use_cursor,
                &mut read_buf,
            )
            .map_err(|e| exofs_err_to_errno(e))
            .and_then(|result| {
                if result.bytes_read == 0 {
                    return Ok(0i64); // EOF
                }
                // 5. Copy to userspace (RULE 9: copy_to_user).
                write_user_buf(buf_ptr, &read_buf[..result.bytes_read])?;
                Ok(result.bytes_read as i64)
            })
        })
        .unwrap_or_else(|e| e)
}

// ─────────────────────────────────────────────────────────────────────────────
// Utility helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Computes the number of bytes remaining in a blob from an offset.
/// ARITH-02: saturating_sub.
#[cfg(test)]
#[inline]
pub fn bytes_remaining(blob_size: u64, offset: u64) -> u64 {
    blob_size.saturating_sub(offset)
}

/// Computes the number of full pages contained in `bytes`.
/// ARITH-02: checked_div.
#[cfg(test)]
#[inline]
pub fn pages_in(bytes: u64, page_size: u64) -> u64 {
    if page_size == 0 {
        return 0;
    }
    bytes.checked_div(page_size).unwrap_or(0)
}

/// Aligns an offset up to `align` (power of 2).
/// ARITH-02: checked_add + wrapping_sub + mask.
#[cfg(test)]
#[inline]
pub fn align_up(offset: u64, align: u64) -> Option<u64> {
    if align == 0 {
        return None;
    }
    let mask = align.wrapping_sub(1);
    offset.checked_add(mask).map(|v| v & !mask)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::super::validation::{EBADF, EINVAL, ERANGE};
    use super::*;

    #[test]
    fn test_bytes_remaining_normal() {
        assert_eq!(bytes_remaining(1024, 100), 924);
    }

    #[test]
    fn test_bytes_remaining_past_end() {
        assert_eq!(bytes_remaining(100, 200), 0);
    }

    #[test]
    fn test_bytes_remaining_zero_offset() {
        assert_eq!(bytes_remaining(4096, 0), 4096);
    }

    #[test]
    fn test_pages_in() {
        assert_eq!(pages_in(4096, 4096), 1);
        assert_eq!(pages_in(8192, 4096), 2);
        assert_eq!(pages_in(100, 4096), 0);
    }

    #[test]
    fn test_pages_in_zero_page_size() {
        assert_eq!(pages_in(4096, 0), 0); // checked_div avoids division by zero.
    }

    #[test]
    fn test_align_up_4k() {
        assert_eq!(align_up(0, 4096), Some(0));
        assert_eq!(align_up(1, 4096), Some(4096));
        assert_eq!(align_up(4096, 4096), Some(4096));
        assert_eq!(align_up(4097, 4096), Some(8192));
    }

    #[test]
    fn test_align_up_zero_align() {
        assert_eq!(align_up(100, 0), None);
    }

    #[test]
    fn test_read_args_size() {
        assert_eq!(core::mem::size_of::<ReadArgs>(), 24);
    }

    #[test]
    fn test_read_args_defaults() {
        let a = ReadArgs::defaults(512, 1024);
        assert_eq!(a.offset, 512);
        assert_eq!(a.count, 1024);
        assert_eq!(a.use_cursor, 0);
    }

    #[test]
    fn test_sys_read_null_buf() {
        // buf_ptr == 0 -> EFAULT
        assert_eq!(sys_exofs_object_read(4, 0, 100, 0, 0, 0), EFAULT);
    }

    #[test]
    fn test_sys_read_bad_fd() {
        assert_eq!(sys_exofs_object_read(0, 0x1000, 100, 0, 0, 0), EBADF);
    }

    #[test]
    fn test_sys_read_zero_count() {
        assert_eq!(sys_exofs_object_read(4, 0x1000, 0, 0, 0, 0), EINVAL);
    }

    #[test]
    fn test_sys_read_count_too_large() {
        let big: u64 = (super::super::validation::EXOFS_BLOB_MAX as u64) + 1;
        assert_eq!(sys_exofs_object_read(4, 0x1000, big, 0, 0, 0), ERANGE);
    }

    #[test]
    fn test_read_blob_eof() {
        // Create a BlobId not present in the cache -> BlobNotFound.
        let blob = BlobId([0xABu8; 32]);
        let mut buf = [0u8; 64];
        let r = read_blob(blob, 0, 64, &mut buf);
        // BlobNotFound because not in cache (non-fatal, expected behavior).
        assert!(r.is_err());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Scatter-read: multi-segment read
// ─────────────────────────────────────────────────────────────────────────────

/// A scatter-read segment: offset + length in the blob.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadSegment {
    /// Offset in the blob.
    pub offset: u64,
    /// Number of bytes to read.
    pub count: u64,
    /// Userspace pointer to destination buffer.
    pub buf_ptr: u64,
}

const _: () = assert!(core::mem::size_of::<ReadSegment>() == 24);

#[cfg(test)]
mod tests_extended {
    use super::*;

    #[test]
    fn test_read_segment_size() {
        assert_eq!(core::mem::size_of::<ReadSegment>(), 24);
    }
}
