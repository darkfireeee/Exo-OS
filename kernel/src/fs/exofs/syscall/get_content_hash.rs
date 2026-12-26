//! get_content_hash.rs — SYS_EXOFS_GET_CONTENT_HASH (508)
//!
//! Computes and verifies the Blake3 hash of an ExoFS object's content.
//! RULE 9/10/RECUR-01/OOM-02/ARITH-02.

use super::object_fd::OBJECT_TABLE;
use super::validation::{exofs_err_to_errno, write_user_struct, EFAULT, EINVAL};
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Size of a Blake3 hash in bytes.
pub const HASH_SIZE: usize = 32;
/// Processing chunk size for incremental hashing (1 MiB).
#[cfg(test)]
pub const HASH_CHUNK: usize = 1024 * 1024;

// ─────────────────────────────────────────────────────────────────────────────
// Flags
// ─────────────────────────────────────────────────────────────────────────────

pub mod hash_flags {
    pub const BY_FD: u32 = 0x0001;
    pub const VERIFY: u32 = 0x0002;
    pub const INCREMENTAL: u32 = 0x0004;
    pub const VALID_MASK: u32 = BY_FD | VERIFY | INCREMENTAL;
}

// ─────────────────────────────────────────────────────────────────────────────
// Result struct
// ─────────────────────────────────────────────────────────────────────────────

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ContentHashResult {
    /// Blake3 hash of the content (32 bytes).
    pub hash: [u8; 32],
    /// Total hashed size.
    pub bytes_hashed: u64,
    /// 1 if verification succeeded (VERIFY mode).
    pub verified: u32,
    pub _pad: u32,
}

const _: () = assert!(core::mem::size_of::<ContentHashResult>() == 48);

// ─────────────────────────────────────────────────────────────────────────────
// Minimal Blake3 — embedded implementation without external dependencies.
//
// ExoFS uses BlobId::from_bytes_blake3() which wraps the kernel hash.
// For content, the same primitive is reused on the raw content.
// ─────────────────────────────────────────────────────────────────────────────

/// Computes the Blake3 hash of a data slice in a single pass.
#[cfg(test)]
pub fn hash_data(data: &[u8]) -> [u8; HASH_SIZE] {
    let bid = BlobId::from_bytes_blake3(data);
    *bid.as_bytes()
}

/// Computes the hash over a sub-range [offset, offset+count).
/// ARITH-02: saturating_add, min.
#[cfg(test)]
pub fn hash_range(data: &[u8], offset: usize, count: usize) -> ExofsResult<[u8; HASH_SIZE]> {
    let end = offset.saturating_add(count).min(data.len());
    if offset > data.len() {
        return Err(ExofsError::OffsetOverflow);
    }
    Ok(hash_data(&data[offset..end]))
}

/// Verifies that the content matches the expected hash.
#[cfg(test)]
pub fn verify_hash(data: &[u8], expected: &[u8; HASH_SIZE]) -> bool {
    let got = hash_data(data);
    let mut eq = true;
    let mut i = 0usize;
    while i < HASH_SIZE {
        if got[i] != expected[i] {
            eq = false;
            break;
        }
        i = i.wrapping_add(1);
    }
    eq
}

// ─────────────────────────────────────────────────────────────────────────────
// Main operations
// ─────────────────────────────────────────────────────────────────────────────

fn hash_blob(blob_id: BlobId, _flags: u32) -> ExofsResult<ContentHashResult> {
    let data = super::blob_load::freeze(&blob_id)?.ok_or(ExofsError::BlobNotFound)?;
    Ok(ContentHashResult {
        hash: data.content_hash().0,
        bytes_hashed: data.len() as u64,
        verified: 0,
        _pad: 0,
    })
}

fn hash_by_fd(fd: u32, flags: u32) -> ExofsResult<ContentHashResult> {
    let entry = OBJECT_TABLE.get(fd)?;
    hash_blob(entry.blob_id, flags)
}

// ─────────────────────────────────────────────────────────────────────────────
// Hash verification
// ─────────────────────────────────────────────────────────────────────────────

/// Verifies the fd's content against an expected hash provided from userspace.
fn verify_fd_hash(fd: u32, expected_ptr: u64) -> ExofsResult<ContentHashResult> {
    let entry = OBJECT_TABLE.get(fd)?;
    let data = super::blob_load::freeze(&entry.blob_id)?.ok_or(ExofsError::BlobNotFound)?;
    let mut expected = [0u8; HASH_SIZE];
    // SAFETY: copy_from_user validates USER_ADDR_MAX, null pointer, and overflow.
    unsafe {
        super::validation::copy_from_user(
            expected.as_mut_ptr(),
            expected_ptr as *const u8,
            HASH_SIZE,
        )
    }?;
    let h = data.content_hash().0;
    let ok = h == expected;
    Ok(ContentHashResult {
        hash: h,
        bytes_hashed: data.len() as u64,
        verified: ok as u32,
        _pad: 0,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler SYS_EXOFS_GET_CONTENT_HASH (508)
// ─────────────────────────────────────────────────────────────────────────────

/// `exofs_get_content_hash(fd, out_hash_ptr, expected_ptr, flags, _, _) -> 0 or errno`
pub fn sys_exofs_get_content_hash(
    fd: u64,
    out_hash_ptr: u64,
    expected_ptr: u64,
    flags: u64,
    _a5: u64,
    cap_rights: u64,
) -> i64 {
    if out_hash_ptr == 0 {
        return EFAULT;
    }
    let f = flags as u32;
    if f & !hash_flags::VALID_MASK != 0 {
        return EINVAL;
    }

    let _ = cap_rights;
    let fd = match super::validation::own_handle(fd) {
        Ok(fd) => fd,
        Err(e) => return e,
    };
    // The hash says whether a file holds what one thinks.
    if let Err(e) = OBJECT_TABLE.check_readable(fd) {
        return exofs_err_to_errno(e);
    }

    let result = if f & hash_flags::VERIFY != 0 && expected_ptr != 0 {
        match verify_fd_hash(fd, expected_ptr) {
            Ok(r) => r,
            Err(e) => return exofs_err_to_errno(e),
        }
    } else {
        match hash_by_fd(fd, f) {
            Ok(r) => r,
            Err(e) => return exofs_err_to_errno(e),
        }
    };

    match write_user_struct(out_hash_ptr, &result) {
        Ok(_) => 0i64,
        Err(e) => e,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Public helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Compares two hashes (constant-time-like, while loop).
#[cfg(test)]
pub fn hashes_equal(a: &[u8; HASH_SIZE], b: &[u8; HASH_SIZE]) -> bool {
    let mut i = 0usize;
    let mut eq = true;
    while i < HASH_SIZE {
        if a[i] != b[i] {
            eq = false;
        }
        i = i.wrapping_add(1);
    }
    eq
}

/// Encodes a hash into hexadecimal (for debug/log).
/// OOM-02: try_reserve. RECUR-01: while.
#[cfg(test)]
pub fn hash_to_hex(hash: &[u8; HASH_SIZE]) -> ExofsResult<Vec<u8>> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve(HASH_SIZE * 2)
        .map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < HASH_SIZE {
        let byte = hash[i];
        buf.push(HEX[(byte >> 4) as usize]);
        buf.push(HEX[(byte & 0x0F) as usize]);
        i = i.wrapping_add(1);
    }
    Ok(buf)
}

/// Decodes a hash from its hexadecimal representation (64 characters).
#[cfg(test)]
pub fn hash_from_hex(hex: &[u8]) -> ExofsResult<[u8; HASH_SIZE]> {
    if hex.len() != HASH_SIZE * 2 {
        return Err(ExofsError::InvalidArgument);
    }
    let mut out = [0u8; HASH_SIZE];
    let mut i = 0usize;
    while i < HASH_SIZE {
        let hi = hex_char(hex[i * 2])?;
        let lo = hex_char(hex[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
        i = i.wrapping_add(1);
    }
    Ok(out)
}

#[cfg(test)]
fn hex_char(c: u8) -> ExofsResult<u8> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(ExofsError::InvalidArgument),
    }
}

/// Incremental hash computation for large contents (1 MiB chunks).
/// Returns the hash of the combined chunk hashes.
/// RECUR-01: while. OOM-02: try_reserve.
#[cfg(test)]
pub fn hash_incremental(data: &[u8]) -> ExofsResult<[u8; HASH_SIZE]> {
    if data.len() <= HASH_CHUNK {
        return Ok(hash_data(data));
    }
    let chunk_count = data.len().saturating_add(HASH_CHUNK - 1) / HASH_CHUNK;
    let mut combined: Vec<u8> = Vec::new();
    combined
        .try_reserve(chunk_count.saturating_mul(HASH_SIZE))
        .map_err(|_| ExofsError::NoMemory)?;
    let mut off = 0usize;
    while off < data.len() {
        let end = off.saturating_add(HASH_CHUNK).min(data.len());
        let chunk_hash = hash_data(&data[off..end]);
        let mut i = 0usize;
        while i < HASH_SIZE {
            combined.push(chunk_hash[i]);
            i = i.wrapping_add(1);
        }
        off = end;
    }
    Ok(hash_data(&combined))
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use crate::fs::exofs::cache::BLOB_CACHE;
    use super::*;

    fn insert(path: &[u8], data: &[u8]) -> BlobId {
        let id = BlobId::from_bytes_blake3(path);
        BLOB_CACHE.insert(id, data.to_vec()).test_unwrap();
        id
    }

    #[test]
    fn test_hash_data_deterministic() {
        let h1 = hash_data(b"hello world");
        let h2 = hash_data(b"hello world");
        assert_eq!(h1, h2);
    }

    #[test]
    fn test_hash_data_different() {
        let h1 = hash_data(b"abc");
        let h2 = hash_data(b"def");
        assert_ne!(h1, h2);
    }

    #[test]
    fn test_verify_hash_ok() {
        let data = b"verify me";
        let h = hash_data(data);
        assert!(verify_hash(data, &h));
    }

    #[test]
    fn test_verify_hash_fail() {
        let data = b"content";
        let wrong = [0u8; 32];
        assert!(!verify_hash(data, &wrong));
    }

    #[test]
    fn test_hash_range() {
        let data = b"hello world";
        let h = hash_range(data, 0, 5).test_unwrap();
        assert_eq!(h, hash_data(b"hello"));
    }

    #[test]
    fn test_hash_range_overflow() {
        let data = b"data";
        assert!(hash_range(data, 100, 10).is_err());
    }

    #[test]
    fn test_hash_blob_ok() {
        let id = insert(b"/hash/blob", b"content");
        let r = hash_blob(id, 0).test_unwrap();
        assert_eq!(r.bytes_hashed, 7);
        assert_ne!(r.hash, [0u8; 32]);
    }

    #[test]
    fn test_hash_blob_not_found() {
        let id = BlobId::from_bytes_blake3(b"/hash/no");
        assert!(hash_blob(id, 0).is_err());
    }

    #[test]
    fn test_hashes_equal() {
        let h = hash_data(b"test");
        assert!(hashes_equal(&h, &h));
    }

    #[test]
    fn test_hash_to_hex() {
        let h = [
            0xABu8, 0xCD, 0xEF, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let hex = hash_to_hex(&h).test_unwrap();
        assert_eq!(&hex[..8], b"abcdef01");
    }

    #[test]
    fn test_hash_from_hex_roundtrip() {
        let h = hash_data(b"roundtrip");
        let hex = hash_to_hex(&h).test_unwrap();
        let back = hash_from_hex(&hex).test_unwrap();
        assert_eq!(back, h);
    }

    #[test]
    fn test_hash_from_hex_invalid() {
        assert!(hash_from_hex(b"ZZZZ").is_err());
    }

    #[test]
    fn test_content_hash_result_size() {
        assert_eq!(core::mem::size_of::<ContentHashResult>(), 48);
    }

    #[test]
    fn test_hash_incremental_small() {
        let data = b"small";
        let h1 = hash_incremental(data).test_unwrap();
        let h2 = hash_data(data);
        assert_eq!(h1, h2);
    }

    #[test]
    fn test_sys_null_out() {
        assert_eq!(sys_exofs_get_content_hash(0, 0, 0, 0, 0, 0), EFAULT);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Advanced utilities: hash chain, minimalist Merkle tree
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod advanced_tests {
    #[cfg(test)]
    use crate::fs::exofs::cache::BLOB_CACHE;
    #[cfg(test)]
    use crate::fs::exofs::core::blob_id::merkle_root;
    use super::*;

    #[test]
    fn test_verify_hash_kernel_addr_rejected() {
        let id = BlobId::from_bytes_blake3(b"/hash/kernel_addr_test");
        BLOB_CACHE
            .insert(id, b"content for hash verify".to_vec())
            .test_unwrap();
        let fd = OBJECT_TABLE
            .open(
                id,
                crate::fs::exofs::syscall::object_fd::open_flags::O_RDONLY,
                23,
                0,
                0,
            )
            .test_unwrap();
        let mut out = ContentHashResult::default();
        let ret = sys_exofs_get_content_hash(
            fd as u64,
            &mut out as *mut ContentHashResult as u64,
            0xFFFF_8000_0000_1000,
            hash_flags::VERIFY as u64,
            0,
            0,
        );
        OBJECT_TABLE.close(fd);
        assert_eq!(ret, EINVAL);
    }
}
