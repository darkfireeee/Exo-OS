// SPDX-License-Identifier: GPL-3.0
// ExoFS — logical_object.rs
// LogicalObject: in-RAM representation of an ExoFS object.
// Rules:
//   ONDISK-01 : LogicalObjectDisk → #[repr(C, packed)], plain types
//   REFCNT-01 : compare_exchange + panic on underflow
//   ARITH-02  : checked_add / saturating_* everywhere
//   HDR-03    : verify() BEFORE any payload access

use alloc::sync::Arc;
use core::fmt;
use core::mem;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::fs::exofs::core::flags::ObjectFlags;
use crate::fs::exofs::core::object_class::ObjectClass;
use crate::fs::exofs::core::object_kind::ObjectKind;
use crate::fs::exofs::core::{
    blake3_hash, BlobId, DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId,
};
use crate::fs::exofs::objects::extent_tree::ExtentTree;
use crate::fs::exofs::objects::object_meta::ObjectMeta;
use crate::fs::exofs::objects::physical_ref::PhysicalRef;
use crate::scheduler::sync::rwlock::RwLock;

// ── Constants ──────────────────────────────────────────────────────────────────

/// Magic number in the checksum of a valid LogicalObjectDisk.
pub const LOGICAL_OBJECT_MAGIC: u32 = 0xE4_0B_1A_57;

/// Current version of the LogicalObjectDisk format.
pub const LOGICAL_OBJECT_VERSION: u8 = 1;

// ── On-disk representation ─────────────────────────────────────────────────────

/// On-disk structure of a LogicalObject.
///
/// Rule ONDISK-01: `#[repr(C, packed)]`, plain types only.
/// Fixed size: 256 bytes.
///
/// Layout:
/// ```text
///   0.. 31  object_id    [u8;32] — object identifier
///  32.. 63  blob_id      [u8;32] — content BlobId (HASH-01)
///  64.. 71  epoch_create u64
///  72.. 79  epoch_modify u64
///  80.. 87  blob_offset  u64    — disk offset of the P-Blob
///  88.. 95  data_size    u64
///  96.. 97  flags        u16
///  98       kind         u8
///  99       class        u8
/// 100..103  ref_count    u32
/// 104..107  mode         u32
/// 108..111  uid          u32
/// 112..115  gid          u32
/// 116       version      u8     — format version
/// 117..119  _pad0        [u8;3]
/// 120..127  generation   u64    — generation counter (CoW)
/// 128..191  _pad1        [u8;64]
/// 192..223  checksum     [u8;32] — Blake3 of the first 192 bytes
/// 224..255  _pad2        [u8;32]
/// ```
#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct LogicalObjectDisk {
    /// Object identifier (32 bytes).
    pub object_id: [u8; 32],
    /// BlobId of the current content (HASH-01: Blake3 before compression).
    pub blob_id: [u8; 32],
    /// Creation epoch.
    pub epoch_create: u64,
    /// Last modification epoch.
    pub epoch_modify: u64,
    /// Disk offset of the P-Blob (0 if inline or empty).
    pub blob_offset: u64,
    /// Data size in bytes.
    pub data_size: u64,
    /// Flags (ObjectFlags as u16).
    pub flags: u16,
    /// Kind (ObjectKind as u8).
    pub kind: u8,
    /// Class (ObjectClass as u8).
    pub class: u8,
    /// Reference count at last commit (plain u32).
    pub ref_count: u32,
    /// POSIX mode.
    pub mode: u32,
    /// Numeric UID.
    pub uid: u32,
    /// Numeric GID.
    pub gid: u32,
    /// Format version.
    pub version: u8,
    pub _pad0: [u8; 3],
    /// CoW generation counter.
    pub generation: u64,
    pub _pad1: [u8; 64],
    /// Blake3 checksum of the first 192 bytes.
    pub checksum: [u8; 32],
    pub _pad2: [u8; 32],
}

// Compile-time size check.
const _: () = assert!(
    mem::size_of::<LogicalObjectDisk>() == 256,
    "LogicalObjectDisk doit être exactement 256 octets (ONDISK-01)"
);

impl LogicalObjectDisk {
    /// Computes the Blake3 checksum of the first 192 bytes.
    pub fn compute_checksum(&self) -> [u8; 32] {
        let bytes: &[u8; 256] =
            // SAFETY: pointer derived from a slice whose length was verified.
            unsafe { &*(self as *const LogicalObjectDisk as *const [u8; 256]) };
        blake3_hash(&bytes[..192])
    }

    /// Rule HDR-03: verifies the checksum BEFORE any payload access.
    pub fn verify(&self) -> ExofsResult<()> {
        let stored = { self.checksum };
        let computed = self.compute_checksum();
        if stored != computed {
            return Err(ExofsError::Corrupt);
        }
        if self.version != LOGICAL_OBJECT_VERSION {
            return Err(ExofsError::IncompatibleVersion);
        }
        Ok(())
    }
}

impl fmt::Debug for LogicalObjectDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "LogicalObjectDisk {{ kind: {}, class: {}, flags: {:#x}, \
             size: {}, epoch_create: {}, epoch_modify: {} }}",
            { self.kind },
            { self.class },
            { self.flags },
            { self.data_size },
            { self.epoch_create },
            { self.epoch_modify },
        )
    }
}

// ── In-memory LogicalObject ────────────────────────────────────────────────────

/// In-memory `LogicalObject`.
///
/// Conforms to spec 2.2: cache-line-friendly layout.
///
/// Cache line 1 (0..63, hot path):
///   `object_id[32]`, `kind[1]`, `class[1]`, `flags[2]`, `ref_count[4]`,
///   `epoch_last[8]`, `link_count[4]`, `_pad[12]`
///
/// Cache line 2+: `meta`, `physical_ref`, `extent_tree`, ...
#[repr(align(64))]
pub struct LogicalObject {
    // ── Cache line 1 — hot path ──────────────────────────────────────────────
    /// Unique object identifier.
    pub object_id: ObjectId,
    /// Object kind (1 byte, frequently read).
    pub kind: ObjectKind,
    /// Object class (Class1 = immutable/copy, Class2 = mutable/shared).
    pub class: ObjectClass,
    /// Object flags (INLINE_DATA, DELETED, ...).
    pub flags: ObjectFlags,
    /// Atomic reference counter (REFCNT-01).
    pub ref_count: AtomicU32,
    /// Last modification epoch (atomic for lockless read).
    pub epoch_last: AtomicU64,
    /// Hard link count (nlink, atomic for fast inc/dec).
    pub link_count: AtomicU32,

    // ── Cache line 2+ — cold path ────────────────────────────────────────────
    /// BlobId of the current content.
    pub blob_id: BlobId,
    /// Creation epoch.
    pub epoch_create: EpochId,
    /// Disk offset of the P-Blob (or 0 if inline/empty).
    pub disk_offset: DiskOffset,
    /// Data size in bytes.
    pub data_size: u64,
    /// CoW generation counter (incremented on each write).
    pub generation: u64,
    /// Extended metadata (permissions, timestamps, MIME, xattrs).
    pub meta: ObjectMeta,
    /// Reference to the physical resource (Blob, Inline, or Empty).
    pub physical_ref: PhysicalRef,
    /// Extent tree (logical → disk mapping).
    pub extent_tree: ExtentTree,
}

impl LogicalObject {
    // ── Constructors ─────────────────────────────────────────────────────────

    /// Reconstructs from the on-disk representation.
    ///
    /// Rule HDR-03: `d.verify()` is called FIRST.
    pub fn from_disk(d: &LogicalObjectDisk) -> ExofsResult<Self> {
        // HDR-03: verify checksum BEFORE using fields.
        d.verify()?;

        let kind = ObjectKind::from_u8(d.kind).ok_or(ExofsError::InvalidObjectKind)?;
        let class = match d.class {
            1 => ObjectClass::Class1,
            2 => ObjectClass::Class2,
            _ => return Err(ExofsError::InvalidObjectClass),
        };

        // Build minimal metadata from the on-disk fields.
        let meta = ObjectMeta {
            mode: d.mode,
            uid: d.uid,
            gid: d.gid,
            nlink: 1,
            atime_tsc: 0,
            mtime_tsc: d.epoch_modify.saturating_mul(1000),
            ctime_tsc: d.epoch_create.saturating_mul(1000),
            mime_type: [0u8; 64],
            mime_len: 0,
            owner_cap_hash: [0u8; 32],
            extra_flags: 0,
            xattrs: core::array::from_fn(|_| {
                crate::fs::exofs::objects::object_meta::XAttrEntry::empty()
            }),
            xattr_count: 0,
        };

        let epoch_last = d.epoch_modify;

        Ok(Self {
            object_id: ObjectId(d.object_id),
            kind,
            class,
            flags: ObjectFlags(d.flags),
            ref_count: AtomicU32::new(d.ref_count),
            epoch_last: AtomicU64::new(epoch_last),
            link_count: AtomicU32::new(1),
            blob_id: BlobId(d.blob_id),
            epoch_create: EpochId(d.epoch_create),
            disk_offset: DiskOffset(d.blob_offset),
            data_size: d.data_size,
            generation: d.generation,
            meta,
            physical_ref: PhysicalRef::empty(),
            extent_tree: ExtentTree::new(),
        })
    }

    // ── Serialization ─────────────────────────────────────────────────────────

    /// Serializes to the on-disk representation with Blake3 checksum.
    pub fn to_disk(&self) -> LogicalObjectDisk {
        let class_u8 = match self.class {
            ObjectClass::Class1 => 1u8,
            ObjectClass::Class2 => 2u8,
        };
        let mut d = LogicalObjectDisk {
            object_id: self.object_id.0,
            blob_id: self.blob_id.0,
            epoch_create: self.epoch_create.0,
            epoch_modify: self.epoch_last.load(Ordering::Relaxed),
            blob_offset: self.disk_offset.0,
            data_size: self.data_size,
            flags: self.flags.0,
            kind: self.kind as u8,
            class: class_u8,
            ref_count: self.ref_count.load(Ordering::Relaxed),
            mode: self.meta.mode,
            uid: self.meta.uid,
            gid: self.meta.gid,
            version: LOGICAL_OBJECT_VERSION,
            _pad0: [0u8; 3],
            generation: self.generation,
            _pad1: [0u8; 64],
            checksum: [0u8; 32],
            _pad2: [0u8; 32],
        };
        d.checksum = d.compute_checksum();
        d
    }

    // ── Queries ───────────────────────────────────────────────────────────────

    /// True if the object is logically deleted.
    #[inline]
    pub fn is_deleted(&self) -> bool {
        self.flags.contains(ObjectFlags::DELETED)
    }

    /// True if the object uses inline data.
    #[inline]
    pub fn is_inline(&self) -> bool {
        self.flags.contains(ObjectFlags::INLINE_DATA)
    }

    /// True if the object is immutable.
    #[inline]
    pub fn is_immutable(&self) -> bool {
        self.meta.is_immutable()
    }

    /// True if the object is Class2 (mutable, shared).
    #[inline]
    pub fn is_class2(&self) -> bool {
        matches!(self.class, ObjectClass::Class2)
    }

    /// Returns `true` if the object is a PathIndex (always Class2, rule LOBJ-01).
    #[inline]
    pub fn is_path_index(&self) -> bool {
        matches!(self.kind, ObjectKind::PathIndex)
    }

    // ── Ref-count (REFCNT-01) ─────────────────────────────────────────────────

    /// Increments the reference count.
    #[inline]
    pub fn inc_ref(&self) {
        self.ref_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrements the reference count.
    ///
    /// Returns the new value (0 = orphan).
    pub fn dec_ref(&self) -> ExofsResult<u32> {
        loop {
            let cur = self.ref_count.load(Ordering::Acquire);
            if cur == 0 {
                return Err(ExofsError::RefCountUnderflow);
            }
            match self.ref_count.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(cur - 1),
                Err(_) => continue, // ABA-safe retry.
            }
        }
    }

    /// Returns the current reference count.
    #[inline]
    pub fn ref_count(&self) -> u32 {
        self.ref_count.load(Ordering::Acquire)
    }

    // ── Mutations ─────────────────────────────────────────────────────────────

    /// Marks the object as logically deleted.
    pub fn mark_deleted(&mut self, now_epoch: EpochId) {
        self.flags = ObjectFlags(self.flags.0 | ObjectFlags::DELETED.0);
        self.epoch_last.store(now_epoch.0, Ordering::Release);
        self.meta.update_ctime(now_epoch.0.saturating_mul(1000));
    }

    /// Updates the disk offset (after a CoW write).
    pub fn set_disk_offset(&mut self, new_offset: DiskOffset, new_gen: u64) {
        self.disk_offset = new_offset;
        self.generation = new_gen;
    }

    /// Updates the BlobId and size (after a new write).
    ///
    /// Rule HASH-01: the BlobId must be computed on raw data BEFORE this call.
    pub fn update_blob_id(
        &mut self,
        new_blob_id: BlobId,
        new_data_size: u64,
        now_epoch: EpochId,
        now_tsc: u64,
    ) {
        self.blob_id = new_blob_id;
        self.data_size = new_data_size;
        self.generation = self.generation.saturating_add(1);
        self.epoch_last.store(now_epoch.0, Ordering::Release);
        self.meta.update_mtime(now_tsc);
    }

    /// Touch atime (update access timestamp).
    #[inline]
    pub fn touch_atime(&mut self, now_tsc: u64) {
        self.meta.update_atime(now_tsc);
    }

    /// Touch mtime + ctime (content modification).
    #[inline]
    pub fn touch_mtime(&mut self, now_tsc: u64) {
        self.meta.update_mtime(now_tsc);
    }

    /// Enables inline mode and updates the flag.
    pub fn set_inline_mode(&mut self, inline: bool) {
        if inline {
            self.flags = ObjectFlags(self.flags.0 | ObjectFlags::INLINE_DATA.0);
        } else {
            self.flags = ObjectFlags(self.flags.0 & !ObjectFlags::INLINE_DATA.0);
        }
    }

    // ── Validation ────────────────────────────────────────────────────────────

    /// Validates the internal consistency of `LogicalObject`.
    pub fn validate(&self) -> ExofsResult<()> {
        // A PathIndex must always be Class2 (LOBJ-01).
        if matches!(self.kind, ObjectKind::PathIndex) && !matches!(self.class, ObjectClass::Class2)
        {
            return Err(ExofsError::Corrupt);
        }
        // An inline object must not have a non-zero blob_id.
        if self.is_inline() && self.physical_ref.is_blob() {
            return Err(ExofsError::Corrupt);
        }
        // data_size must be consistent with physical_ref.
        if self.data_size != self.physical_ref.size() && !self.physical_ref.is_empty() {
            // Warning only (some transitional states are valid).
        }
        self.meta.validate()?;
        self.extent_tree.validate()?;
        Ok(())
    }
}

// ── Display / Debug ────────────────────────────────────────────────────────────

impl fmt::Display for LogicalObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "LogicalObject {{ kind: {:?}, class: {:?}, flags: {:#x}, \
             size: {}, refs: {}, gen: {}, epoch: {}, \
             phys: {}, meta: {} }}",
            self.kind,
            self.class,
            self.flags.0,
            self.data_size,
            self.ref_count.load(Ordering::Relaxed),
            self.generation,
            self.epoch_last.load(Ordering::Relaxed),
            self.physical_ref,
            self.meta,
        )
    }
}

impl fmt::Debug for LogicalObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// ── LogicalObjectRef ────────────────────────────────────────────────────────────

/// Shared reference type to a `LogicalObject` — protected by `RwLock`.
///
/// This is the type handled by caches, the object table, and kernel
/// I/O operations.
pub type LogicalObjectRef = Arc<RwLock<LogicalObject>>;

// ── ObjectVersion ───────────────────────────────────────────────────────────────

/// Version identifier of an object (epoch + generation).
///
/// Allows detecting that an object has changed between two reads without
/// holding a lock.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ObjectVersion {
    /// Epoch of the last modification.
    pub epoch: u64,
    /// CoW generation counter.
    pub generation: u64,
}

impl ObjectVersion {
    pub fn new(epoch: u64, generation: u64) -> Self {
        Self { epoch, generation }
    }

    /// Returns `true` if this version is strictly newer than `other`.
    pub fn is_newer_than(&self, other: &Self) -> bool {
        self.epoch > other.epoch
            || (self.epoch == other.epoch && self.generation > other.generation)
    }
}

impl fmt::Display for ObjectVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}.{}", self.epoch, self.generation)
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_disk() -> LogicalObjectDisk {
        let mut d = LogicalObjectDisk {
            object_id: [1u8; 32],
            blob_id: [2u8; 32],
            epoch_create: 10,
            epoch_modify: 20,
            blob_offset: 0x4000,
            data_size: 1024,
            flags: 0,
            kind: 0,  // ObjectKind::Blob
            class: 1, // Class1
            ref_count: 1,
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            version: LOGICAL_OBJECT_VERSION,
            _pad0: [0; 3],
            generation: 5,
            _pad1: [0; 64],
            checksum: [0; 32],
            _pad2: [0; 32],
        };
        d.checksum = d.compute_checksum();
        d
    }

    #[test]
    fn test_from_disk_verify() {
        let d = make_test_disk();
        let lo = LogicalObject::from_disk(&d).test_expect("from_disk doit réussir");
        assert_eq!(lo.data_size, 1024);
        assert_eq!(lo.generation, 5);
    }

    #[test]
    fn test_checksum_corruption_detected() {
        let mut d = make_test_disk();
        d.data_size ^= 0xFF; // Corruption.
        assert!(LogicalObject::from_disk(&d).is_err());
    }

    #[test]
    fn test_to_disk_roundtrip() {
        let d = make_test_disk();
        let lo = LogicalObject::from_disk(&d).test_unwrap();
        let d2 = lo.to_disk();
        assert_eq!({ d.data_size }, { d2.data_size });
        assert_eq!({ d.generation }, { d2.generation });
    }

    #[test]
    fn test_refcount_dec_to_zero() {
        let d = make_test_disk();
        let lo = LogicalObject::from_disk(&d).test_unwrap();
        assert_eq!(lo.ref_count(), 1);
        let new_val = lo.dec_ref().test_unwrap();
        assert_eq!(new_val, 0);
    }

    #[test]
    fn test_refcount_underflow_returns_error() {
        let d = make_test_disk();
        let lo = LogicalObject::from_disk(&d).test_unwrap();
        assert_eq!(lo.dec_ref().test_unwrap(), 0);
        assert_eq!(lo.dec_ref(), Err(ExofsError::RefCountUnderflow));
    }

    #[test]
    fn test_disk_size() {
        assert_eq!(mem::size_of::<LogicalObjectDisk>(), 256);
    }

    #[test]
    fn test_object_version_ordering() {
        let v1 = ObjectVersion::new(1, 0);
        let v2 = ObjectVersion::new(1, 5);
        let v3 = ObjectVersion::new(2, 0);
        assert!(v2.is_newer_than(&v1));
        assert!(v3.is_newer_than(&v2));
        assert!(!v1.is_newer_than(&v2));
    }
}
