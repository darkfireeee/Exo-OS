//! object_delete.rs — SYS_EXOFS_OBJECT_DELETE (505) — ExoFS object deletion.
//!
//! RULE 9/10/RECUR-01/OOM-02/ARITH-02.

use super::named_path;
use super::object_fd::{OBJECT_LIFECYCLE_LOCK, OBJECT_TABLE};
use super::object_store;
use super::validation::{
    exofs_err_to_errno, kernel_struct_to_bytes, read_user_path_heap, write_user_struct, EFAULT,
};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Deletion flags.
pub mod delete_flags {
    /// Force deletion even if fds are open (dangerous).
    pub const FORCE: u32 = 0x0001;
    /// Delete symbolic links without following their target.
    pub const NO_FOLLOW: u32 = 0x0002;
    /// Return OK if the object no longer exists (idempotent).
    pub const IDEMPOTENT: u32 = 0x0004;
    /// Delete recursively (directories).
    pub const RECURSIVE: u32 = 0x0008;
    /// Valid flags mask.
    pub const VALID_MASK: u32 = FORCE | NO_FOLLOW | IDEMPOTENT | RECURSIVE;
}

// ─────────────────────────────────────────────────────────────────────────────
// Result
// ─────────────────────────────────────────────────────────────────────────────

/// Result of a deletion.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DeleteResult {
    pub blob_id: [u8; 32],
    pub bytes_freed: u64,
    pub tombstoned: u32,
    pub _pad: u32,
}

const _: () = assert!(core::mem::size_of::<DeleteResult>() == 48);

// ─────────────────────────────────────────────────────────────────────────────
// Internal logic
// ─────────────────────────────────────────────────────────────────────────────

/// Validates deletion flags.
fn validate_delete_flags(flags: u32) -> ExofsResult<()> {
    if flags & !delete_flags::VALID_MASK != 0 {
        return Err(ExofsError::InvalidArgument);
    }
    Ok(())
}

/// Deletes an object identified by its BlobId.
///
/// - Checks existence first.
/// - Refuses deletion if fds are open (unless FORCE).
/// - Invalidates the cache.
fn delete_blob(blob_id: BlobId, flags: u32) -> ExofsResult<DeleteResult> {
    validate_delete_flags(flags)?;
    super::object_write::reject_if_immutable(blob_id)?;
    let _lifecycle = OBJECT_LIFECYCLE_LOCK.lock();

    // Check existence.
    let cached_size = BLOB_CACHE.len(&blob_id).map(|len| len as u64);
    let persisted = object_store::lookup_mapping(&blob_id)?;
    let bytes_freed = match cached_size.or_else(|| persisted.map(|mapping| mapping.size_bytes)) {
        Some(size) => size,
        None => {
            if flags & delete_flags::IDEMPOTENT != 0 {
                return Ok(DeleteResult {
                    blob_id: *blob_id.as_bytes(),
                    bytes_freed: 0,
                    tombstoned: 0,
                    _pad: 0,
                });
            }
            return Err(ExofsError::BlobNotFound);
        }
    };

    // Refuse if fds are open and FORCE is not set.
    let open = OBJECT_TABLE.open_count();
    if open > 0 && flags & delete_flags::FORCE == 0 {
        // Dedicated check via FD table (avoids a costly manual external scan).
        if OBJECT_TABLE.open_count_for(&blob_id) > 0 {
            return Err(ExofsError::PermissionDenied);
        }
    }

    BLOB_CACHE.invalidate(&blob_id);
    let _ = object_store::free_blob_mapping(&blob_id)?;

    Ok(DeleteResult {
        blob_id: *blob_id.as_bytes(),
        bytes_freed,
        tombstoned: 1,
        _pad: 0,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Deletion by path
// ─────────────────────────────────────────────────────────────────────────────

/// Deletes an object from a path.
fn delete_object_by_path(
    path_bytes: &[u8],
    path_len: usize,
    flags: u32,
) -> ExofsResult<DeleteResult> {
    super::object_create::validate_create_path(path_bytes, path_len)?;
    if named_path::tree_available() {
        return delete_name(&path_bytes[..path_len], flags);
    }
    let blob_id = BlobId::from_bytes_blake3(&path_bytes[..path_len]);
    delete_blob(blob_id, flags)
}

/// Removes a name from the tree. The content is freed with the last name, by the next
/// save.
fn delete_name(path: &[u8], flags: u32) -> ExofsResult<DeleteResult> {
    validate_delete_flags(flags)?;
    let Some(blob_id) = named_path::find_itself(path)? else {
        if flags & delete_flags::IDEMPOTENT != 0 {
            return Ok(DeleteResult {
                blob_id: [0; 32],
                bytes_freed: 0,
                tombstoned: 0,
                _pad: 0,
            });
        }
        return Err(ExofsError::BlobNotFound);
    };
    super::object_write::reject_if_immutable(blob_id)?;
    if flags & delete_flags::FORCE == 0 && OBJECT_TABLE.open_count_for(&blob_id) > 0 {
        return Err(ExofsError::PermissionDenied);
    }
    let bytes_freed = blob_size(&blob_id)?;
    named_path::remove(path, named_path::is_directory(&blob_id))?;
    Ok(DeleteResult {
        blob_id: blob_id.0,
        bytes_freed,
        tombstoned: 1,
        _pad: 0,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Deletion by fd
// ─────────────────────────────────────────────────────────────────────────────

/// Deletes the object associated with the fd, then closes the fd.
pub fn delete_by_fd(fd: u32, flags: u32) -> ExofsResult<DeleteResult> {
    let entry = OBJECT_TABLE.get(fd)?;
    let blob_id = entry.blob_id;
    // Close the fd first to avoid conflict.
    OBJECT_TABLE.close(fd);
    let force_flags = flags | delete_flags::FORCE;
    delete_blob(blob_id, force_flags)
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler SYS_EXOFS_OBJECT_DELETE (505)
// ─────────────────────────────────────────────────────────────────────────────

/// `exofs_object_delete(path_ptr, path_len, flags, out_ptr, _, _) -> 0 or errno`
pub fn sys_exofs_object_delete(
    path_ptr: u64,
    _path_len: u64,
    flags: u64,
    out_ptr: u64,
    _a5: u64,
    cap_rights: u64,
) -> i64 {
    if path_ptr == 0 {
        return EFAULT;
    }

    let mut path_buf: Vec<u8> = Vec::new();
    let actual_len = match read_user_path_heap(path_ptr, &mut path_buf) {
        Ok(l) => l,
        Err(e) => return e,
    };

    // Zero-Trust MLS: write check before deletion.
    if let Err(errno) = super::validation::check_exofs_zt_access(false, true) {
        return errno;
    }

    // FIX-SEC-T0.4: the fake `verify_cap` (self-declared bitmask = theater) is removed.
    // delete-by-path will be gated by the **TIER 1 default-deny policy** (gating
    // here without the policy would break POSIX `rm`, which does not open before unlink).
    let _ = cap_rights;

    let result = match delete_object_by_path(&path_buf, actual_len, flags as u32) {
        Ok(r) => r,
        Err(e) => return exofs_err_to_errno(e),
    };

    if out_ptr != 0 {
        if let Err(e) = write_user_struct(out_ptr, &result) {
            return e;
        }
    }

    0i64
}

// ─────────────────────────────────────────────────────────────────────────────
// Public helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the number of bytes freed when deleting a blob.
/// Returns 0 if the blob does not exist.
pub fn blob_size(blob_id: &BlobId) -> ExofsResult<u64> {
    if let Some(len) = BLOB_CACHE.len(blob_id) {
        return Ok(len as u64);
    }
    Ok(object_store::persisted_size(blob_id)?.unwrap_or(0))
}

/// Silent deletion (idempotent): never returns an error.
pub fn silent_delete(blob_id: BlobId) {
    if super::object_write::reject_if_immutable(blob_id).is_err() {
        return;
    }
    BLOB_CACHE.invalidate(&blob_id);
    let _ = object_store::free_blob_mapping(&blob_id);
}

/// Returns `true` if the object exists in the cache or on disk.
pub fn object_exists(blob_id: &BlobId) -> ExofsResult<bool> {
    if BLOB_CACHE.contains(blob_id) {
        return Ok(true);
    }
    Ok(object_store::lookup_mapping(blob_id)?.is_some())
}

/// Deletes a batch of BlobIds.
/// OOM-02: the results vec is pre-reserved.
/// RECUR-01: while.
pub fn batch_delete(ids: &[BlobId], flags: u32) -> ExofsResult<Vec<DeleteResult>> {
    let mut results: Vec<DeleteResult> = Vec::new();
    results
        .try_reserve(ids.len())
        .map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < ids.len() {
        let r = delete_blob(ids[i], flags).unwrap_or_default();
        results.push(r);
        i = i.wrapping_add(1);
    }
    Ok(results)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn make_blob(path: &[u8], data: &[u8]) -> BlobId {
        let id = BlobId::from_bytes_blake3(path);
        BLOB_CACHE.insert(id, data.to_vec()).test_unwrap();
        id
    }

    #[test]
    fn test_delete_existing() {
        let id = make_blob(b"/delete/existing", b"data");
        let r = delete_blob(id, 0).test_unwrap();
        assert_eq!(r.bytes_freed, 4);
        assert_eq!(r.tombstoned, 1);
    }

    #[test]
    fn test_delete_rejects_immutable_meta() {
        let id = make_blob(b"/delete/immutable", b"sealed");
        super::super::object_set_meta::meta_set(id, b"immutable", b"1").test_unwrap();

        match delete_blob(id, delete_flags::FORCE) {
            Ok(_) => panic!("immutable delete unexpectedly succeeded"),
            Err(err) => assert_eq!(err, ExofsError::PermissionDenied),
        }
        assert!(object_exists(&id).test_unwrap());
    }

    #[test]
    fn test_delete_nonexistent_error() {
        let id = BlobId::from_bytes_blake3(b"/does/not/exist/xyz");
        assert!(delete_blob(id, 0).is_err());
    }

    #[test]
    fn test_delete_idempotent() {
        let id = BlobId::from_bytes_blake3(b"/idempotent/del");
        let r = delete_blob(id, delete_flags::IDEMPOTENT).test_unwrap();
        assert_eq!(r.bytes_freed, 0);
    }

    #[test]
    fn test_delete_by_path() {
        let path = b"/path/delete/obj";
        BLOB_CACHE
            .insert(BlobId::from_bytes_blake3(path), b"x".to_vec())
            .test_unwrap();
        let r = delete_object_by_path(path, path.len(), 0).test_unwrap();
        assert_eq!(r.tombstoned, 1);
    }

    #[test]
    fn test_object_exists_true() {
        let id = make_blob(b"/exists/check", b"y");
        assert!(object_exists(&id).test_unwrap());
        silent_delete(id);
        assert!(!object_exists(&id).test_unwrap());
    }

    #[test]
    fn test_blob_size() {
        let id = make_blob(b"/size/check", b"hello world");
        assert_eq!(blob_size(&id).test_unwrap(), 11);
        silent_delete(id);
        assert_eq!(blob_size(&id).test_unwrap(), 0);
    }

    #[test]
    fn test_validate_delete_flags_valid() {
        assert!(validate_delete_flags(delete_flags::FORCE | delete_flags::IDEMPOTENT).is_ok());
    }

    #[test]
    fn test_validate_delete_flags_invalid() {
        assert!(validate_delete_flags(0xDEAD).is_err());
    }

    #[test]
    fn test_batch_delete() {
        let ids = [
            make_blob(b"/batch/del/1", b"a"),
            make_blob(b"/batch/del/2", b"bb"),
            make_blob(b"/batch/del/3", b"ccc"),
        ];
        let results = batch_delete(&ids, delete_flags::FORCE).test_unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].bytes_freed, 1);
        assert_eq!(results[1].bytes_freed, 2);
        assert_eq!(results[2].bytes_freed, 3);
    }

    #[test]
    fn test_delete_result_size() {
        assert_eq!(core::mem::size_of::<DeleteResult>(), 48);
    }

    #[test]
    fn test_sys_delete_null_path() {
        let r = sys_exofs_object_delete(0, 0, 0, 0, 0, 0);
        assert_eq!(r, EFAULT);
    }

    #[test]
    fn test_silent_delete_no_panic() {
        let id = BlobId::from_bytes_blake3(b"/silent/nonexistent");
        silent_delete(id); // must not panic
    }

    #[test]
    fn test_delete_already_deleted_idempotent() {
        let id = make_blob(b"/already/gone2", b"z");
        silent_delete(id);
        let r = delete_blob(id, delete_flags::IDEMPOTENT).test_unwrap();
        assert_eq!(r.bytes_freed, 0);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Advanced management: tombstone log
// ─────────────────────────────────────────────────────────────────────────────

/// Entry in the tombstone log — records each deletion for
/// compatibility with the garbage collector.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TombstoneEntry {
    pub blob_id: [u8; 32],
    pub epoch_id: u64,
    pub deleted_at: u64,
    pub flags: u32,
    pub _pad: u32,
}

const _: () = assert!(core::mem::size_of::<TombstoneEntry>() == 56);
const TOMBSTONE_ENTRY_SIZE: usize = 56;

impl TombstoneEntry {
    /// Builds an entry from a deletion result.
    pub fn from_result(r: &DeleteResult, epoch: u64, ts: u64) -> Self {
        Self {
            blob_id: r.blob_id,
            epoch_id: epoch,
            deleted_at: ts,
            flags: 0,
            _pad: 0,
        }
    }
}

/// Encodes a block of tombstones into bytes for userspace transfer.
/// OOM-02: try_reserve. RECUR-01: while.
pub fn encode_tombstones(entries: &[TombstoneEntry]) -> ExofsResult<Vec<u8>> {
    let entry_size = TOMBSTONE_ENTRY_SIZE;
    let total = entries.len().saturating_mul(entry_size);
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve(total).map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < entries.len() {
        let raw = kernel_struct_to_bytes::<_, TOMBSTONE_ENTRY_SIZE>(&entries[i]);
        let mut j = 0usize;
        while j < entry_size {
            buf.push(raw[j]);
            j = j.wrapping_add(1);
        }
        i = i.wrapping_add(1);
    }
    Ok(buf)
}

// ─────────────────────────────────────────────────────────────────────────────
// Simulated recursion (directories) — RECUR-01: while, no recursion
// ─────────────────────────────────────────────────────────────────────────────

/// Deletion of a "directory": invalidates the directory blob as well as
/// the entries it references (stored in a minimal header+entries format).
///
/// Directory format: magic[4] + count[4] + entry_blob_id[32] * count.
/// RECUR-01: while, no recursion.
pub fn delete_directory(dir_blob: BlobId, flags: u32) -> ExofsResult<u64> {
    super::object_write::reject_if_immutable(dir_blob)?;
    let data = BLOB_CACHE.get(&dir_blob).ok_or(ExofsError::BlobNotFound)?;

    let mut total_freed = 0u64;

    if data.len() >= 8 {
        let count = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
        let max_entries = (data.len().saturating_sub(8)) / 32;
        let n = count.min(max_entries);
        let mut i = 0usize;
        while i < n {
            let off = 8usize.saturating_add(i.saturating_mul(32));
            if off.saturating_add(32) > data.len() {
                break;
            }
            let mut id_bytes = [0u8; 32];
            let mut k = 0usize;
            while k < 32 {
                id_bytes[k] = data[off.saturating_add(k)];
                k = k.wrapping_add(1);
            }
            let child = delete_blob(BlobId(id_bytes), flags | delete_flags::FORCE)?;
            total_freed = total_freed.saturating_add(child.bytes_freed);
            i = i.wrapping_add(1);
        }
    }
    drop(data);
    let dir = delete_blob(dir_blob, flags | delete_flags::FORCE)?;
    Ok(total_freed.saturating_add(dir.bytes_freed))
}

#[cfg(test)]
mod advanced_tests {
    use super::*;

    #[test]
    fn test_tombstone_entry_size() {
        assert_eq!(core::mem::size_of::<TombstoneEntry>(), 56);
    }

    #[test]
    fn test_tombstone_from_result() {
        let r = DeleteResult {
            blob_id: [0xABu8; 32],
            bytes_freed: 100,
            tombstoned: 1,
            _pad: 0,
        };
        let t = TombstoneEntry::from_result(&r, 7, 12345);
        assert_eq!(t.epoch_id, 7);
        assert_eq!(t.deleted_at, 12345);
    }

    #[test]
    fn test_encode_tombstones_empty() {
        let buf = encode_tombstones(&[]).test_unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn test_encode_tombstones_one() {
        let r = DeleteResult::default();
        let e = TombstoneEntry::from_result(&r, 1, 2);
        let buf = encode_tombstones(&[e]).test_unwrap();
        assert_eq!(buf.len(), 56);
    }

    #[test]
    fn test_encode_tombstones_multiple() {
        let entries = [TombstoneEntry::default(); 4];
        let buf = encode_tombstones(&entries).test_unwrap();
        assert_eq!(buf.len(), 56 * 4);
    }

    #[test]
    fn test_delete_directory_not_found() {
        let id = BlobId::from_bytes_blake3(b"/dir/nonex");
        assert!(delete_directory(id, 0).is_err());
    }

    #[test]
    fn test_delete_directory_empty() {
        let id = BlobId::from_bytes_blake3(b"/dir/empty/del");
        let mut hdr = [0u8; 8];
        hdr[0] = 0xCA;
        hdr[1] = 0xFE;
        hdr[2] = 0xD0;
        hdr[3] = 0xD1;
        BLOB_CACHE.insert(id, hdr.to_vec()).test_unwrap();
        let freed = delete_directory(id, 0).test_unwrap();
        assert_eq!(freed, 8);
        assert!(!object_exists(&id).test_unwrap());
    }
}
