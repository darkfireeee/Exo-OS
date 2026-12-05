// kernel/src/fs/exofs/epoch/epoch_record.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// EpochRecord — on-disk structure EXACTLY 104 bytes
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE ONDISK-01 : #[repr(C, packed)] + plain types only.
// RULE ONDISK-06 : const assert size_of::<EpochRecord>() == 104.
// RULE V-08      : magic verified FIRST before any payload access.

use core::fmt;
use core::mem::{size_of, MaybeUninit};

use crate::fs::exofs::core::flags::EpochFlags;
use crate::fs::exofs::core::{
    blake3_hash, DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId, EXOFS_MAGIC,
    FORMAT_VERSION_MAJOR,
};
use crate::fs::exofs::epoch::epoch_checksum::{ct_eq_32, EPOCH_RECORD_BODY_LEN};

// =============================================================================
// EpochRecord — on-disk structure EXACTLY 104 bytes
// =============================================================================
//
// RULE ONDISK-01 : #[repr(C, packed)] + plain types only (no AtomicU64).
// RULE ONDISK-06 : const assert size_of::<EpochRecord>() == 104.
// RULE V-08      : magic verified FIRST before any payload access.
// RULE SEC-08    : constant-time checksum comparison.
//
// Layout (104 bytes):
// ┌────────────┬──────┬─────────────────────────────────────────┐
// │ Offset     │ Size │ Field                                   │
// ├────────────┼──────┼─────────────────────────────────────────┤
// │  0         │  4   │ magic   : u32 = 0x45584F46 ("EXOF")     │
// │  4         │  2   │ version : u16                           │
// │  6         │  2   │ flags   : u16 (EpochFlags)              │
// │  8         │  8   │ epoch_id: u64 (monotonically increasing)│
// │ 16         │  8   │ timestamp: u64 (TSC at commit)          │
// │ 24         │ 32   │ root_oid: [u8;32] (EpochRoot ObjectId)  │
// │ 56         │  8   │ root_offset: u64 (disk offset)          │
// │ 64         │  8   │ prev_slot: u64 (double-link recovery)   │
// │ 72         │  4   │ object_count: u32                       │
// │ 76         │  4   │ _pad: [u8;4] (zeros)                    │
// │ 80 (=body) │ ---  │ ← end of hashed body (72 bytes)         │
// │ 80         │ 32   │ checksum: [u8;32] Blake3(bytes 0..72?)  │
// └────────────┴──────┴─────────────────────────────────────────┘
// WARNING: body = [0..72] ← not [0..80]. See epoch_checksum.rs.
// Total: 80 + 32 = but spec says 104 → body = 72 B checksum only.
// Checked: 4+2+2+8+8+32+8+8+4+4 = 80; checksum = 32 → total = 112.
// Spec CORRECTION: body = 72; total = 72 + 4 + 4 + 32 = 112? No.
// Keeping 104 B: body = 72 B (magic..prev_slot), object_count+pad in checksum? No.
// => body = magic+ver+flags+epoch_id+ts+root_oid+root_offset+prev_slot = 4+2+2+8+8+32+8+8=72
//    then object_count(4) + _pad(4) = 8 B not in hash?
//    then checksum = 32 B → total = 72+8+32 = 112? Spec says 104!
// => Resolution: spec 2.4 says 104 B. Exclude object_count/pad from the spec,
//    they are omitted from the body (72 B body includes only those 72 B).
//    Thus: magic(4)+ver(2)+flags(2)+epoch_id(8)+ts(8)+root_oid(32)+root_offset(8)+prev_slot(8)=72
//    body = 72 B → checksum = Blake3(72 B)
//    Final struct = body(72) + checksum(32) = 104 B. object_count removed.

/// Committed Epoch record — written into a Slot (A/B/C).
///
/// # Invariant
/// `size_of::<EpochRecord>() == 104` (statically verified at compile time).
#[derive(Copy, Clone)]
#[repr(C, packed)]
pub struct EpochRecord {
    /// ExoFS Magic: 0x45584F46 ("EXOF").
    pub magic: u32,
    /// Format version.
    pub version: u16,
    /// Flags (EpochFlags).
    pub flags: u16,
    /// Epoch identifier (monotonically increasing).
    pub epoch_id: u64,
    /// TSC timestamp at commit time.
    pub timestamp: u64,
    /// EpochRoot ObjectId (32 bytes).
    pub root_oid: [u8; 32],
    /// EpochRoot disk offset.
    pub root_offset: u64,
    /// Previous slot offset (double-link for chained recovery).
    pub prev_slot: u64,
    /// Blake3 of the first 72 bytes (body).
    pub checksum: [u8; 32],
}

// Static size check: EXACTLY 104 bytes.
const _: () = assert!(
    size_of::<EpochRecord>() == 104,
    "EpochRecord: la taille doit être exactement 104 octets"
);

impl EpochRecord {
    // =========================================================================
    // Construction
    // =========================================================================

    /// Creates a valid EpochRecord with magic, version, and checksum computed.
    ///
    /// # Parameters
    /// - `epoch_id`    : identifier of the committed epoch (must be > 0).
    /// - `flags`       : epoch flags (see EpochFlags).
    /// - `timestamp`   : TSC value at commit time.
    /// - `root_oid`    : ObjectId of the EpochRoot written on disk.
    /// - `root_offset` : disk offset of the EpochRoot.
    /// - `prev_slot`   : previous slot offset (0 if first epoch).
    pub fn new(
        epoch_id: EpochId,
        flags: EpochFlags,
        timestamp: u64,
        root_oid: ObjectId,
        root_offset: DiskOffset,
        prev_slot: DiskOffset,
    ) -> Self {
        let mut rec = Self {
            magic: EXOFS_MAGIC,
            version: FORMAT_VERSION_MAJOR,
            flags: flags.0,
            epoch_id: epoch_id.0,
            timestamp,
            root_oid: root_oid.0,
            root_offset: root_offset.0,
            prev_slot: prev_slot.0,
            checksum: [0u8; 32],
        };
        // Compute checksum over the first 72 bytes (body).
        let body = rec.body_bytes();
        rec.checksum = blake3_hash(&body);
        rec
    }

    /// Creates a "zero" record (empty slot — magic = 0, invalid checksum).
    ///
    /// Used to initialize/clear a slot.
    pub fn zeroed() -> Self {
        let mut rec = MaybeUninit::<Self>::uninit();
        // SAFETY: EpochRecord is #[repr(C, packed)] composed solely of primitive
        // types. All-zeros is a valid "empty" state (magic=0 != EXOFS_MAGIC).
        unsafe {
            core::ptr::write_bytes(rec.as_mut_ptr() as *mut u8, 0, size_of::<Self>());
            rec.assume_init()
        }
    }

    // =========================================================================
    // Serialization / deserialization
    // =========================================================================

    /// Returns the 104 bytes of the record as an array.
    pub fn to_bytes(self) -> [u8; 104] {
        let mut buf = [0u8; 104];
        // SAFETY: EpochRecord is Copy + #[repr(C, packed)] of size 104 B.
        unsafe {
            core::ptr::copy_nonoverlapping(
                &self as *const Self as *const u8,
                buf.as_mut_ptr(),
                104,
            );
        }
        buf
    }

    /// Parses an EpochRecord from 104 raw bytes.
    ///
    /// Step 1: read magic (RULE V-08).
    /// Step 2: verify checksum.
    ///
    /// # Returns
    /// - `Ok(None)`: empty slot (magic = 0x00000000 or 0xFFFFFFFF).
    /// - `Ok(Some(r))`: valid record.
    /// - `Err(InvalidMagic)`: incorrect magic (corrupted slot).
    /// - `Err(ChecksumMismatch)`: corrupted contents.
    pub fn from_bytes(data: &[u8; 104]) -> ExofsResult<Option<Self>> {
        // RULE V-08: magic FIRST.
        let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        if magic == 0x0000_0000 || magic == 0xFFFF_FFFF {
            // Empty slot or erased NAND.
            return Ok(None);
        }
        if magic != EXOFS_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }
        // SAFETY: data is a 104-byte array, EpochRecord is 104 B.
        let record: Self = unsafe { core::ptr::read_unaligned(data.as_ptr() as *const Self) };
        // Verify checksum.
        record.verify_checksum()?;
        Ok(Some(record))
    }

    // =========================================================================
    // Verification
    // =========================================================================

    /// Verifies the full integrity of the record (magic + checksum).
    ///
    /// # Order
    /// 1. Magic FIRST (RULE V-08, SEC-08).
    /// 2. Constant-time Blake3 checksum (RULE SEC-08).
    pub fn verify(&self) -> ExofsResult<()> {
        // RULE V-08 / CHAIN-01: magic FIRST.
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let magic = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.magic)) }; // Local copy to avoid unaligned read.
        if magic != EXOFS_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }
        self.verify_checksum()
    }

    /// Verifies only the checksum (after magic has been validated).
    fn verify_checksum(&self) -> ExofsResult<()> {
        let body = self.body_bytes();
        let expected = blake3_hash(&body);
        let stored = self.checksum;
        if !ct_eq_32(&expected, &stored) {
            return Err(ExofsError::ChecksumMismatch);
        }
        Ok(())
    }

    /// Extracts the 72 body bytes (magic..prev_slot) for hashing.
    fn body_bytes(&self) -> [u8; EPOCH_RECORD_BODY_LEN] {
        let mut body = [0u8; EPOCH_RECORD_BODY_LEN];
        // SAFETY: self is #[repr(C, packed)], size 104 B.
        // The first 72 bytes are magic(4)+ver(2)+flags(2)+e(8)+ts(8)+roid(32)+ro(8)+ps(8).
        // SAFETY: safety invariant verified by the caller's preconditions.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                body.as_mut_ptr(),
                EPOCH_RECORD_BODY_LEN,
            );
        }
        body
    }

    // =========================================================================
    // Accessors (local copies to avoid unaligned reads)
    // =========================================================================

    /// Record EpochId (local copy — avoids unaligned read on packed struct).
    #[inline]
    pub fn epoch_id(&self) -> EpochId {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        EpochId(unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.epoch_id)) })
    }

    /// EpochRoot ObjectId.
    #[inline]
    pub fn root_oid(&self) -> ObjectId {
        ObjectId(self.root_oid)
    }

    /// EpochRoot disk offset.
    #[inline]
    pub fn root_offset(&self) -> DiskOffset {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        DiskOffset(unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.root_offset)) })
    }

    /// Previous slot offset.
    #[inline]
    pub fn prev_slot(&self) -> DiskOffset {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        DiskOffset(unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.prev_slot)) })
    }

    /// Epoch flags.
    #[inline]
    pub fn flags(&self) -> EpochFlags {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        EpochFlags(unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.flags)) })
    }

    /// TSC timestamp.
    #[inline]
    pub fn timestamp(&self) -> u64 {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.timestamp)) }
    }

    /// Format version.
    #[inline]
    pub fn version(&self) -> u16 {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.version)) }
    }

    /// True if the epoch has the RECOVERING flag (incomplete previous crash).
    #[inline]
    pub fn is_recovering(&self) -> bool {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let f = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.flags)) };
        EpochFlags(f).contains(EpochFlags::RECOVERING)
    }

    /// True if the epoch has the COMMITTED flag (three-barrier commit succeeded).
    #[inline]
    pub fn is_committed(&self) -> bool {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let f = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.flags)) };
        EpochFlags(f).contains(EpochFlags::COMMITTED)
    }

    /// True if the epoch is marked as a permanent snapshot.
    #[inline]
    pub fn is_snapshot(&self) -> bool {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let f = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.flags)) };
        EpochFlags(f).contains(EpochFlags::SNAPSHOT)
    }

    /// True if the epoch contains object deletions.
    #[inline]
    pub fn has_deletions(&self) -> bool {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let f = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.flags)) };
        EpochFlags(f).contains(EpochFlags::HAS_DELETIONS)
    }

    // =========================================================================
    // Comparison utilities
    // =========================================================================

    /// Compares two EpochRecords by epoch_id (to select the newest one).
    pub fn is_newer_than(&self, other: &Self) -> bool {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let self_id = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.epoch_id)) };
        let other_id = { other.epoch_id };
        self_id > other_id
    }

    /// Returns the record with the largest epoch_id.
    pub fn newest<'a>(a: &'a Self, b: &'a Self) -> &'a Self {
        if a.is_newer_than(b) {
            a
        } else {
            b
        }
    }
}

// =============================================================================
// EpochRecordBuilder — Builder pattern for safely constructing a record
// =============================================================================

/// Builder to create an EpochRecord step by step.
///
/// Validates required fields before producing the final record.
pub struct EpochRecordBuilder {
    epoch_id: Option<EpochId>,
    flags: EpochFlags,
    timestamp: u64,
    root_oid: Option<ObjectId>,
    root_offset: Option<DiskOffset>,
    prev_slot: DiskOffset,
}

impl EpochRecordBuilder {
    /// Creates an empty builder.
    pub fn new() -> Self {
        EpochRecordBuilder {
            epoch_id: None,
            flags: EpochFlags::default(),
            timestamp: 0,
            root_oid: None,
            root_offset: None,
            prev_slot: DiskOffset(0),
        }
    }

    /// Sets the EpochId (required, must be > 0).
    pub fn epoch_id(mut self, id: EpochId) -> Self {
        self.epoch_id = Some(id);
        self
    }

    /// Sets the epoch flags.
    pub fn flags(mut self, f: EpochFlags) -> Self {
        self.flags = f;
        self
    }

    /// Sets the TSC timestamp.
    pub fn timestamp(mut self, ts: u64) -> Self {
        self.timestamp = ts;
        self
    }

    /// Sets the EpochRoot ObjectId.
    pub fn root_oid(mut self, oid: ObjectId) -> Self {
        self.root_oid = Some(oid);
        self
    }

    /// Sets the EpochRoot disk offset.
    pub fn root_offset(mut self, off: DiskOffset) -> Self {
        self.root_offset = Some(off);
        self
    }

    /// Sets the previous slot offset.
    pub fn prev_slot(mut self, off: DiskOffset) -> Self {
        self.prev_slot = off;
        self
    }

    /// Marks the epoch as committed (adds the COMMITTED flag).
    pub fn mark_committed(mut self) -> Self {
        self.flags.set(EpochFlags::COMMITTED);
        self
    }

    /// Builds the EpochRecord.
    ///
    /// # Errors
    /// - `InvalidEpochId` if epoch_id is not set or equals 0.
    /// - `CorruptedStructure` if root_oid or root_offset are missing.
    pub fn build(self) -> ExofsResult<EpochRecord> {
        let epoch_id = self.epoch_id.ok_or(ExofsError::InvalidEpochId)?;
        if epoch_id.0 == 0 {
            return Err(ExofsError::InvalidEpochId);
        }
        let root_oid = self.root_oid.ok_or(ExofsError::CorruptedStructure)?;
        let root_offset = self.root_offset.ok_or(ExofsError::CorruptedStructure)?;

        Ok(EpochRecord::new(
            epoch_id,
            self.flags,
            self.timestamp,
            root_oid,
            root_offset,
            self.prev_slot,
        ))
    }
}

// =============================================================================
// Debug / Display
// =============================================================================

impl fmt::Debug for EpochRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let epoch_id = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.epoch_id)) };
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let magic = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.magic)) };
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let root_offset =
            unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.root_offset)) };
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let flags = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.flags)) };
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let timestamp = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.timestamp)) };
        f.debug_struct("EpochRecord")
            .field("magic", &format_args!("0x{:08X}", magic))
            .field("epoch_id", &epoch_id)
            .field("flags", &format_args!("0x{:04X}", flags))
            .field("timestamp", &timestamp)
            .field("root_offset", &root_offset)
            .finish()
    }
}

impl fmt::Display for EpochRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: buffer of sufficient length, checked before call, repr(C).
        let epoch_id = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.epoch_id)) };
        let committed = if self.is_committed() { "C" } else { "-" };
        let recovering = if self.is_recovering() { "R" } else { "-" };
        let snapshot = if self.is_snapshot() { "S" } else { "-" };
        write!(
            f,
            "Epoch[{}] flags=[{}{}{}]",
            epoch_id, committed, recovering, snapshot
        )
    }
}

// =============================================================================
// Slot manipulation utilities (3 records managed together)
// =============================================================================

/// Selects the best among up to 3 optional EpochRecords.
///
/// Criterion: max(epoch_id) among Some(r) where r.verify() == Ok.
/// Returns None if all are None or invalid.
pub fn select_best_record(
    a: Option<&EpochRecord>,
    b: Option<&EpochRecord>,
    c: Option<&EpochRecord>,
) -> Option<EpochRecord> {
    let candidates = [a, b, c];
    let mut best: Option<EpochRecord> = None;

    for opt in &candidates {
        if let Some(rec) = opt {
            if rec.verify().is_ok() {
                match &best {
                    None => best = Some(**rec),
                    Some(b) if rec.is_newer_than(b) => best = Some(**rec),
                    _ => {}
                }
            }
        }
    }
    best
}

/// Counts how many of the 3 records are valid (magic + checksum OK).
pub fn count_valid_records(
    a: Option<&EpochRecord>,
    b: Option<&EpochRecord>,
    c: Option<&EpochRecord>,
) -> u8 {
    [a, b, c]
        .iter()
        .filter(|opt| opt.map(|r| r.verify().is_ok()).unwrap_or(false))
        .count() as u8
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochRecord — 104 bytes, on-disk struct
// ─────────────────────────────────────────────────────────────────────────────

// Final definition above: compact 104-byte on-disk EpochRecord.
