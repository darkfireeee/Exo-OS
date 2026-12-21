//! object_stat.rs — SYS_EXOFS_OBJECT_STAT (506) — ExoFS object statistics.
//!
//! RULE 9/10/RECUR-01/OOM-02/ARITH-02.

use super::object_fd::OBJECT_TABLE;
use super::object_store;
use super::validation::{
    copy_kernel_bytes_to_struct, exofs_err_to_errno, kernel_struct_to_bytes, read_user_path_heap,
    write_user_struct, CapabilityType, EFAULT, EINVAL,
};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::{object_id_from_blob_id, BlobId};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Stat flags
// ─────────────────────────────────────────────────────────────────────────────

pub mod stat_flags {
    pub const USE_FD: u32 = 0x0001;
    pub const NO_FOLLOW: u32 = 0x0002;
    pub const INCLUDE_HASH: u32 = 0x0004;
    pub const INCLUDE_EPOCH: u32 = 0x0008;
    pub const VALID_MASK: u32 = USE_FD | NO_FOLLOW | INCLUDE_HASH | INCLUDE_EPOCH;
}

// ─────────────────────────────────────────────────────────────────────────────
// ObjectStat struct
// ─────────────────────────────────────────────────────────────────────────────

/// Full report on an ExoFS object — C ABI compatible.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ObjectStat {
    /// Blob identifier (cache keys).
    pub blob_id: [u8; 32],
    /// Object identifier (Blake3 XOR 0x5A).
    pub object_id: [u8; 32],
    /// Content size in bytes.
    pub size: u64,
    /// Current epoch number.
    pub epoch_id: u64,
    /// Reference count (hard links).
    pub link_count: u32,
    /// Access flags (open_flags).
    pub access_flags: u32,
    /// Object type: 0=file, 1=directory, 2=link, 3=snapshot.
    pub kind: u8,
    /// Alignment.
    pub _pad: [u8; 7],
    /// Content hash (Blake3, 32 bytes) — filled if INCLUDE_HASH is set.
    pub content_hash: [u8; 32],
    /// Owner UID.
    pub owner_uid: u64,
    /// Reserved for future ABI extensions.
    pub _reserved: [u8; 40],
}

const _: () = assert!(
    core::mem::size_of::<ObjectStat>() == 176,
    "ObjectStat ABI size changed — verifier syscall object_stat"
);
const OBJECT_STAT_SIZE: usize = 176;

impl Default for ObjectStat {
    fn default() -> Self {
        Self {
            blob_id: [0; 32],
            object_id: [0; 32],
            size: 0,
            epoch_id: 0,
            link_count: 0,
            access_flags: 0,
            kind: 0,
            _pad: [0; 7],
            content_hash: [0; 32],
            owner_uid: 0,
            _reserved: [0; 40],
        }
    }
}

impl ObjectStat {
    /// Builds a stat from a BlobId + cache data.
    fn from_blob(blob_id: BlobId, data: &[u8], epoch_id: u64, kind: u8) -> Self {
        let bid = blob_id.as_bytes();
        let obj_id = object_id_from_blob_id(&blob_id);

        let mut s = ObjectStat {
            size: data.len() as u64,
            epoch_id,
            link_count: 1,
            access_flags: 0,
            kind,
            ..Self::default()
        };
        let mut j = 0usize;
        while j < 32 {
            s.blob_id[j] = bid[j];
            j = j.wrapping_add(1);
        }
        let mut k = 0usize;
        while k < 32 {
            s.object_id[k] = obj_id.0[k];
            k = k.wrapping_add(1);
        }
        s
    }

    /// Fills the content_hash field with the Blake3 hash of the content.
    fn fill_hash(&mut self, data: &[u8]) {
        let h = BlobId::from_bytes_blake3(data);
        let hb = h.as_bytes();
        let mut i = 0usize;
        while i < 32 {
            self.content_hash[i] = hb[i];
            i = i.wrapping_add(1);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Stat by BlobId
// ─────────────────────────────────────────────────────────────────────────────

fn stat_blob(blob_id: BlobId, flags: u32) -> ExofsResult<ObjectStat> {
    let data = match BLOB_CACHE.get(&blob_id) {
        Some(data) => data,
        None => match object_store::load_blob_data_if_available(&blob_id)? {
            Some(data) => {
                BLOB_CACHE.insert(blob_id, data)?;
                BLOB_CACHE.get(&blob_id).ok_or(ExofsError::BlobNotFound)?
            }
            None => return Err(ExofsError::BlobNotFound),
        },
    };
    let mut s = ObjectStat::from_blob(blob_id, &data, 0, 0);
    if flags & stat_flags::INCLUDE_HASH != 0 {
        s.fill_hash(&data);
    }
    Ok(s)
}

// ─────────────────────────────────────────────────────────────────────────────
// Stat by fd
// ─────────────────────────────────────────────────────────────────────────────

fn stat_by_fd(fd: u32, flags: u32) -> ExofsResult<ObjectStat> {
    let entry = OBJECT_TABLE.get(fd)?;
    let blob_id = entry.blob_id;
    let data = BLOB_CACHE.get(&blob_id).ok_or(ExofsError::BlobNotFound)?;
    let mut s = ObjectStat::from_blob(blob_id, &data, entry.epoch_id, 0);
    s.access_flags = entry.flags;
    s.owner_uid = entry.owner_uid;
    if flags & stat_flags::INCLUDE_HASH != 0 {
        s.fill_hash(&data);
    }
    Ok(s)
}

// ─────────────────────────────────────────────────────────────────────────────
// Stat by path
// ─────────────────────────────────────────────────────────────────────────────

fn stat_by_path(path_bytes: &[u8], path_len: usize, flags: u32) -> ExofsResult<ObjectStat> {
    if path_len == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let blob_id = BlobId::from_bytes_blake3(&path_bytes[..path_len]);
    stat_blob(blob_id, flags)
}

// ─────────────────────────────────────────────────────────────────────────────
// Compact ExoFsFileStat format (104 bytes — Rust library/std & libs/exo-syscall ABI)
// ─────────────────────────────────────────────────────────────────────────────

/// Compact 104-byte ExoFsFileStat format expected by `library/std` and `libs/exo-syscall`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExoFsFileStat {
    pub object_id: [u8; 32],
    pub content_hash: [u8; 32],
    pub size: u64,
    pub mode: u32,
    pub flags: u32,
    pub ctime_ns: u64,
    pub mtime_ns: u64,
    pub generation: u64,
}

const _: () = assert!(
    core::mem::size_of::<ExoFsFileStat>() == 104,
    "ExoFsFileStat layout must be exactly 104 bytes"
);

// ─────────────────────────────────────────────────────────────────────────────
// Handler SYS_EXOFS_OBJECT_STAT (506)
// ─────────────────────────────────────────────────────────────────────────────

/// `exofs_object_stat(fd_or_path, is_fd_or_path_len, flags, out_ptr, _, _) -> 0 or errno`
///
/// If `flags & USE_FD`: `fd_or_path` is a u32 fd.
/// Otherwise: `fd_or_path` is a userspace pointer to a path string.
pub fn sys_exofs_object_stat(
    fd_or_path: u64,
    _length: u64,
    flags: u64,
    out_ptr: u64,
    _a5: u64,
    cap_rights: u64,
) -> i64 {
    // Support the 3-argument calling convention: syscall(SYS_EXOFS_OBJECT_STAT, fd, out_ptr, 104)
    // where arg2 (_length) is the userspace output pointer, and arg3 (flags) is the expected size (104).
    let (real_out_ptr, is_exofs_stat104, f) = if out_ptr == 0 && _length != 0 && flags == 104 {
        (_length, true, stat_flags::USE_FD)
    } else {
        (out_ptr, _length == 104, flags as u32)
    };

    if real_out_ptr == 0 {
        return EFAULT;
    }
    if !is_exofs_stat104 && (f & !stat_flags::VALID_MASK != 0) {
        return EINVAL;
    }

    // FIX-SEC-T0.4: the bogus `cap_rights` arg is ignored; authority comes from the cap.
    let _ = cap_rights;
    let result = if f & stat_flags::USE_FD != 0 {
        let fd = fd_or_path as u32;
        // STAT cap required on the fd's object (always present after an open).
        if let Err(e) = super::captable::check_fd(fd, CapabilityType::ExoFsObjectStat) {
            return e;
        }
        match stat_by_fd(fd, f) {
            Ok(s) => s,
            Err(e) => return exofs_err_to_errno(e),
        }
    } else {
        if fd_or_path == 0 {
            return EFAULT;
        }
        let mut path_buf: Vec<u8> = Vec::new();
        let actual_len = match read_user_path_heap(fd_or_path, &mut path_buf) {
            Ok(l) => l,
            Err(e) => return e,
        };
        // FIX-SEC-T0.4: stat-by-path = metadata query, permissive in TIER 0
        // (hardened in TIER 1: policy "who can stat which path").
        match stat_by_path(&path_buf, actual_len, f) {
            Ok(s) => s,
            Err(e) => return exofs_err_to_errno(e),
        }
    };

    if is_exofs_stat104 {
        let st104 = ExoFsFileStat {
            object_id: result.object_id,
            content_hash: if result.content_hash == [0u8; 32] {
                result.blob_id
            } else {
                result.content_hash
            },
            size: result.size,
            mode: if result.kind == 1 {
                0o040755
            } else {
                0o100644
            },
            flags: result.access_flags,
            ctime_ns: 0,
            mtime_ns: 0,
            generation: result.epoch_id,
        };
        match write_user_struct(real_out_ptr, &st104) {
            Ok(_) => 0i64,
            Err(e) => e,
        }
    } else {
        match write_user_struct(real_out_ptr, &result) {
            Ok(_) => 0i64,
            Err(e) => e,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Public helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the logical size of an object (0 if absent).
pub fn object_size(blob_id: &BlobId) -> ExofsResult<u64> {
    if let Some(len) = BLOB_CACHE.len(blob_id) {
        return Ok(len as u64);
    }
    Ok(object_store::persisted_size(blob_id)?.unwrap_or(0))
}

/// Returns the simulated last modification time (provided epoch_id, 0 otherwise).
pub fn object_epoch(blob_id: &BlobId) -> u64 {
    BLOB_CACHE.get(blob_id).map(|_| 0u64).unwrap_or(0)
}

/// Returns true if the object is a directory (magic header).
pub fn is_directory(blob_id: &BlobId) -> bool {
    let data = match BLOB_CACHE.get(blob_id) {
        Some(d) => d,
        None => return false,
    };
    if data.len() < 4 {
        return false;
    }
    data[0] == 0xCA && data[1] == 0xFE && data[2] == 0xD0 && data[3] == 0xD1
}

/// Builds a compact stats block for multiple blobs.
/// OOM-02: try_reserve. RECUR-01: while.
pub fn stat_batch(blob_ids: &[BlobId], flags: u32) -> ExofsResult<Vec<ObjectStat>> {
    let mut out: Vec<ObjectStat> = Vec::new();
    out.try_reserve(blob_ids.len())
        .map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < blob_ids.len() {
        let s = stat_blob(blob_ids[i], flags).unwrap_or_default();
        out.push(s);
        i = i.wrapping_add(1);
    }
    Ok(out)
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
    fn test_stat_size_check() {
        assert_eq!(core::mem::size_of::<ObjectStat>(), 176);
    }

    #[test]
    fn test_stat_blob_basic() {
        let id = insert(b"/stat/basic", b"hello");
        let s = stat_blob(id, 0).test_unwrap();
        assert_eq!(s.size, 5);
    }

    #[test]
    fn test_stat_blob_not_found() {
        let id = BlobId::from_bytes_blake3(b"/stat/missing/obj");
        assert!(stat_blob(id, 0).is_err());
    }

    #[test]
    fn test_stat_with_hash() {
        let id = insert(b"/stat/hash", b"content");
        let s = stat_blob(id, stat_flags::INCLUDE_HASH).test_unwrap();
        assert_ne!(s.content_hash, [0u8; 32]);
    }

    #[test]
    fn test_stat_object_id_differs() {
        let id = insert(b"/stat/ids", b"xyz");
        let s = stat_blob(id, 0).test_unwrap();
        assert_ne!(s.blob_id, s.object_id);
    }

    #[test]
    fn test_stat_by_path_ok() {
        let path = b"/statpath/test";
        insert(path, b"data");
        let s = stat_by_path(path, path.len(), 0).test_unwrap();
        assert_eq!(s.size, 4);
    }

    #[test]
    fn test_stat_by_path_empty() {
        assert!(stat_by_path(b"", 0, 0).is_err());
    }

    #[test]
    fn test_object_size() {
        let id = insert(b"/objsize", b"12345678");
        assert_eq!(object_size(&id).test_unwrap(), 8);
    }

    #[test]
    fn test_is_directory_false() {
        let id = insert(b"/isdir/no", b"regular data");
        assert!(!is_directory(&id));
    }

    #[test]
    fn test_is_directory_true() {
        let id = BlobId::from_bytes_blake3(b"/isdir/yes");
        let hdr = [0xCAu8, 0xFE, 0xD0, 0xD1, 0, 0, 0, 0];
        BLOB_CACHE.insert(id, hdr.to_vec()).test_unwrap();
        assert!(is_directory(&id));
    }

    #[test]
    fn test_stat_batch() {
        let ids = [insert(b"/batch/s1", b"a"), insert(b"/batch/s2", b"bb")];
        let results = stat_batch(&ids, 0).test_unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[1].size, 2);
    }

    #[test]
    fn test_sys_stat_null_out() {
        assert_eq!(sys_exofs_object_stat(0, 0, 0, 0, 0, 0), EFAULT);
    }

    #[test]
    fn test_stat_invalid_flags() {
        assert_eq!(sys_exofs_object_stat(1, 0, 0xDEAD, 1, 0, 0), EINVAL);
    }

    #[test]
    fn test_stat_blob_from_constructor() {
        let id = BlobId::from_bytes_blake3(b"/stat/ctor");
        let data = b"test data bytes here";
        let s = ObjectStat::from_blob(id, data, 42, 1);
        assert_eq!(s.size, 20);
        assert_eq!(s.epoch_id, 42);
        assert_eq!(s.kind, 1);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Advanced utilities: stats export/diff
// ─────────────────────────────────────────────────────────────────────────────

/// Size difference between two versions of the same object.
/// ARITH-02: saturating_sub.
pub fn size_delta(old: &ObjectStat, new_size: u64) -> i64 {
    let diff = new_size.saturating_sub(old.size);
    diff as i64
}

/// Returns true if both stats refer to the same object (identical blob_id).
pub fn same_object(a: &ObjectStat, b: &ObjectStat) -> bool {
    let mut eq = true;
    let mut i = 0usize;
    while i < 32 {
        if a.blob_id[i] != b.blob_id[i] {
            eq = false;
            break;
        }
        i = i.wrapping_add(1);
    }
    eq
}

/// Serializes an `ObjectStat` into raw bytes.
/// OOM-02: try_reserve. RECUR-01: while.
pub fn serialize_stat(s: &ObjectStat) -> ExofsResult<Vec<u8>> {
    let size = OBJECT_STAT_SIZE;
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve(size).map_err(|_| ExofsError::NoMemory)?;
    let raw = kernel_struct_to_bytes::<_, OBJECT_STAT_SIZE>(s);
    let mut i = 0usize;
    while i < size {
        buf.push(raw[i]);
        i = i.wrapping_add(1);
    }
    Ok(buf)
}

/// Deserializes an `ObjectStat` from a byte slice.
pub fn deserialize_stat(bytes: &[u8]) -> ExofsResult<ObjectStat> {
    let size = OBJECT_STAT_SIZE;
    if bytes.len() < size {
        return Err(ExofsError::InvalidArgument);
    }
    let mut s = ObjectStat::default();
    copy_kernel_bytes_to_struct(&mut s, bytes)?;
    Ok(s)
}

/// Compares the content hash of two stats.
/// Returns `true` if identical (content unchanged).
pub fn same_content(a: &ObjectStat, b: &ObjectStat) -> bool {
    let mut eq = true;
    let mut i = 0usize;
    while i < 32 {
        if a.content_hash[i] != b.content_hash[i] {
            eq = false;
            break;
        }
        i = i.wrapping_add(1);
    }
    eq
}

/// Returns true if the stat indicates the object was modified (non-zero hash).
pub fn is_content_known(s: &ObjectStat) -> bool {
    let mut nonzero = false;
    let mut i = 0usize;
    while i < 32 {
        if s.content_hash[i] != 0 {
            nonzero = true;
            break;
        }
        i = i.wrapping_add(1);
    }
    nonzero
}

// ─────────────────────────────────────────────────────────────────────────────
// Compact stat for logging
// ─────────────────────────────────────────────────────────────────────────────

/// Compact version of ObjectStat for the audit log.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CompactStat {
    pub blob_id: [u8; 32],
    pub size: u64,
    pub epoch_id: u64,
    pub kind: u8,
    pub _pad: [u8; 7],
}

const _: () = assert!(core::mem::size_of::<CompactStat>() == 56);

impl CompactStat {
    pub fn from_full(s: &ObjectStat) -> Self {
        let mut c = Self {
            size: s.size,
            epoch_id: s.epoch_id,
            kind: s.kind,
            ..Self::default()
        };
        let mut i = 0usize;
        while i < 32 {
            c.blob_id[i] = s.blob_id[i];
            i = i.wrapping_add(1);
        }
        c
    }
}

#[cfg(test)]
mod advanced_tests {
    use super::*;

    fn insert(path: &[u8], data: &[u8]) -> BlobId {
        let id = BlobId::from_bytes_blake3(path);
        BLOB_CACHE.insert(id, data.to_vec()).test_unwrap();
        id
    }

    #[test]
    fn test_size_delta_positive() {
        let s = ObjectStat {
            size: 100,
            ..ObjectStat::default()
        };
        assert_eq!(size_delta(&s, 150), 50);
    }

    #[test]
    fn test_size_delta_negative_clamped() {
        let s = ObjectStat {
            size: 200,
            ..ObjectStat::default()
        };
        // saturating_sub clamps to 0 so delta = 0
        assert_eq!(size_delta(&s, 50), 0);
    }

    #[test]
    fn test_same_object_true() {
        let id = insert(b"/same/obj/a", b"x");
        let s1 = stat_blob(id, 0).test_unwrap();
        let s2 = stat_blob(id, 0).test_unwrap();
        assert!(same_object(&s1, &s2));
    }

    #[test]
    fn test_same_object_false() {
        let id1 = insert(b"/same/obj/b1", b"x");
        let id2 = insert(b"/same/obj/b2", b"y");
        let s1 = stat_blob(id1, 0).test_unwrap();
        let s2 = stat_blob(id2, 0).test_unwrap();
        assert!(!same_object(&s1, &s2));
    }

    #[test]
    fn test_serialize_deserialize() {
        let id = insert(b"/serde/stat", b"test123");
        let s = stat_blob(id, 0).test_unwrap();
        let bytes = serialize_stat(&s).test_unwrap();
        let s2 = deserialize_stat(&bytes).test_unwrap();
        assert_eq!(s.size, s2.size);
    }

    #[test]
    fn test_deserialize_too_short() {
        assert!(deserialize_stat(&[0u8; 10]).is_err());
    }

    #[test]
    fn test_compact_stat() {
        let id = insert(b"/compact/stat", b"abc");
        let s = stat_blob(id, 0).test_unwrap();
        let c = CompactStat::from_full(&s);
        assert_eq!(c.size, 3);
    }

    #[test]
    fn test_compact_stat_size() {
        assert_eq!(core::mem::size_of::<CompactStat>(), 56);
    }

    #[test]
    fn test_is_content_known_false() {
        let s = ObjectStat::default();
        assert!(!is_content_known(&s));
    }

    #[test]
    fn test_is_content_known_true() {
        let id = insert(b"/hash/known", b"data for hash");
        let s = stat_blob(id, stat_flags::INCLUDE_HASH).test_unwrap();
        assert!(is_content_known(&s));
    }

    #[test]
    fn test_same_content_identical() {
        let id = insert(b"/same/content", b"payload");
        let s = stat_blob(id, stat_flags::INCLUDE_HASH).test_unwrap();
        assert!(same_content(&s, &s));
    }

    #[test]
    fn test_same_content_different() {
        let id1 = insert(b"/diff/c1", b"aaa");
        let id2 = insert(b"/diff/c2", b"bbb");
        let s1 = stat_blob(id1, stat_flags::INCLUDE_HASH).test_unwrap();
        let s2 = stat_blob(id2, stat_flags::INCLUDE_HASH).test_unwrap();
        assert!(!same_content(&s1, &s2));
    }
}
