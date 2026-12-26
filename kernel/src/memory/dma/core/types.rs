// kernel/src/memory/dma/core/types.rs
//
// Fundamental DMA types — shared by all DMA sub-modules.
// LAYER 0 — zero external dependencies.

// ─────────────────────────────────────────────────────────────────────────────
// IDENTIFIERS
// ─────────────────────────────────────────────────────────────────────────────

/// Identifier of an IOMMU domain.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Debug)]
#[repr(transparent)]
pub struct IommuDomainId(pub u32);

// ─────────────────────────────────────────────────────────────────────────────
// DMA ADDRESS (IOVA)
// ─────────────────────────────────────────────────────────────────────────────

/// I/O virtual address (IOVA) as seen by device after IOMMU translation.
/// Distinct from `PhysAddr` (CPU view).
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Debug)]
#[repr(transparent)]
pub struct IovaAddr(pub u64);

impl IovaAddr {
    #[inline]
    pub const fn new(v: u64) -> Self {
        IovaAddr(v)
    }
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
    #[inline]
    pub const fn zero() -> Self {
        IovaAddr(0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// TRANSFER DIRECTION
// ─────────────────────────────────────────────────────────────────────────────

/// Direction of a DMA transfer.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum DmaDirection {
    /// RAM -> Device (device read, CPU write).
    ToDevice = 0,
    /// Device -> RAM (CPU read, device write).
    FromDevice = 1,
    /// Bidirectional.
    Bidirection = 2,
    /// No movement (memset, test).
    None = 3,
}

// ─────────────────────────────────────────────────────────────────────────────
// DMA MAPPING FLAGS
// ─────────────────────────────────────────────────────────────────────────────

/// Flags modifying DMA mapping behavior.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(transparent)]
pub struct DmaMapFlags(pub u32);

impl DmaMapFlags {
    pub const NONE: Self = DmaMapFlags(0);
    /// Mapping must be within first 16 MiB (legacy ISA DMA).
    pub const DMA16: Self = DmaMapFlags(1 << 0);
    /// Mapping must stay below 4 GiB (DMA32).
    pub const DMA32: Self = DmaMapFlags(1 << 1);
    /// Buffer is physically contiguous (no scatter-gather).
    #[cfg(test)]
    pub const CONTIGUOUS: Self = DmaMapFlags(1 << 2);
    /// Forced cache coherence (flush/invalidate around transfers).
    #[cfg(test)]
    pub const CACHE_SYNC: Self = DmaMapFlags(1 << 3);
    /// Do not insert into IOMMU table (raw passthrough).
    pub const BYPASS_IOMMU: Self = DmaMapFlags(1 << 4);
    /// Read-only for device.
    pub const READ_ONLY: Self = DmaMapFlags(1 << 6);
    /// Write-only for device.
    pub const WRITE_ONLY: Self = DmaMapFlags(1 << 7);

    #[inline]
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl core::ops::BitOr for DmaMapFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        DmaMapFlags(self.0 | rhs.0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DMA ERRORS
// ─────────────────────────────────────────────────────────────────────────────

/// Specific errors for DMA subsystem.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum DmaError {
    /// No DMA channel available.
    NoChannel = 0,
    /// Out of DMA memory.
    OutOfMemory = 1,
    /// Invalid parameters (size, alignment...).
    InvalidParams = 2,
    /// Transfer timeout.
    Timeout = 3,
    /// Hardware error (bus, parity...).
    HardwareError = 4,
    /// IOMMU error (mapping denied, page fault).
    IommuFault = 5,
    /// Channel not initialized.
    NotInitialized = 6,
    /// Transaction already submitted.
    AlreadySubmitted = 7,
    /// Transaction cancelled.
    Cancelled = 8,
    /// Buffer misaligned for required granularity.
    MisalignedBuffer = 9,
    /// Address not in required DMA zone.
    WrongZone = 10,
    /// Operation not supported by this channel.
    NotSupported = 11,
}
