//! disk.rs — Disk reading via BIOS INT 13h extensions (48-bit LBA).
//!
//! Used by the BIOS path to read the ELF kernel and configuration
//! from the first hard disk (drive 0x80 per BIOS convention).
//!
//! IMPORTANT: INT 13h is only available in real mode (16-bit).
//! This implementation assumes stage2.asm read the required sectors
//! into memory BEFORE switching to 64-bit long mode.
//!
//! In long mode, disk reading uses:
//!   - The data structures populated by stage2 in real mode
//!   - A static "disk_buffer" positioned in low memory (<0x100000)
//!     for BIOS DMA access (INT 13h EDD requires <0x10000 for the buffer)
//!
//! Exo-OS disk layout (simplified BIOS/GPT):
//!   Sector 0        : MBR (stage 1)
//!   Sectors 1-3     : GPT header + partition table
//!   Sectors 64-127  : Stage 2 (4KB max)
//!   Sectors 128-..  : exo-boot.cfg + kernel.elf (dedicated partition)



// ─── Constants ────────────────────────────────────────────────────────────────

/// Primary hard disk number per BIOS convention.
pub const BIOS_PRIMARY_DISK: u8 = 0x80;

/// Logical sector size (standard 512 bytes).
pub const SECTOR_SIZE: usize = 512;

/// Starting LBA sector number of the kernel partition.
/// Exo-OS convention: kernel partition starts at sector 2048 (1 MB offset).
pub const KERNEL_PARTITION_LBA_START: u64 = 2048;

/// Maximum kernel size in sectors (64 MB / 512 = 131072 sectors).
pub const KERNEL_MAX_SECTORS: usize = 131072;

// ─── BIOS INT 13h EDD Transfer Structures ───────────────────────────────────

/// Disk Address Packet (DAP) for INT 13h AX=4200h (Extended Read)
/// Each field must be in the exact order required by the BIOS EDD 3.0 spec.
///
/// MUST be in low memory (<64KB) for real-mode BIOS access.
/// In long mode, this structure is no longer used directly
/// (reads were already performed by stage2).
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct DiskAddressPacket {
    /// Packet size (0x10 for EDD 3.0).
    pub size:           u8,
    /// Reserved (always 0).
    pub reserved:       u8,
    /// Number of sectors to read (max 127 on some BIOSes).
    pub sector_count:   u16,
    /// Destination buffer segment offset.
    pub buffer_offset:  u16,
    /// Destination buffer segment (16-bit real-mode segment).
    pub buffer_segment: u16,
    /// 64-bit LBA sector number.
    pub lba_start:      u64,
}

impl DiskAddressPacket {
    /// Creates a DAP initialized with the read parameters.
    pub const fn new(lba: u64, count: u16, buf_phys: u32) -> Self {
        Self {
            size:           0x10,
            reserved:       0,
            sector_count:   count,
            buffer_offset:  (buf_phys & 0xFFFF) as u16,
            buffer_segment: ((buf_phys >> 4) & 0xFFFF) as u16,
            lba_start:      lba,
        }
    }
}

// ─── BiosDisk ─────────────────────────────────────────────────────────────────

/// BIOS disk abstraction.
///
/// NOTE: In 64-bit long mode (where this Rust code executes), BIOS
/// interrupts (INT 13h) are no longer directly available. This struct encapsulates
/// access to data preloaded into memory by stage2.asm.
pub struct BiosDisk {
    /// BIOS disk number (0x80 = hda, 0x81 = hdb, etc.)
    #[allow(dead_code)]
    drive_number: u8,
}

impl BiosDisk {
    /// Creates a handle to the primary disk (0x80).
    pub fn primary() -> Self {
        Self { drive_number: BIOS_PRIMARY_DISK }
    }

    /// Creates a handle to a specific disk.
    pub fn with_number(number: u8) -> Self {
        Self { drive_number: number }
    }

    /// Reads `sector_count` sectors starting at `lba_start` into `buf`.
    ///
    /// In post-stage2 long mode, this function reads from the "disk shadow buffer"
    /// populated by stage2.asm (see stage2.asm documentation for the memory layout).
    ///
    /// For large reads (kernel.elf), stage2 copied all kernel sectors
    /// into memory before switching to long mode.
    ///
    /// `buf` must have a size >= sector_count * SECTOR_SIZE.
    pub fn read_sectors(
        &mut self,
        lba_start:    u64,
        sector_count: usize,
        buf:          &mut [u8],
    ) -> Result<(), DiskError> {
        if buf.len() < sector_count * SECTOR_SIZE {
            return Err(DiskError::BufferTooSmall {
                needed: sector_count * SECTOR_SIZE,
                got:    buf.len(),
            });
        }
        if sector_count > KERNEL_MAX_SECTORS {
            return Err(DiskError::TooManySectors {
                requested: sector_count,
                max:       KERNEL_MAX_SECTORS,
            });
        }

        // In 64-bit long mode, reads from shadow memory populated by stage2.
        // stage2 mapped the sector contents at address:
        //   STAGE2_DISK_SHADOW_BASE + (lba - KERNEL_PARTITION_LBA_START) * SECTOR_SIZE
        self.read_from_shadow(lba_start, sector_count, buf)
    }

    /// Reads from the "disk shadow" — memory pre-populated by stage2.asm.
    ///
    /// stage2.asm copies the kernel sectors into memory BEFORE switching
    /// to long mode, as INT 13h is no longer usable afterward.
    fn read_from_shadow(
        &self,
        lba:          u64,
        sector_count: usize,
        buf:          &mut [u8],
    ) -> Result<(), DiskError> {
        /// Base of the disk shadow buffer. Must match the constant
        /// in stage2.asm (KERNEL_SHADOW_BASE). Stage2 copies sectors here.
        const STAGE2_DISK_SHADOW_BASE: u64 = 0x200000; // 2 MB — in high memory
        const SHADOW_MAX_BYTES: usize = 64 * 1024 * 1024; // 64 MB

        if lba < KERNEL_PARTITION_LBA_START {
            return Err(DiskError::LbaBeforeKernelPartition { lba });
        }

        let offset = (lba - KERNEL_PARTITION_LBA_START) as usize * SECTOR_SIZE;
        let byte_count = sector_count * SECTOR_SIZE;

        if offset + byte_count > SHADOW_MAX_BYTES {
            return Err(DiskError::ShadowOverflow {
                offset,
                count: byte_count,
                max:   SHADOW_MAX_BYTES,
            });
        }

        let src_ptr = (STAGE2_DISK_SHADOW_BASE as usize + offset) as *const u8;

        // SAFETY: The address shadow_base + offset is within the data region preloaded
        // by stage2.asm. The validity of this region depends on the contract with stage2.asm.
        unsafe {
            core::ptr::copy_nonoverlapping(src_ptr, buf.as_mut_ptr(), byte_count);
        }

        Ok(())
    }
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
pub enum DiskError {
    /// Destination buffer too small.
    BufferTooSmall { needed: usize, got: usize },
    /// Requested sector count exceeds the maximum.
    TooManySectors { requested: usize, max: usize },
    /// LBA is before the start of the kernel partition.
    LbaBeforeKernelPartition { lba: u64 },
    /// Disk shadow buffer overflow.
    ShadowOverflow { offset: usize, count: usize, max: usize },
    /// BIOS hardware error (INT 13h AH return code).
    HardwareError { ah_code: u8 },
}

impl core::fmt::Display for DiskError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BufferTooSmall { needed, got } =>
                write!(f, "Buffer trop petit pour lecture disque : {} < {} bytes", got, needed),
            Self::TooManySectors { requested, max } =>
                write!(f, "Trop de secteurs demandés : {} > {}", requested, max),
            Self::LbaBeforeKernelPartition { lba } =>
                write!(f, "LBA {} avant la partition kernel (début = {})", lba, KERNEL_PARTITION_LBA_START),
            Self::ShadowOverflow { offset, count, max } =>
                write!(f, "Débordement disk shadow : offset {} + {} > {} bytes", offset, count, max),
            Self::HardwareError { ah_code } =>
                write!(f, "Erreur hardware disque BIOS : AH=0x{:02X}", ah_code),
        }
    }
}

// ─── GPT/MBR Parsing (BIOS path, without allocator) ───────────────────────────
//
// The BIOS path has no heap: therefore we do NOT use `exo_partition::scan`
// (which accumulates `Vec`s), but instead the allocation-free **primitives**
// (`GptHeader::parse`, `GptPartitionEntry::parse`, `Mbr::parse`) — the exact
// same structures as the kernel and the UEFI path (single source exo-partition).
// stage2.asm loads LBA 0..33 (MBR + GPT) into GPT_SCRATCH_BASE before long mode.

/// Physical base of the GPT/MBR scratch filled by stage2.asm (LBA 0..33).
/// MUST match `GPT_SCRATCH_BASE` in stage2.asm.
#[cfg(feature = "bios-boot")]
pub const GPT_SCRATCH_BASE: usize = 0x0006_0000;

/// Number of sectors loaded into the scratch (MBR + GPT header + 32 entry sectors).
#[cfg(feature = "bios-boot")]
pub const GPT_SCRATCH_SECTORS: usize = 34;

/// ExoFS layout discovered on the BIOS boot disk.
#[cfg(feature = "bios-boot")]
#[derive(Clone, Copy, Debug, Default)]
pub struct BiosExofsLayout {
    /// True if a valid GPT (signature + header CRC + table CRC) was found.
    pub gpt_present: bool,
    /// Starting LBA of the ExoFS ROOT partition (if present in the GPT).
    pub exofs_root_lba: Option<u64>,
    /// Sector count of the ExoFS ROOT partition.
    pub exofs_root_sectors: u64,
}

/// Parses the partition table of the boot disk from the scratch loaded by
/// stage2.asm — **for real** (`EFI PART` signature + header CRC + table CRC
/// validated), **without allocation**. Returns the ExoFS ROOT partition if the disk
/// is GPT and contains it.
///
/// Used to **validate layout consistency**: the kernel/ExoFS ROOT partition must
/// start at the conventional LBA [`KERNEL_PARTITION_LBA_START`]. Non-fatal: a
/// non-GPT disk, missing signature, or invalid CRC simply returns
/// `gpt_present = false` (boot continues via the stage2 convention).
#[cfg(feature = "bios-boot")]
pub fn scan_partition_table_bios() -> BiosExofsLayout {
    use exo_partition::gpt::{GptHeader, GptPartitionEntry};
    use exo_partition::guid::PartitionType;
    use exo_partition::mbr::Mbr;

    let mut out = BiosExofsLayout::default();

    // SAFETY: scratch region populated by stage2.asm (LBA 0..33) before long mode.
    let scratch: &[u8] = unsafe {
        core::slice::from_raw_parts(
            GPT_SCRATCH_BASE as *const u8,
            GPT_SCRATCH_SECTORS * SECTOR_SIZE,
        )
    };

    // LBA 0: require a protective GPT MBR (type 0xEE) to parse the GPT.
    let mbr = match Mbr::parse(&scratch[0..SECTOR_SIZE]) {
        Ok(m) => m,
        Err(_) => return out,
    };
    if !mbr.is_protective_gpt() {
        return out;
    }

    // LBA 1: GPT header (signature + header CRC validated by parse()).
    let header = match GptHeader::parse(&scratch[SECTOR_SIZE..2 * SECTOR_SIZE]) {
        Ok(h) => h,
        Err(_) => return out,
    };

    // Entry table: starting at `partition_entry_lba` (typically LBA 2).
    let entry_size = header.sizeof_partition_entry as usize;
    let num = header.num_partition_entries as usize;
    if entry_size < 128 || num == 0 || num > 256 {
        return out;
    }
    let table_off = (header.partition_entry_lba as usize) * SECTOR_SIZE;
    let table_len = num.saturating_mul(entry_size);
    let table_end = table_off.saturating_add(table_len);
    if table_end > scratch.len() {
        return out; // table outside loaded scratch → cautious abort.
    }
    let table = &scratch[table_off..table_end];

    // REAL CRC validation of the table (integrity, not an optimistic checksum).
    if header.validate_table_crc(table).is_err() {
        return out;
    }
    out.gpt_present = true;

    // Locate the ExoFS ROOT partition by type GUID.
    let mut idx = 0usize;
    while idx < num {
        let off = idx * entry_size;
        if let Ok(e) = GptPartitionEntry::parse(&table[off..off + 128]) {
            if e.is_used() && e.type_guid.partition_type() == PartitionType::ExoFsRoot {
                out.exofs_root_lba = Some(e.start_lba);
                out.exofs_root_sectors = e.sectors();
                break;
            }
        }
        idx += 1;
    }
    out
}
