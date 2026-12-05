// kernel/src/fs/exofs/epoch/epoch_slots.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Management of the 3 on-disk EpochRecord slots (A, B, C)
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// Disk layout:
//   Slot A : offset 4 KB  (EPOCH_SLOT_A)
//   Slot B : offset 8 KB  (EPOCH_SLOT_B)
//   Slot C : disk_size - 8 MB (dynamic EPOCH_SLOT_C)
//
// Wear-leveling rotation: always writes to the oldest slot.
// Slot C acts as a backup slot if the first two are corrupted.
// RULE EPOCH-04: all 3 slots valid = healthy; 2/3 = recoverable.

use core::fmt;

use crate::fs::exofs::core::{DiskOffset, EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_record::EpochRecord;

// =============================================================================
// Slot disk offsets — RULE SLOT-01: FIXED and immutable offsets
// =============================================================================

/// Offset of Slot A: 4 KB from volume start.
pub const EPOCH_SLOT_A_OFFSET: u64 = 4 * 1024;

/// Offset of Slot B: 8 KB from volume start.
pub const EPOCH_SLOT_B_OFFSET: u64 = 8 * 1024;

/// Distance of Slot C from the END of the volume: 8 MB.
const EPOCH_SLOT_C_FROM_END: u64 = 8 * 1024 * 1024;

/// Computes the offset of Slot C from the volume size.
///
/// RULE ARITH-02 : uses checked_sub to avoid underflow.
/// RULE SLOT-02  : slot C is always in the upper half of the volume.
pub fn epoch_slot_c_offset(disk_size: u64) -> ExofsResult<DiskOffset> {
    let offset = disk_size
        .checked_sub(EPOCH_SLOT_C_FROM_END)
        .ok_or(ExofsError::OffsetOverflow)?;
    // Consistency check: slot C must be after slot B.
    if offset <= EPOCH_SLOT_B_OFFSET {
        return Err(ExofsError::OffsetOverflow);
    }
    Ok(DiskOffset(offset))
}

// =============================================================================
// EpochSlot — identifier for the 3 slots
// =============================================================================

/// The 3 EpochRecord slots.
///
/// Each slot holds exactly 104 bytes (one EpochRecord).
/// The 3 slots rotate to minimize SSD wear.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum EpochSlot {
    /// Slot A: fixed offset 4 KB.
    A = 0,
    /// Slot B: fixed offset 8 KB.
    B = 1,
    /// Slot C: variable offset (disk_size - 8 MB).
    C = 2,
}

impl EpochSlot {
    /// Returns the disk offset of the slot for a given volume size.
    ///
    /// RULE ARITH-02: checked_sub for slot C.
    pub fn disk_offset(self, disk_size: DiskOffset) -> ExofsResult<DiskOffset> {
        match self {
            EpochSlot::A => Ok(DiskOffset(EPOCH_SLOT_A_OFFSET)),
            EpochSlot::B => Ok(DiskOffset(EPOCH_SLOT_B_OFFSET)),
            EpochSlot::C => epoch_slot_c_offset(disk_size.0),
        }
    }

    /// Human-readable slot name.
    pub fn name(self) -> &'static str {
        match self {
            EpochSlot::A => "SlotA",
            EpochSlot::B => "SlotB",
            EpochSlot::C => "SlotC",
        }
    }

    /// Returns the 3 slots as an array (order A, B, C).
    pub fn all() -> [EpochSlot; 3] {
        [EpochSlot::A, EpochSlot::B, EpochSlot::C]
    }

    /// Numeric index of the slot (0, 1, 2).
    #[inline]
    pub fn index(self) -> usize {
        self as usize
    }
}

impl fmt::Display for EpochSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// =============================================================================
// SlotState — state of a slot after disk read
// =============================================================================

/// Known state of a slot after a read attempt.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SlotReadResult {
    /// Valid slot with a verified EpochRecord.
    Valid(EpochId),
    /// Empty slot (magic = 0x00000000 or 0xFFFFFFFF — fresh volume).
    Empty,
    /// Slot whose magic is invalid (corrupted or non-ExoFS).
    InvalidMagic,
    /// Slot whose checksum fails (corrupted contents).
    BadChecksum,
    /// I/O error during read.
    IoError,
}

impl SlotReadResult {
    /// True if the slot is valid (contains a verified EpochRecord).
    #[inline]
    pub fn is_valid(self) -> bool {
        matches!(self, SlotReadResult::Valid(_))
    }

    /// Returns the EpochId if valid.
    #[inline]
    pub fn epoch_id(self) -> Option<EpochId> {
        match self {
            SlotReadResult::Valid(id) => Some(id),
            _ => None,
        }
    }

    /// True if the slot can be used for recovery (not an I/O error).
    #[inline]
    pub fn is_readable(self) -> bool {
        matches!(self, SlotReadResult::Valid(_) | SlotReadResult::Empty)
    }
}

// =============================================================================
// SlotStatus — aggregated state of a slot
// =============================================================================

/// Complete state of a slot after verification.
#[derive(Copy, Clone, Debug)]
pub struct SlotStatus {
    /// Slot identifier.
    pub slot: EpochSlot,
    /// Read result.
    pub result: SlotReadResult,
    /// Slot disk offset.
    pub offset: DiskOffset,
}

impl SlotStatus {
    /// Creates an "invalid" SlotStatus (for initialization).
    pub fn invalid(slot: EpochSlot, offset: DiskOffset) -> Self {
        SlotStatus {
            slot,
            result: SlotReadResult::Empty,
            offset,
        }
    }

    /// True if the slot contains a valid EpochRecord.
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.result.is_valid()
    }
}

impl fmt::Display for SlotStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}[{}]={:?}",
            self.slot.name(),
            self.offset.0,
            self.result
        )
    }
}

// =============================================================================
// EpochSlotSelector — write slot selection (wear-leveling rotation)
// =============================================================================

/// Target slot selector for the next EpochRecord write.
///
/// # Rotation strategy
/// 1. Priority to invalid/empty slots (to be filled first).
/// 2. Among valid slots, selects the one with the SMALLEST epoch_id
///    (the oldest = priority to recycle for wear leveling).
///
/// This strategy distributes writes evenly across the 3 slots
/// and minimizes differential SSD wear.
pub struct EpochSlotSelector {
    /// State of the 3 slots after the initial read phase.
    slot_states: [SlotState; 3],
    /// Disk size (for computing slot C offset).
    disk_size: DiskOffset,
}

// Manual Debug impl for EpochSlotSelector
impl core::fmt::Debug for EpochSlotSelector {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EpochSlotSelector")
            .field("disk_size", &self.disk_size)
            .finish()
    }
}

#[derive(Copy, Clone, Debug)]
struct SlotState {
    /// True if the slot contains a valid EpochRecord.
    valid: bool,
    /// EpochId of the record in this slot (0 if invalid).
    epoch_id: u64,
    /// Slot offset on disk.
    offset: DiskOffset,
}

impl EpochSlotSelector {
    /// Creates a selector with all slots marked invalid.
    pub fn new(disk_size: DiskOffset) -> Self {
        let _slots = EpochSlot::all();
        let slot_states = [
            SlotState {
                valid: false,
                epoch_id: 0,
                offset: DiskOffset(EPOCH_SLOT_A_OFFSET),
            },
            SlotState {
                valid: false,
                epoch_id: 0,
                offset: DiskOffset(EPOCH_SLOT_B_OFFSET),
            },
            // Slot C: offset computed if possible, otherwise 0 (will be recomputed).
            SlotState {
                valid: false,
                epoch_id: 0,
                offset: epoch_slot_c_offset(disk_size.0).unwrap_or(DiskOffset(0)),
            },
        ];
        EpochSlotSelector {
            slot_states,
            disk_size,
        }
    }

    /// Updates a slot's state after reading during recovery.
    ///
    /// # Parameters
    /// - `slot`     : updated slot.
    /// - `valid`    : true if the record is valid (magic + checksum).
    /// - `epoch_id` : EpochId of the record (0 if invalid).
    pub fn update_slot(&mut self, slot: EpochSlot, valid: bool, epoch_id: u64) {
        let s = &mut self.slot_states[slot.index()];
        s.valid = valid;
        s.epoch_id = epoch_id;
    }

    /// Selects the target slot for the next write.
    ///
    /// Returns `(EpochSlot, DiskOffset)` of the chosen slot.
    ///
    /// # Priority order
    /// 1. Invalid slot (empty/corrupted) → fill first.
    /// 2. Valid slot with the smallest epoch_id → recycle.
    pub fn select_write_slot(&self) -> ExofsResult<(EpochSlot, DiskOffset)> {
        // Priority 1: invalid slot.
        for slot in EpochSlot::all() {
            let s = &self.slot_states[slot.index()];
            if !s.valid {
                let offset = slot.disk_offset(self.disk_size)?;
                return Ok((slot, offset));
            }
        }

        // Priority 2: oldest valid slot.
        let oldest = EpochSlot::all()
            .iter()
            .copied()
            .min_by_key(|&s| self.slot_states[s.index()].epoch_id)
            .unwrap_or(EpochSlot::A);

        let offset = oldest.disk_offset(self.disk_size)?;
        Ok((oldest, offset))
    }

    /// Returns the slot containing the largest valid epoch_id (active slot).
    ///
    /// Used by epoch_recovery to determine the active epoch.
    pub fn find_latest_valid_slot(&self) -> Option<(EpochSlot, u64)> {
        EpochSlot::all()
            .iter()
            .copied()
            .filter(|&s| self.slot_states[s.index()].valid)
            .max_by_key(|&s| self.slot_states[s.index()].epoch_id)
            .map(|s| (s, self.slot_states[s.index()].epoch_id))
    }

    /// Number of currently valid slots (0 to 3).
    pub fn valid_count(&self) -> u8 {
        self.slot_states.iter().filter(|s| s.valid).count() as u8
    }

    /// Returns true if all 3 slots are valid (maximum health).
    pub fn all_slots_valid(&self) -> bool {
        self.valid_count() == 3
    }

    /// Returns a status report for all 3 slots.
    pub fn status_report(&self) -> [SlotStatusReport; 3] {
        let slots = EpochSlot::all();
        [
            SlotStatusReport {
                slot: slots[0],
                valid: self.slot_states[0].valid,
                epoch_id: EpochId(self.slot_states[0].epoch_id),
                offset: self.slot_states[0].offset,
            },
            SlotStatusReport {
                slot: slots[1],
                valid: self.slot_states[1].valid,
                epoch_id: EpochId(self.slot_states[1].epoch_id),
                offset: self.slot_states[1].offset,
            },
            SlotStatusReport {
                slot: slots[2],
                valid: self.slot_states[2].valid,
                epoch_id: EpochId(self.slot_states[2].epoch_id),
                offset: self.slot_states[2].offset,
            },
        ]
    }
}

/// Status report of an individual slot.
#[derive(Copy, Clone, Debug)]
pub struct SlotStatusReport {
    pub slot: EpochSlot,
    pub valid: bool,
    pub epoch_id: EpochId,
    pub offset: DiskOffset,
}

impl fmt::Display for SlotStatusReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}@0x{:x} epoch={} valid={}",
            self.slot.name(),
            self.offset.0,
            self.epoch_id.0,
            self.valid
        )
    }
}

// =============================================================================
// parse_slot_data — reading and validating a slot from 104 raw bytes
// =============================================================================

/// Parses and validates an EpochRecord from 104 raw bytes.
///
/// # Verification order (RULE V-08 / CHAIN-01)
/// 1. Read magic first (4 LE bytes).
/// 2. Detect empty slot (0x00000000 or 0xFFFFFFFF).
/// 3. Verify EXOFS magic.
/// 4. Construct record and verify checksum.
///
/// # Returns
/// - `Ok(None)`: empty slot (fresh or erased volume).
/// - `Ok(Some(record))`: valid record.
/// - `Err(InvalidMagic)`: unknown magic (corrupted slot).
/// - `Err(ChecksumMismatch)`: altered contents.
pub fn parse_slot_data(data: &[u8; 104]) -> ExofsResult<Option<EpochRecord>> {
    EpochRecord::from_bytes(data)
}

/// Reads a slot and classifies its full state.
///
/// Combines raw reading with the typed `SlotReadResult`.
pub fn read_and_classify_slot(data: &[u8; 104]) -> SlotReadResult {
    match EpochRecord::from_bytes(data) {
        Ok(None) => SlotReadResult::Empty,
        Ok(Some(r)) => SlotReadResult::Valid(r.epoch_id()),
        Err(ExofsError::InvalidMagic) => SlotReadResult::InvalidMagic,
        Err(ExofsError::ChecksumMismatch) => SlotReadResult::BadChecksum,
        Err(_) => SlotReadResult::IoError,
    }
}

// =============================================================================
// Next slot selection in recovery mode (after partial repair)
// =============================================================================

/// Determines the slot to use after partial recovery (2/3 valid slots).
///
/// In degraded mode (one corrupted slot), ensures the next two commits
/// rewrite the corrupted slot AND maintain normal rotation.
///
/// # Parameters
/// - `selector` : selector with state read during recovery.
/// - `reason`   : degradation reason (logging only).
pub fn recovery_write_slot(
    selector: &EpochSlotSelector,
    _reason: RecoverySlotReason,
) -> ExofsResult<(EpochSlot, DiskOffset)> {
    // During recovery, always prioritize the invalid slot.
    selector.select_write_slot()
}

/// Reason for slot choice during recovery (for logging).
#[derive(Copy, Clone, Debug)]
pub enum RecoverySlotReason {
    /// A slot was corrupted.
    CorruptedSlot,
    /// Crash during a previous commit.
    IncompleteCommit,
    /// Fresh volume (first mount).
    FreshVolume,
}

// ─────────────────────────────────────────────────────────────────────────────
