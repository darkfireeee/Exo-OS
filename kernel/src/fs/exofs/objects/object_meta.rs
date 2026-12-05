// SPDX-License-Identifier: GPL-3.0
// ExoFS — object_meta.rs
// Object metadata: timestamps, mode, owner, MIME type, capability.
// Rules:
//   ONDISK-01 : ObjectMetaDisk → #[repr(C, packed)], plain types only
//   ARITH-02  : checked_add / saturating_* for all arithmetic
//   NO-STD-07 : no HashMap — BTreeMap or fixed array
//   SEC-04    : never include secret content in dumps / Display

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use core::fmt;
use core::mem;

// ── Constants ──────────────────────────────────────────────────────────────────

/// Maximum length of the MIME type field (64 bytes, UTF-8 or ASCII, zero-padded).
pub const MIME_TYPE_LEN: usize = 64;

/// Length of the owner capability hash (Blake3 → 32 bytes).
pub const OWNER_CAP_HASH_LEN: usize = 32;

/// On-disk size of `ObjectMetaDisk` (must be 8-byte aligned).
pub const OBJECT_META_DISK_SIZE: usize = mem::size_of::<ObjectMetaDisk>();

/// Sentinel value for "invalid timestamp".
pub const TIMESTAMP_INVALID: u64 = 0;

/// Default UNIX file mode: rw-r--r-- (0o644).
pub const MODE_DEFAULT_FILE: u32 = 0o644;
/// Default UNIX directory mode: rwxr-xr-x (0o755).
pub const MODE_DEFAULT_DIR: u32 = 0o755;

/// Maximum number of inline extended attributes.
pub const XATTR_MAX_INLINE: usize = 8;
/// Maximum length of an xattr key (bytes).
pub const XATTR_KEY_MAX_LEN: usize = 64;
/// Maximum length of an xattr value (bytes).
pub const XATTR_VAL_MAX_LEN: usize = 128;

// ── On-disk representation ─────────────────────────────────────────────────────

/// Object metadata persisted on disk.
///
/// Rule ONDISK-01: `#[repr(C, packed)]`, plain types only (`u32`, `u64`,
/// byte arrays). No pointers, no `AtomicU*`.
///
/// Layout (256 bytes total):
/// ```text
///  0.. 3  mode           u32
///  4.. 7  uid            u32
///  8..11  gid            u32
/// 12..15  nlink          u32
/// 16..23  atime_tsc      u64
/// 24..31  mtime_tsc      u64
/// 32..39  ctime_tsc      u64
/// 40..103 mime_type      [u8;64]
/// 104..135 owner_cap_hash [u8;32]
/// 136..139 extra_flags   u32
/// 140..251 _pad          [u8;112]
/// 252..255 checksum      u32  (CRC32 of the first 252 bytes)
/// ```
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ObjectMetaDisk {
    /// UNIX mode (permissions + object type in the top 4 bits).
    pub mode: u32,
    /// Numeric UID of the owner.
    pub uid: u32,
    /// Numeric GID of the group.
    pub gid: u32,
    /// Hard link count.
    pub nlink: u32,
    /// Last access timestamp (TSC µs since boot).
    pub atime_tsc: u64,
    /// Last content modification timestamp.
    pub mtime_tsc: u64,
    /// Last metadata modification timestamp.
    pub ctime_tsc: u64,
    /// Object MIME type (ASCII/UTF-8, zero-padded).
    pub mime_type: [u8; MIME_TYPE_LEN],
    /// Blake3 hash of the owner capability.
    pub owner_cap_hash: [u8; OWNER_CAP_HASH_LEN],
    /// Extra flags (immutable, append-only, ...).
    pub extra_flags: u32,
    /// Padding to reach exactly 256 bytes.
    pub _pad: [u8; 112],
    /// CRC32 checksum of the preceding 252 bytes.
    pub checksum: u32,
}

// Compile-time static layout validation.
const _ASSERT_META_DISK_256: () = assert!(
    mem::size_of::<ObjectMetaDisk>() == 256,
    "ObjectMetaDisk doit faire exactement 256 octets (ONDISK-01)"
);

// ── Extra flags ────────────────────────────────────────────────────────────────

/// Immutable object (no writes allowed).
pub const META_FLAG_IMMUTABLE: u32 = 1 << 0;
/// Append-only mode.
pub const META_FLAG_APPEND_ONLY: u32 = 1 << 1;
/// Encrypted data (hint for cache).
pub const META_FLAG_ENCRYPTED: u32 = 1 << 2;
/// MIME type explicitly set by user.
pub const META_FLAG_MIME_EXPLICIT: u32 = 1 << 3;
/// Extended attribute present.
pub const META_FLAG_HAS_XATTR: u32 = 1 << 4;

// ── Inline extended attribute ──────────────────────────────────────────────────

/// An extended attribute (xattr) stored inline in `ObjectMeta`.
#[derive(Clone)]
pub struct XAttrEntry {
    /// UTF-8 key, zero-padded to `XATTR_KEY_MAX_LEN`.
    pub key: [u8; XATTR_KEY_MAX_LEN],
    /// Actual key length.
    pub key_len: u8,
    /// Raw value.
    pub value: [u8; XATTR_VAL_MAX_LEN],
    /// Actual value length.
    pub val_len: u16,
}

impl XAttrEntry {
    /// Creates an empty slot (sentinel).
    pub const fn empty() -> Self {
        Self {
            key: [0u8; XATTR_KEY_MAX_LEN],
            key_len: 0,
            value: [0u8; XATTR_VAL_MAX_LEN],
            val_len: 0,
        }
    }

    /// Returns `true` if this slot is free.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.key_len == 0
    }

    /// Key slice (without zero padding).
    #[inline]
    pub fn key_slice(&self) -> &[u8] {
        &self.key[..self.key_len as usize]
    }

    /// Value slice (without zero padding).
    #[inline]
    pub fn value_slice(&self) -> &[u8] {
        &self.value[..self.val_len as usize]
    }
}

impl fmt::Debug for XAttrEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key_str = core::str::from_utf8(self.key_slice()).unwrap_or("<non-utf8>");
        write!(
            f,
            "XAttrEntry {{ key: {:?}, val_len: {} }}",
            key_str, self.val_len
        )
    }
}

// ── In-memory ObjectMeta ───────────────────────────────────────────────────────

/// In-memory metadata of an ExoFS object.
///
/// Holds the full set of persistent metadata:
/// UNIX permissions, timestamps (TSC µs), MIME type, owner capability hash,
/// and up to `XATTR_MAX_INLINE` inline extended attributes.
#[derive(Clone)]
pub struct ObjectMeta {
    /// UNIX mode (permissions, type in top 4 bits).
    pub mode: u32,
    /// Numeric UID.
    pub uid: u32,
    /// Numeric GID.
    pub gid: u32,
    /// Hard link count.
    pub nlink: u32,
    /// Last access timestamp (TSC µs).
    pub atime_tsc: u64,
    /// Last content modification timestamp (TSC µs).
    pub mtime_tsc: u64,
    /// Last metadata modification timestamp (TSC µs).
    pub ctime_tsc: u64,
    /// MIME type (ASCII/UTF-8, `\0`-terminated in the array).
    pub mime_type: [u8; MIME_TYPE_LEN],
    /// Actual length of MIME type (0 = unset).
    pub mime_len: usize,
    /// Blake3 hash of the owner capability.
    pub owner_cap_hash: [u8; OWNER_CAP_HASH_LEN],
    /// Extra flags (META_FLAG_*).
    pub extra_flags: u32,
    /// Inline extended attributes array (free slots = is_empty()).
    pub xattrs: [XAttrEntry; XATTR_MAX_INLINE],
    /// Number of extended attributes currently in use.
    pub xattr_count: usize,
}

impl ObjectMeta {
    // ── Constructors ─────────────────────────────────────────────────────────

    /// Creates metadata with default values for a regular file.
    ///
    /// # Arguments
    /// * `uid`     — creator UID.
    /// * `gid`     — creator GID.
    /// * `now_tsc` — current TSC timestamp (µs since boot).
    pub fn new_file(uid: u32, gid: u32, now_tsc: u64) -> Self {
        Self {
            mode: MODE_DEFAULT_FILE,
            uid,
            gid,
            nlink: 1,
            atime_tsc: now_tsc,
            mtime_tsc: now_tsc,
            ctime_tsc: now_tsc,
            mime_type: [0u8; MIME_TYPE_LEN],
            mime_len: 0,
            owner_cap_hash: [0u8; OWNER_CAP_HASH_LEN],
            extra_flags: 0,
            xattrs: core::array::from_fn(|_| XAttrEntry::empty()),
            xattr_count: 0,
        }
    }

    /// Creates metadata with default values for a directory.
    ///
    /// `nlink` is 2 (`.` and parent).
    pub fn new_dir(uid: u32, gid: u32, now_tsc: u64) -> Self {
        let mut m = Self::new_file(uid, gid, now_tsc);
        m.mode = MODE_DEFAULT_DIR;
        m.nlink = 2;
        m
    }

    /// Reconstructs from the on-disk representation after CRC32 verification.
    ///
    /// Returns `ExofsError::Corrupt` if the checksum does not match.
    pub fn from_disk(d: &ObjectMetaDisk) -> ExofsResult<Self> {
        let stored = d.checksum;
        let computed = crc32_of_meta(d);
        if stored != computed {
            return Err(ExofsError::Corrupt);
        }
        let mime_len = d
            .mime_type
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(MIME_TYPE_LEN);

        Ok(Self {
            mode: d.mode,
            uid: d.uid,
            gid: d.gid,
            nlink: d.nlink,
            atime_tsc: d.atime_tsc,
            mtime_tsc: d.mtime_tsc,
            ctime_tsc: d.ctime_tsc,
            mime_type: d.mime_type,
            mime_len,
            owner_cap_hash: d.owner_cap_hash,
            extra_flags: d.extra_flags,
            xattrs: core::array::from_fn(|_| XAttrEntry::empty()),
            xattr_count: 0,
        })
    }

    // ── Serialization ─────────────────────────────────────────────────────────

    /// Serializes to the on-disk representation with computed CRC32 checksum.
    pub fn to_disk(&self) -> ObjectMetaDisk {
        let mut d = ObjectMetaDisk {
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
            nlink: self.nlink,
            atime_tsc: self.atime_tsc,
            mtime_tsc: self.mtime_tsc,
            ctime_tsc: self.ctime_tsc,
            mime_type: self.mime_type,
            owner_cap_hash: self.owner_cap_hash,
            extra_flags: self.extra_flags,
            _pad: [0u8; 112],
            checksum: 0,
        };
        d.checksum = crc32_of_meta(&d);
        d
    }

    // ── Timestamps ────────────────────────────────────────────────────────────

    /// Updates `atime_tsc` if `new_tsc > atime_tsc` (no regression).
    #[inline]
    pub fn update_atime(&mut self, new_tsc: u64) {
        if new_tsc > self.atime_tsc {
            self.atime_tsc = new_tsc;
        }
    }

    /// Updates `mtime_tsc` and `ctime_tsc`.
    #[inline]
    pub fn update_mtime(&mut self, new_tsc: u64) {
        if new_tsc > self.mtime_tsc {
            self.mtime_tsc = new_tsc;
        }
        if new_tsc > self.ctime_tsc {
            self.ctime_tsc = new_tsc;
        }
    }

    /// Updates `ctime_tsc` only (metadata change without content change).
    #[inline]
    pub fn update_ctime(&mut self, new_tsc: u64) {
        if new_tsc > self.ctime_tsc {
            self.ctime_tsc = new_tsc;
        }
    }

    // ── MIME type ─────────────────────────────────────────────────────────────

    /// Returns the MIME type as a UTF-8 `&str` (without null terminator).
    /// Returns `"application/octet-stream"` if unset or invalid UTF-8.
    #[inline]
    pub fn mime_as_str(&self) -> &str {
        let slice = &self.mime_type[..self.mime_len];
        core::str::from_utf8(slice).unwrap_or("application/octet-stream")
    }

    /// Sets the MIME type from a byte slice (truncated to 64 bytes).
    pub fn set_mime(&mut self, src: &[u8]) -> ExofsResult<()> {
        if src.is_empty() {
            self.mime_type = [0u8; MIME_TYPE_LEN];
            self.mime_len = 0;
            self.extra_flags &= !META_FLAG_MIME_EXPLICIT;
            return Ok(());
        }
        let effective = src.iter().position(|&b| b == 0).unwrap_or(src.len());
        let copy_len = effective.min(MIME_TYPE_LEN);

        self.mime_type = [0u8; MIME_TYPE_LEN];
        self.mime_type[..copy_len].copy_from_slice(&src[..copy_len]);
        self.mime_len = copy_len;
        self.extra_flags |= META_FLAG_MIME_EXPLICIT;
        Ok(())
    }

    /// Returns `true` if the MIME type has been explicitly set.
    #[inline]
    pub fn has_mime(&self) -> bool {
        self.mime_len > 0
    }

    // ── Owner capability ──────────────────────────────────────────────────────

    /// Records the Blake3 hash of the owner capability.
    #[inline]
    pub fn set_owner_cap_hash(&mut self, hash: [u8; OWNER_CAP_HASH_LEN]) {
        self.owner_cap_hash = hash;
    }

    /// Returns the owner capability hash.
    #[inline]
    pub fn owner_cap_hash(&self) -> &[u8; OWNER_CAP_HASH_LEN] {
        &self.owner_cap_hash
    }

    // ── Permissions ───────────────────────────────────────────────────────────

    /// Returns the 12 UNIX permission bits.
    #[inline]
    pub fn permissions(&self) -> u32 {
        self.mode & 0o7777
    }

    /// Changes permissions (chmod). Updates ctime.
    #[inline]
    pub fn chmod(&mut self, new_perms: u32, now_tsc: u64) {
        self.mode = (self.mode & !0o7777) | (new_perms & 0o7777);
        self.update_ctime(now_tsc);
    }

    /// Changes owner/group. Updates ctime.
    pub fn chown(&mut self, new_uid: Option<u32>, new_gid: Option<u32>, now_tsc: u64) {
        if let Some(u) = new_uid {
            self.uid = u;
        }
        if let Some(g) = new_gid {
            self.gid = g;
        }
        self.update_ctime(now_tsc);
    }

    // ── Hard links ────────────────────────────────────────────────────────────

    /// Increments `nlink` with overflow protection (ARITH-02).
    pub fn inc_nlink(&mut self, now_tsc: u64) -> ExofsResult<()> {
        self.nlink = self.nlink.checked_add(1).ok_or(ExofsError::Overflow)?;
        self.update_ctime(now_tsc);
        Ok(())
    }

    /// Decrements `nlink`. Returns `Err` if already 0.
    pub fn dec_nlink(&mut self, now_tsc: u64) -> ExofsResult<()> {
        self.nlink = self.nlink.checked_sub(1).ok_or(ExofsError::Underflow)?;
        self.update_ctime(now_tsc);
        Ok(())
    }

    // ── Flags ─────────────────────────────────────────────────────────────────

    /// Returns `true` if `META_FLAG_IMMUTABLE` is set.
    #[inline]
    pub fn is_immutable(&self) -> bool {
        self.extra_flags & META_FLAG_IMMUTABLE != 0
    }

    /// Returns `true` if append-only mode is active.
    #[inline]
    pub fn is_append_only(&self) -> bool {
        self.extra_flags & META_FLAG_APPEND_ONLY != 0
    }

    /// Sets or clears the immutable flag.
    #[inline]
    pub fn set_immutable(&mut self, v: bool, now_tsc: u64) {
        if v {
            self.extra_flags |= META_FLAG_IMMUTABLE;
        } else {
            self.extra_flags &= !META_FLAG_IMMUTABLE;
        }
        self.update_ctime(now_tsc);
    }

    /// Sets or clears the append-only flag.
    #[inline]
    pub fn set_append_only(&mut self, v: bool, now_tsc: u64) {
        if v {
            self.extra_flags |= META_FLAG_APPEND_ONLY;
        } else {
            self.extra_flags &= !META_FLAG_APPEND_ONLY;
        }
        self.update_ctime(now_tsc);
    }

    // ── Inline extended attributes ────────────────────────────────────────────

    /// Returns an xattr value by key, or `None` if it does not exist.
    pub fn xattr_get<'a>(&'a self, key: &[u8]) -> Option<&'a [u8]> {
        for entry in &self.xattrs {
            if !entry.is_empty() && entry.key_slice() == key {
                return Some(entry.value_slice());
            }
        }
        None
    }

    /// Inserts or updates an inline xattr.
    ///
    /// Returns `ExofsError::NoSpace` if the inline table is full and the key
    /// is not already present.
    pub fn xattr_set(&mut self, key: &[u8], value: &[u8], now_tsc: u64) -> ExofsResult<()> {
        if key.is_empty() || key.len() > XATTR_KEY_MAX_LEN {
            return Err(ExofsError::InvalidArgument);
        }
        if value.len() > XATTR_VAL_MAX_LEN {
            return Err(ExofsError::InvalidArgument);
        }
        // Update if the key already exists.
        for entry in self.xattrs.iter_mut() {
            if !entry.is_empty() && entry.key_slice() == key {
                entry.value = [0u8; XATTR_VAL_MAX_LEN];
                entry.value[..value.len()].copy_from_slice(value);
                entry.val_len = value.len() as u16;
                self.update_ctime(now_tsc);
                return Ok(());
            }
        }
        // New slot.
        if self.xattr_count >= XATTR_MAX_INLINE {
            return Err(ExofsError::NoSpace);
        }
        for entry in self.xattrs.iter_mut() {
            if entry.is_empty() {
                entry.key = [0u8; XATTR_KEY_MAX_LEN];
                entry.key[..key.len()].copy_from_slice(key);
                entry.key_len = key.len() as u8;
                entry.value = [0u8; XATTR_VAL_MAX_LEN];
                entry.value[..value.len()].copy_from_slice(value);
                entry.val_len = value.len() as u16;
                self.xattr_count = self.xattr_count.saturating_add(1);
                self.extra_flags |= META_FLAG_HAS_XATTR;
                self.update_ctime(now_tsc);
                return Ok(());
            }
        }
        Err(ExofsError::NoSpace)
    }

    /// Removes an xattr by key.
    ///
    /// Returns `ExofsError::NotFound` if the key does not exist.
    pub fn xattr_remove(&mut self, key: &[u8], now_tsc: u64) -> ExofsResult<()> {
        for entry in self.xattrs.iter_mut() {
            if !entry.is_empty() && entry.key_slice() == key {
                *entry = XAttrEntry::empty();
                self.xattr_count = self.xattr_count.saturating_sub(1);
                if self.xattr_count == 0 {
                    self.extra_flags &= !META_FLAG_HAS_XATTR;
                }
                self.update_ctime(now_tsc);
                return Ok(());
            }
        }
        Err(ExofsError::NotFound)
    }

    /// Iterates over all non-empty inline xattr keys.
    pub fn xattr_list(&self) -> impl Iterator<Item = &[u8]> {
        self.xattrs
            .iter()
            .filter(|e| !e.is_empty())
            .map(|e| e.key_slice())
    }

    // ── Validation ────────────────────────────────────────────────────────────

    /// Validates the internal consistency of metadata.
    pub fn validate(&self) -> ExofsResult<()> {
        if self.nlink == 0 {
            return Err(ExofsError::Corrupt);
        }
        if self.mime_len > MIME_TYPE_LEN {
            return Err(ExofsError::Corrupt);
        }
        for &b in &self.mime_type[..self.mime_len] {
            if b < 0x20 || b > 0x7E {
                return Err(ExofsError::InvalidArgument);
            }
        }
        let actual = self.xattrs.iter().filter(|e| !e.is_empty()).count();
        if actual != self.xattr_count {
            return Err(ExofsError::Corrupt);
        }
        Ok(())
    }

    // ── Mode constants (compatibility) ────────────────────────────────────────

    /// Regular POSIX mode (file) — rw-r--r--.
    pub const MODE_FILE: u32 = MODE_DEFAULT_FILE;
    /// Directory POSIX mode — rwxr-xr-x.
    pub const MODE_DIR: u32 = MODE_DEFAULT_DIR;
}

// ── Display ────────────────────────────────────────────────────────────────────

impl fmt::Display for ObjectMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ObjectMeta {{ mode: 0o{:04o}, uid: {}, gid: {}, nlink: {}, \
             atime: {}, mtime: {}, ctime: {}, mime: {:?}, xattrs: {} }}",
            self.mode,
            self.uid,
            self.gid,
            self.nlink,
            self.atime_tsc,
            self.mtime_tsc,
            self.ctime_tsc,
            self.mime_as_str(),
            self.xattr_count,
        )
    }
}

impl fmt::Debug for ObjectMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// ── ObjectMetaStats ────────────────────────────────────────────────────────────

/// Aggregated statistics for metadata operations.
#[derive(Default, Debug)]
pub struct ObjectMetaStats {
    /// Number of serializations to disk.
    pub to_disk_count: u64,
    /// Number of deserializations from disk.
    pub from_disk_count: u64,
    /// Number of CRC32 checksum failures.
    pub checksum_errors: u64,
    /// Number of permission updates.
    pub chmod_count: u64,
    /// Number of ownership changes.
    pub chown_count: u64,
    /// Number of xattr set operations.
    pub xattr_set_count: u64,
    /// Number of xattr remove operations.
    pub xattr_rm_count: u64,
}

impl ObjectMetaStats {
    pub const fn new() -> Self {
        Self {
            to_disk_count: 0,
            from_disk_count: 0,
            checksum_errors: 0,
            chmod_count: 0,
            chown_count: 0,
            xattr_set_count: 0,
            xattr_rm_count: 0,
        }
    }
}

impl fmt::Display for ObjectMetaStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ObjectMetaStats {{ to_disk: {}, from_disk: {}, crc_err: {}, \
             chmod: {}, chown: {}, xattr_set: {}, xattr_rm: {} }}",
            self.to_disk_count,
            self.from_disk_count,
            self.checksum_errors,
            self.chmod_count,
            self.chown_count,
            self.xattr_set_count,
            self.xattr_rm_count,
        )
    }
}

// ── Internal CRC32 ─────────────────────────────────────────────────────────────
// CRC-32/ISO-HDLC (polynomial 0xEDB88320), without static BSS table.

/// Computes the CRC32 of the first 252 bytes of an `ObjectMetaDisk`
/// (everything except the trailing 4-byte `checksum` field).
fn crc32_of_meta(d: &ObjectMetaDisk) -> u32 {
    let bytes: &[u8; 256] =
        // SAFETY: pointer derived from a slice whose length was verified.
        unsafe { &*(d as *const ObjectMetaDisk as *const [u8; 256]) };
    crc32_compute(&bytes[..252])
}

/// Pure Rust CRC32/ISO-HDLC computation, without BSS table.
pub fn crc32_compute(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc ^ 0xFFFF_FFFF
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_file_defaults() {
        let m = ObjectMeta::new_file(1000, 1000, 42_000_000);
        assert_eq!(m.mode, MODE_DEFAULT_FILE);
        assert_eq!(m.nlink, 1);
        assert_eq!(m.atime_tsc, 42_000_000);
        assert_eq!(m.mtime_tsc, 42_000_000);
    }

    #[test]
    fn test_to_disk_from_disk_roundtrip() {
        let mut m = ObjectMeta::new_file(500, 500, 9999);
        m.set_mime(b"text/plain").test_unwrap();
        let d = m.to_disk();
        let m2 = ObjectMeta::from_disk(&d).test_expect("from_disk should succeed");
        assert_eq!(m2.uid, 500);
        assert_eq!(m2.mime_as_str(), "text/plain");
    }

    #[test]
    fn test_xattr_set_get_remove() {
        let mut m = ObjectMeta::new_file(0, 0, 1);
        m.xattr_set(b"user.tag", b"hello", 2).test_unwrap();
        assert_eq!(m.xattr_get(b"user.tag"), Some(b"hello".as_slice()));
        m.xattr_remove(b"user.tag", 3).test_unwrap();
        assert_eq!(m.xattr_get(b"user.tag"), None);
    }

    #[test]
    fn test_crc_corruption_detected() {
        let m = ObjectMeta::new_file(0, 0, 1);
        let mut d = m.to_disk();
        d.uid ^= 0xFF;
        assert!(ObjectMeta::from_disk(&d).is_err());
    }

    #[test]
    fn test_nlink_overflow_protected() {
        let mut m = ObjectMeta::new_file(0, 0, 0);
        m.nlink = u32::MAX;
        assert!(m.inc_nlink(0).is_err());
    }

    #[test]
    fn test_update_atime_no_regression() {
        let mut m = ObjectMeta::new_file(0, 0, 1000);
        m.update_atime(500);
        assert_eq!(m.atime_tsc, 1000);
        m.update_atime(2000);
        assert_eq!(m.atime_tsc, 2000);
    }

    #[test]
    fn test_xattr_table_full() {
        let mut m = ObjectMeta::new_file(0, 0, 0);
        for i in 0..XATTR_MAX_INLINE {
            let key = [b'a' + i as u8; 4];
            m.xattr_set(&key, b"v", 0).test_unwrap();
        }
        assert!(m.xattr_set(b"overflow", b"v", 0).is_err());
    }
}
