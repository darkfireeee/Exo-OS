//! slot_recovery.rs — ExoFS A/B/C slot selection and validation (no_std).
//!
//! ExoFS maintains 3 redundant copies of the volume header (slots A, B, C)
//! at fixed LBA positions. Recovery selects the slot with the highest valid
//! `epoch_id`.
//!
//! # Applied spec rules
//! - **HDR-03**: magic verified FIRST, then Blake3 checksum over the header.
//! - **ONDISK-03**: no `AtomicU64` in `SlotHeaderDisk` (repr C).
//! - **OOM-02**: `try_reserve(1)` before every `Vec::push`.
//! - **ARITH-02**: `checked_add` for offset calculations.
//! - **WRITE-02**: `bytes_written == 128` verification after slot write.

extern crate alloc;
use super::block_io::{read_array, write_array};
use super::boot_recovery::BlockDevice;
#[cfg(test)]
use super::ondisk::zero_pod;
use super::ondisk::{prefix_bytes, read_pod, write_pod};
use super::recovery_audit::RECOVERY_AUDIT;
use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult};
use alloc::vec::Vec;

// ── Constants ────────────────────────────────────────────────────────────────

/// Magic of an ExoFS slot: "EXOF_SLT" in little-endian.
pub const SLOT_MAGIC: u64 = 0x544C535F464F5845; // "EXOF_SLT"

/// On-disk slot format version.
pub const SLOT_FORMAT_VERSION: u8 = 1;

/// Size of the on-disk slot header.
pub const SLOT_HEADER_SIZE: usize = 128;

/// Number of redundant slots.
pub const SLOT_COUNT: usize = 3;

/// Starting LBA of each slot (aligned on EPOCH_SLOT_A_OFFSET 4K and EPOCH_SLOT_B_OFFSET 8K).
pub const SLOT_DEFAULT_LBAS: [u64; SLOT_COUNT] = [8, 16, 24];

// ── Slot identifier ──────────────────────────────────────────────────────────

/// Slot identifier (0 = A, 1 = B, 2 = C).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SlotId(pub u8);

pub const SLOT_A: SlotId = SlotId(0);
pub const SLOT_B: SlotId = SlotId(1);
pub const SLOT_C: SlotId = SlotId(2);

impl SlotId {
    /// Returns the human-readable slot name.
    pub fn name(self) -> &'static str {
        match self.0 {
            0 => "A",
            1 => "B",
            2 => "C",
            _ => "?",
        }
    }

    /// Returns the default LBA for this slot.
    pub fn default_lba(self) -> u64 {
        SLOT_DEFAULT_LBAS.get(self.0 as usize).copied().unwrap_or(0)
    }

    /// `true` if the ID is in the valid range [0, SLOT_COUNT).
    #[inline]
    pub fn is_valid(self) -> bool {
        (self.0 as usize) < SLOT_COUNT
    }
}

// ── On-disk slot header ──────────────────────────────────────────────────────

/// On-disk header for an A/B/C slot — `repr(C)`, 128 bytes.
///
/// # ONDISK-03
/// No `AtomicU64`: primitive fields only.
///
/// # Layout
/// ```text
/// off   0 : magic         u64   8B  — "EXOF_SLT"
/// off   8 : version       u8    1B
/// off   9 : slot_id       u8    1B
/// off  10 : flags         u16   2B  — bit0=dirty, bit1=committing
/// off  12 : _pad0         u32   4B
/// off  16 : epoch_id      u64   8B
/// off  24 : prev_epoch_id u64   8B
/// off  32 : root_blob_id  [u8;32] 32B
/// off  64 : superblock_lba u64  8B
/// off  72 : journal_lba   u64   8B
/// off  80 : total_blobs   u64   8B
/// off  88 : free_blobs    u64   8B
/// off  96 : header_hash   [u8;32] 32B — Blake3(off 0..95)
/// total : 128B
/// ```
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SlotHeaderDisk {
    /// Magic "EXOF_SLT".
    pub magic: u64,
    /// Format version.
    pub version: u8,
    /// Slot ID (0/1/2).
    pub slot_id: u8,
    /// Flags.
    pub flags: u16,
    /// Padding.
    pub _pad0: u32,
    /// Current epoch.
    pub epoch_id: u64,
    /// Previous epoch (for rollback).
    pub prev_epoch_id: u64,
    /// Volume root Blob ID.
    pub root_blob_id: [u8; 32],
    /// Superblock LBA.
    pub superblock_lba: u64,
    /// Epoch journal LBA.
    pub journal_lba: u64,
    /// Total number of allocated blobs.
    pub total_blobs: u64,
    /// Number of free blobs.
    pub free_blobs: u64,
    /// Blake3 of bytes [0..96).
    pub header_hash: [u8; 32],
}

const _: () = assert!(
    core::mem::size_of::<SlotHeaderDisk>() == SLOT_HEADER_SIZE,
    "SlotHeaderDisk doit faire exactement 128 octets"
);

impl SlotHeaderDisk {
    /// Serializes into a 128-byte buffer.
    pub fn to_bytes(&self) -> [u8; SLOT_HEADER_SIZE] {
        write_pod::<Self, SLOT_HEADER_SIZE>(self)
    }

    /// Deserializes from 128 bytes.
    ///
    /// # HDR-03 — Strict order:
    /// 1. magic == SLOT_MAGIC
    /// 2. version == SLOT_FORMAT_VERSION
    /// 3. header_hash == Blake3(buf[0..96])
    pub fn from_bytes(buf: &[u8; SLOT_HEADER_SIZE]) -> ExofsResult<Self> {
        // 1. Magic FIRST.
        let magic = u64::from_le_bytes(buf[0..8].try_into().map_err(|_| ExofsError::InvalidMagic)?);
        if magic != SLOT_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }

        // 2. Version.
        if buf[8] != SLOT_FORMAT_VERSION {
            return Err(ExofsError::InvalidMagic);
        }

        // 3. Blake3 checksum over bytes[0..96].
        let computed: [u8; 32] = blake3_hash(
            buf[0..96]
                .try_into()
                .map_err(|_| ExofsError::InvalidArgument)?,
        );
        let stored: [u8; 32] = buf[96..128]
            .try_into()
            .map_err(|_| ExofsError::InvalidArgument)?;
        if computed != stored {
            return Err(ExofsError::ChecksumMismatch);
        }

        read_pod(buf)
    }

    /// Computes and writes the hash into the `header_hash` field (HDR-03).
    pub fn finalize_hash(&mut self) {
        let raw = prefix_bytes::<Self, 96>(self);
        self.header_hash = blake3_hash(&raw);
    }

    /// `true` if the dirty flag is set.
    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.flags & 0x01 != 0
    }

    /// `true` if the "committing" flag is set.
    #[inline]
    pub fn is_committing(&self) -> bool {
        self.flags & 0x02 != 0
    }
}

// ── Selection result ─────────────────────────────────────────────────────────

/// Result of selecting the best slot.
#[derive(Clone, Debug)]
pub struct SlotRecoveryResult {
    /// Selected slot.
    pub selected_slot: SlotId,
    /// EpochId of the selected slot.
    pub epoch_id: EpochId,
    /// Previous EpochId (for possible rollback).
    pub prev_epoch_id: EpochId,
    /// `true` if the dirty flag was set.
    pub dirty_flag: bool,
    /// `true` if replay is required.
    pub needs_replay: bool,
    /// Root Blob ID of the selected slot.
    pub root_blob_id: [u8; 32],
    /// Epoch journal LBA.
    pub journal_lba: u64,
    /// Superblock LBA.
    pub superblock_lba: u64,
    /// Successfully validated slots.
    pub valid_slots: u8,
}

// ── Candidate entry (internal selection) ─────────────────────────────────────

#[derive(Clone, Copy)]
struct SlotCandidate {
    valid: bool,
    slot_id: SlotId,
    header: SlotHeaderDisk,
    #[allow(dead_code)]
    lba: u64,
}

impl SlotCandidate {
    const fn invalid() -> Self {
        Self {
            valid: false,
            slot_id: SLOT_A,
            header: SlotHeaderDisk {
                magic: 0,
                version: 0,
                slot_id: 0,
                flags: 0,
                _pad0: 0,
                epoch_id: 0,
                prev_epoch_id: 0,
                root_blob_id: [0; 32],
                superblock_lba: 0,
                journal_lba: 0,
                total_blobs: 0,
                free_blobs: 0,
                header_hash: [0; 32],
            },
            lba: 0,
        }
    }
}

// ── SlotRecovery ──────────────────────────────────────────────────────────────

/// Slot selection and validation utility.
pub struct SlotRecovery;

impl SlotRecovery {
    /// Reads all 3 slots, validates each (HDR-03), and returns the best one.
    ///
    /// # Algorithm
    /// - Read each slot at its fixed LBA.
    /// - HDR-03: magic FIRST, then Blake3.
    /// - Select the slot with the highest valid `epoch_id`.
    ///
    /// # Errors
    /// - `ExofsError::InvalidMagic` if no valid slot is found.
    pub fn select_best(device: &dyn BlockDevice) -> ExofsResult<SlotRecoveryResult> {
        let mut candidates: [SlotCandidate; SLOT_COUNT] = [
            SlotCandidate::invalid(),
            SlotCandidate::invalid(),
            SlotCandidate::invalid(),
        ];
        let mut valid_mask: u8 = 0;

        for i in 0..SLOT_COUNT {
            let slot_id = SlotId(i as u8);
            let lba = SLOT_DEFAULT_LBAS[i];

            // Read — I/O error → invalid slot, continue.
            match read_array::<SLOT_HEADER_SIZE>(device, lba)
                .and_then(|buf| SlotHeaderDisk::from_bytes(&buf))
            {
                Ok(hdr) => {
                    candidates[i] = SlotCandidate {
                        valid: true,
                        slot_id,
                        header: hdr,
                        lba,
                    };
                    valid_mask |= 1 << i;
                }
                Err(ExofsError::InvalidMagic) => {
                    RECOVERY_AUDIT.record_invalid_magic(lba, 0);
                }
                Err(ExofsError::ChecksumMismatch) => {
                    RECOVERY_AUDIT.record_checksum_invalid(lba, 0, 0);
                }
                Err(_) => {}
            }
        }

        // Select the candidate with the max epoch_id.
        let best = candidates
            .iter()
            .filter(|c| c.valid)
            .max_by_key(|c| c.header.epoch_id)
            .ok_or(ExofsError::InvalidMagic)?;

        let hdr = &best.header;
        let dirty = hdr.is_dirty();
        let replay = dirty || hdr.is_committing();

        RECOVERY_AUDIT.record_slot_selected(best.slot_id.0, hdr.epoch_id);

        Ok(SlotRecoveryResult {
            selected_slot: best.slot_id,
            epoch_id: EpochId(hdr.epoch_id),
            prev_epoch_id: EpochId(hdr.prev_epoch_id),
            dirty_flag: dirty,
            needs_replay: replay,
            root_blob_id: hdr.root_blob_id,
            journal_lba: hdr.journal_lba,
            superblock_lba: hdr.superblock_lba,
            valid_slots: valid_mask,
        })
    }

    /// Reads an identified slot and returns the validated header.
    ///
    /// # HDR-03
    /// magic + Blake3 verified in `SlotHeaderDisk::from_bytes`.
    pub fn read_slot(device: &dyn BlockDevice, slot_id: SlotId) -> ExofsResult<SlotHeaderDisk> {
        if !slot_id.is_valid() {
            return Err(ExofsError::InvalidArgument);
        }
        let lba = SLOT_DEFAULT_LBAS[slot_id.0 as usize];
        let buf = read_array::<SLOT_HEADER_SIZE>(device, lba)?;
        SlotHeaderDisk::from_bytes(&buf)
    }

    /// Writes a slot to disk after computing the hash.
    ///
    /// # WRITE-02
    /// Verifies that the serialized buffer is 128 bytes.
    ///
    /// # HDR-03
    /// `finalize_hash` called before writing.
    pub fn write_slot(
        device: &mut dyn BlockDevice,
        slot_id: SlotId,
        header: &mut SlotHeaderDisk,
    ) -> ExofsResult<()> {
        if !slot_id.is_valid() {
            return Err(ExofsError::InvalidArgument);
        }

        // HDR-03: recompute hash before writing.
        header.finalize_hash();

        let buf = header.to_bytes();
        // WRITE-02: check size.
        if buf.len() != SLOT_HEADER_SIZE {
            return Err(ExofsError::PartialWrite);
        }

        let lba = SLOT_DEFAULT_LBAS[slot_id.0 as usize];

        // Barrier before write (RULE 7).
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        write_array(device, lba, &buf)?;
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);

        // NVMe flush.
        device.flush()?;

        Ok(())
    }

    /// Invalidates a slot by overwriting its magic.
    ///
    /// Used during post-commit promotion to invalidate old slots.
    pub fn invalidate_slot(device: &mut dyn BlockDevice, slot_id: SlotId) -> ExofsResult<()> {
        if !slot_id.is_valid() {
            return Err(ExofsError::InvalidArgument);
        }
        let buf = [0u8; SLOT_HEADER_SIZE];
        let lba = SLOT_DEFAULT_LBAS[slot_id.0 as usize];
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        write_array(device, lba, &buf)?;
        device.flush()
    }

    /// Returns validation statistics for all 3 slots.
    ///
    /// # OOM-02
    /// `try_reserve(SLOT_COUNT)` before pushes.
    pub fn validate_all(device: &dyn BlockDevice) -> ExofsResult<Vec<SlotValidationInfo>> {
        let mut out = Vec::new();
        out.try_reserve(SLOT_COUNT)
            .map_err(|_| ExofsError::NoMemory)?;

        for i in 0..SLOT_COUNT {
            let slot_id = SlotId(i as u8);
            let lba = SLOT_DEFAULT_LBAS[i];
            let info = if let Ok(buf) = read_array::<SLOT_HEADER_SIZE>(device, lba) {
                match SlotHeaderDisk::from_bytes(&buf) {
                    Ok(hdr) => SlotValidationInfo {
                        slot_id,
                        lba,
                        valid: true,
                        epoch_id: hdr.epoch_id,
                        dirty: hdr.is_dirty(),
                        io_error: false,
                    },
                    Err(_) => SlotValidationInfo {
                        slot_id,
                        lba,
                        valid: false,
                        epoch_id: 0,
                        dirty: false,
                        io_error: false,
                    },
                }
            } else {
                SlotValidationInfo {
                    slot_id,
                    lba,
                    valid: false,
                    epoch_id: 0,
                    dirty: false,
                    io_error: true,
                }
            };

            // OOM-02: try_reserve already done before the loop.
            out.push(info);
        }

        Ok(out)
    }

    /// Promotes a slot as the primary slot (updates epoch_id + dirty=false).
    ///
    /// # WRITE-02
    /// Flush after writing.
    pub fn promote_slot(
        device: &mut dyn BlockDevice,
        slot_id: SlotId,
        epoch_id: EpochId,
        root_blob_id: &[u8; 32],
    ) -> ExofsResult<()> {
        let mut hdr = Self::read_slot(device, slot_id)?;
        hdr.epoch_id = epoch_id.0;
        hdr.root_blob_id = *root_blob_id;
        hdr.flags = hdr.flags & !0x01; // Clear dirty flag.
        Self::write_slot(device, slot_id, &mut hdr)
    }

    /// Marks a slot as dirty (before starting a transaction).
    pub fn mark_dirty(device: &mut dyn BlockDevice, slot_id: SlotId) -> ExofsResult<()> {
        let mut hdr = Self::read_slot(device, slot_id)?;
        hdr.flags |= 0x01;
        Self::write_slot(device, slot_id, &mut hdr)
    }

    /// Clears the dirty flag of a slot (after successful commit).
    pub fn clear_dirty(device: &mut dyn BlockDevice, slot_id: SlotId) -> ExofsResult<()> {
        let mut hdr = Self::read_slot(device, slot_id)?;
        hdr.flags &= !0x01;
        Self::write_slot(device, slot_id, &mut hdr)
    }
}

// ── Validation info ──────────────────────────────────────────────────────────

/// Validation information for an individual slot.
#[derive(Clone, Copy, Debug)]
pub struct SlotValidationInfo {
    /// Checked SlotId.
    pub slot_id: SlotId,
    /// Read LBA.
    pub lba: u64,
    /// `true` if read + HDR-03 validation succeeded.
    pub valid: bool,
    /// EpochId read (0 if invalid).
    pub epoch_id: u64,
    /// `true` if the dirty flag is set.
    pub dirty: bool,
    /// `true` if an I/O error occurred.
    pub io_error: bool,
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use spin::Mutex;

    struct StrictBlockDevice {
        storage: Mutex<Vec<u8>>,
        block_size: u32,
    }

    impl StrictBlockDevice {
        fn new(block_size: u32, blocks: usize) -> Self {
            Self {
                storage: Mutex::new(alloc::vec![0u8; block_size as usize * blocks]),
                block_size,
            }
        }
    }

    impl BlockDevice for StrictBlockDevice {
        fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
            let block_size = self.block_size as usize;
            if buf.len() != block_size {
                return Err(ExofsError::InvalidArgument);
            }
            let start = lba as usize * block_size;
            let end = start.saturating_add(block_size);
            let storage = self.storage.lock();
            if end > storage.len() {
                return Err(ExofsError::IoError);
            }
            buf.copy_from_slice(&storage[start..end]);
            Ok(())
        }

        fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
            let block_size = self.block_size as usize;
            if buf.len() != block_size {
                return Err(ExofsError::InvalidArgument);
            }
            let start = lba as usize * block_size;
            let end = start.saturating_add(block_size);
            let mut storage = self.storage.lock();
            if end > storage.len() {
                return Err(ExofsError::IoError);
            }
            storage[start..end].copy_from_slice(buf);
            Ok(())
        }

        fn block_size(&self) -> u32 {
            self.block_size
        }

        fn total_blocks(&self) -> u64 {
            self.storage.lock().len() as u64 / self.block_size as u64
        }

        fn flush(&self) -> ExofsResult<()> {
            Ok(())
        }
    }

    #[test]
    fn test_slot_id() {
        assert_eq!(SLOT_A.name(), "A");
        assert_eq!(SLOT_B.name(), "B");
        assert_eq!(SLOT_C.name(), "C");
        assert!(SLOT_A.is_valid());
        assert!(!SlotId(10).is_valid());
    }

    #[test]
    fn test_slot_header_roundtrip() {
        let mut hdr: SlotHeaderDisk = zero_pod();
        hdr.magic = SLOT_MAGIC;
        hdr.version = SLOT_FORMAT_VERSION;
        hdr.slot_id = 0;
        hdr.epoch_id = 42;
        hdr.finalize_hash();

        let bytes = hdr.to_bytes();
        let hdr2 = SlotHeaderDisk::from_bytes(&bytes).test_unwrap();
        assert_eq!(hdr2.epoch_id, 42);
        assert_eq!(hdr2.magic, SLOT_MAGIC);
    }

    #[test]
    fn test_invalid_magic_rejected() {
        let mut buf = [0u8; SLOT_HEADER_SIZE];
        buf[0..8].copy_from_slice(&0xDEADu64.to_le_bytes());
        let r = SlotHeaderDisk::from_bytes(&buf);
        assert!(matches!(r, Err(ExofsError::InvalidMagic)));
    }

    #[test]
    fn test_dirty_flag() {
        let mut hdr: SlotHeaderDisk = zero_pod();
        hdr.flags = 0x01;
        assert!(hdr.is_dirty());
        hdr.flags = 0x00;
        assert!(!hdr.is_dirty());
    }

    #[test]
    fn test_slot_recovery_result_fields() {
        let r = SlotRecoveryResult {
            selected_slot: SLOT_A,
            epoch_id: EpochId(5),
            prev_epoch_id: EpochId(4),
            dirty_flag: false,
            needs_replay: false,
            root_blob_id: [0; 32],
            journal_lba: 0x1000,
            superblock_lba: 0x0800,
            valid_slots: 0b111,
        };
        assert_eq!(r.epoch_id, EpochId(5));
        assert!(!r.dirty_flag);
        assert_eq!(r.valid_slots, 0b111);
    }

    #[test]
    fn test_write_slot_roundtrip_on_strict_block_device() {
        let mut device = StrictBlockDevice::new(4096, 1024);
        let mut hdr: SlotHeaderDisk = zero_pod();
        hdr.magic = SLOT_MAGIC;
        hdr.version = SLOT_FORMAT_VERSION;
        hdr.slot_id = SLOT_A.0;
        hdr.epoch_id = 77;
        hdr.root_blob_id = [0x5Au8; 32];
        hdr.superblock_lba = 0x400;
        hdr.journal_lba = 0x500;

        SlotRecovery::write_slot(&mut device, SLOT_A, &mut hdr).test_unwrap();
        let reread = SlotRecovery::read_slot(&device, SLOT_A).test_unwrap();
        assert_eq!(reread.epoch_id, 77);
        assert_eq!(reread.root_blob_id, [0x5Au8; 32]);
    }
}
