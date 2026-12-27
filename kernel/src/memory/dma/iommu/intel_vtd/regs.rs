//! Registers, bits and fault reasons of a remapping unit.

// ─────────────────────────────────────────────────────────────────────────────
// VT-d REGISTERS (offsets in DMAR MMIO)
// ─────────────────────────────────────────────────────────────────────────────

pub mod vtd_regs {
    /// Version register (32-bit).
    pub const VER: usize = 0x000;
    /// Capability register (64-bit).
    pub const CAP: usize = 0x008;
    /// Extended capability register (64-bit).
    pub const ECAP: usize = 0x010;
    /// Global command register (32-bit, WO).
    pub const GCMD: usize = 0x018;
    /// Global status register (32-bit, RO).
    pub const GSTS: usize = 0x01C;
    /// Root table address register (64-bit).
    pub const RTADDR: usize = 0x020;
    /// Context command register (64-bit).
    pub const CCMD: usize = 0x028;
    /// Fault status register (32-bit).
    pub const FSTS: usize = 0x034;
}

/// GCMD register bits (Intel VT-d Spec §10.4.4).
pub mod gcmd_bits {
    pub const TE: u32 = 1 << 31; // Translation Enable
    pub const SRTP: u32 = 1 << 30; // Set Root Table Pointer (one-shot)
    pub const WBF: u32 = 1 << 27; // Write Buffer Flush (one-shot)
    /// Preserves persistent GSTS status bits when writing GCMD (masks out one-shot bits).
    pub const GSTS_PRESERVE_MASK: u32 = 0x96FF_FFFF;
}

/// Hardware VT-d fault reason codes (Intel VT-d Spec Rev 3.4 Appendix A).
pub mod vtd_fault_reason {
    #[cfg(test)]
    pub const ROOT_ENTRY_NOT_PRESENT: u8 = 0x01;
    #[cfg(test)]
    pub const CONTEXT_ENTRY_NOT_PRESENT: u8 = 0x02;
    #[cfg(test)]
    pub const ADDR_OUT_OF_RANGE: u8 = 0x03;
    #[cfg(test)]
    pub const SLPT_WRITE_FAULT: u8 = 0x05;
    #[cfg(test)]
    pub const SLPT_READ_FAULT: u8 = 0x06;
    #[cfg(test)]
    pub const SLPT_RESERVED_BIT: u8 = 0x0C;
}

/// Reserved hardware VT-d Domain ID of passthrough devices. There are none: nothing gets it.
/// Translated `IommuDomainId(d)` domains map to `d + VTD_TRANSLATED_DID_OFFSET` (`>= 2`)
/// so translated domains never collide with Domain ID `0` or passthrough Domain ID `1`.
pub const VTD_PASSTHROUGH_DOMAIN_ID: u16 = 1;
pub const VTD_TRANSLATED_DID_OFFSET: u16 = 1;

/// Hardware DMAR fault record read directly from VT-d `FRCD_REG` (`CAP.FRO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VtdHardwareFault {
    pub unit_idx: u8,
    pub source_id: u16,
    pub reason: u8,
    pub is_read: bool,
    pub fault_addr: u64,
}
