//! get_content_hash.rs — SYS_EXOFS_GET_CONTENT_HASH (508)
//!
//! Computes and verifies the Blake3 hash of an ExoFS object's content.
//! RULE 9/10/RECUR-01/OOM-02/ARITH-02.

use super::object_fd::OBJECT_TABLE;
use super::validation::{exofs_err_to_errno, write_user_struct, EFAULT, EINVAL};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Size of a Blake3 hash in bytes.
pub const HASH_SIZE: usize = 32;
/// Processing chunk size for incremental hashing (1 MiB).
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
pub fn hash_data(data: &[u8]) -> [u8; HASH_SIZE] {
    let bid = BlobId::from_bytes_blake3(data);
    *bid.as_bytes()
}

/// Computes the hash over a sub-range [offset, offset+count).
/// ARITH-02: saturating_add, min.
pub fn hash_range(data: &[u8], offset: usize, count: usize) -> ExofsResult<[u8; HASH_SIZE]> {
    let end = offset.saturating_add(count).min(data.len());
    if offset > data.len() {
        return Err(ExofsError::OffsetOverflow);
    }
    Ok(hash_data(&data[offset..end]))
}

/// Verifies that the content matches the expected hash.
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

fn hex_char(c: u8) -> ExofsResult<u8> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(ExofsError::InvalidArgument),
    }
}

/// Hash of a path (to compare against a BlobId).
pub fn path_hash(path: &[u8]) -> [u8; HASH_SIZE] {
    *BlobId::from_bytes_blake3(path).as_bytes()
}

/// Incremental hash computation for large contents (1 MiB chunks).
/// Returns the hash of the combined chunk hashes.
/// RECUR-01: while. OOM-02: try_reserve.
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

/// Combines two hashes by concatenating them and hashing the result.
/// Used to build a Merkle tree.
pub fn combine_hashes(left: &[u8; HASH_SIZE], right: &[u8; HASH_SIZE]) -> [u8; HASH_SIZE] {
    let mut combined = [0u8; HASH_SIZE * 2];
    let mut i = 0usize;
    while i < HASH_SIZE {
        combined[i] = left[i];
        i = i.wrapping_add(1);
    }
    let mut j = 0usize;
    while j < HASH_SIZE {
        combined[HASH_SIZE + j] = right[j];
        j = j.wrapping_add(1);
    }
    hash_data(&combined)
}

/// Computes the root of a Merkle tree over a list of leaf hashes.
/// RECUR-01: while. OOM-02: try_reserve.
pub fn merkle_root(leaves: &[[u8; HASH_SIZE]]) -> ExofsResult<[u8; HASH_SIZE]> {
    if leaves.is_empty() {
        return Ok([0u8; HASH_SIZE]);
    }
    if leaves.len() == 1 {
        return Ok(leaves[0]);
    }

    let mut current: Vec<[u8; HASH_SIZE]> = Vec::new();
    current
        .try_reserve(leaves.len())
        .map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < leaves.len() {
        current.push(leaves[i]);
        i = i.wrapping_add(1);
    }

    while current.len() > 1 {
        let mut next: Vec<[u8; HASH_SIZE]> = Vec::new();
        next.try_reserve(current.len().saturating_add(1) / 2)
            .map_err(|_| ExofsError::NoMemory)?;
        let mut j = 0usize;
        while j < current.len() {
            let left = current[j];
            let right = if j.saturating_add(1) < current.len() {
                current[j + 1]
            } else {
                left
            };
            next.push(combine_hashes(&left, &right));
            j = j.saturating_add(2);
        }
        current = next;
    }
    Ok(current[0])
}

/// Splits data into chunks and returns the hashes of each chunk.
/// OOM-02: try_reserve. RECUR-01: while.
pub fn chunk_hashes(data: &[u8], chunk_size: usize) -> ExofsResult<Vec<[u8; HASH_SIZE]>> {
    if chunk_size == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let count = data.len().saturating_add(chunk_size - 1) / chunk_size;
    let mut out: Vec<[u8; HASH_SIZE]> = Vec::new();
    out.try_reserve(count.max(1))
        .map_err(|_| ExofsError::NoMemory)?;
    if data.is_empty() {
        out.push([0u8; HASH_SIZE]);
        return Ok(out);
    }
    let mut off = 0usize;
    while off < data.len() {
        let end = off.saturating_add(chunk_size).min(data.len());
        out.push(hash_data(&data[off..end]));
        off = end;
    }
    Ok(out)
}

/// Returns the Merkle fingerprint of a blob's content.
pub fn blob_merkle_root(blob_id: BlobId) -> ExofsResult<[u8; HASH_SIZE]> {
    let data = BLOB_CACHE.get(&blob_id).ok_or(ExofsError::BlobNotFound)?;
    let chunks = chunk_hashes(&data, HASH_CHUNK)?;
    merkle_root(&chunks)
}

#[cfg(test)]
mod advanced_tests {
    use super::*;

    #[test]
    fn test_combine_hashes() {
        let a = hash_data(b"left");
        let b = hash_data(b"right");
        let c = combine_hashes(&a, &b);
        let d = combine_hashes(&a, &b);
        assert_eq!(c, d);
    }

    #[test]
    fn test_combine_hashes_not_commutative() {
        let a = hash_data(b"A");
        let b = hash_data(b"B");
        assert_ne!(combine_hashes(&a, &b), combine_hashes(&b, &a));
    }

    #[test]
    fn test_merkle_root_empty() {
        let r = merkle_root(&[]).test_unwrap();
        assert_eq!(r, [0u8; 32]);
    }

    #[test]
    fn test_merkle_root_single() {
        let h = hash_data(b"leaf");
        let r = merkle_root(&[h]).test_unwrap();
        assert_eq!(r, h);
    }

    #[test]
    fn test_merkle_root_two_leaves() {
        let h1 = hash_data(b"a");
        let h2 = hash_data(b"b");
        let r = merkle_root(&[h1, h2]).test_unwrap();
        assert_eq!(r, combine_hashes(&h1, &h2));
    }

    #[test]
    fn test_chunk_hashes_empty() {
        let c = chunk_hashes(b"", 1024).test_unwrap();
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn test_chunk_hashes_exact() {
        let data = [0u8; 4096];
        let c = chunk_hashes(&data, 4096).test_unwrap();
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn test_chunk_hashes_multiple() {
        let data = [0u8; 5000];
        let c = chunk_hashes(&data, 4096).test_unwrap();
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn test_chunk_hashes_zero_size_err() {
        assert!(chunk_hashes(b"data", 0).is_err());
    }

    #[test]
    fn test_blob_merkle_root_ok() {
        let id = BlobId::from_bytes_blake3(b"/merkle/test");
        BLOB_CACHE
            .insert(id, b"blob data here".to_vec())
            .test_unwrap();
        let r = blob_merkle_root(id).test_unwrap();
        assert_ne!(r, [0u8; 32]);
    }

    #[test]
    fn test_blob_merkle_root_missing() {
        let id = BlobId::from_bytes_blake3(b"/merkle/missing/xyz");
        assert!(blob_merkle_root(id).is_err());
    }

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
