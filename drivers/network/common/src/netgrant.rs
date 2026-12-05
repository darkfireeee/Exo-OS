//! netgrant.rs — ExoNet V5 NetGrant ABI and contracts
//!
//! Specification: docs/recast/EXONET_V5_NETGRANT_ABI_AND_MIGRATION.md
//! Provides bounded zero-copy structures for sharing DMA buffers
//! between network_server and hardware network drivers (e1000, virtio_net, loopback).


pub const NETGRANT_VERSION: u16 = 1;
pub const NETGRANT_SLOT_SIZE: usize = 2048;
pub const NETGRANT_MAX_SLOTS: usize = 256;

// NetGrant flags
pub const NETGRANT_F_READ: u32 = 1 << 0;
pub const NETGRANT_F_WRITE: u32 = 1 << 1;
pub const NETGRANT_F_DMA_LOCKED: u32 = 1 << 2;
pub const NETGRANT_F_TX: u32 = 1 << 3;
pub const NETGRANT_F_RX: u32 = 1 << 4;
pub const NETGRANT_F_COMPLETED: u32 = 1 << 5;
pub const NETGRANT_F_ERROR: u32 = 1 << 6;

/// Unique identifier for a NetGrant (combination of slot_id and generation)
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct NetGrantId(pub u32);

impl NetGrantId {
    pub const INVALID: Self = Self(u32::MAX);

    #[inline(always)]
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    #[inline(always)]
    pub const fn is_valid(self) -> bool {
        self.0 != u32::MAX
    }
}

/// NetGrant transfer descriptor (16 to 24 bytes in repr(C))
/// Exchanged in SPSC rings between network_server and network drivers.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NetGrantDesc {
    /// Slot index within the NetGrant region
    pub slot_id: u32,
    /// Generation number to prevent Use-After-Free / TOCTOU
    pub generation_id: u32,
    /// Effective payload offset within the slot
    pub offset: u16,
    /// Payload length in bytes (bounded by NETGRANT_SLOT_SIZE)
    pub len: u16,
    /// Status flags (NETGRANT_F_*)
    pub flags: u32,
    /// Reserved for 64-bit alignment and future extensions
    pub _reserved: u32,
}

impl NetGrantDesc {
    #[inline]
    pub const fn new(slot_id: u32, generation_id: u32, offset: u16, len: u16, flags: u32) -> Self {
        Self {
            slot_id,
            generation_id,
            offset,
            len,
            flags,
            _reserved: 0,
        }
    }

    /// Anti-TOCTOU bounds validation within a given slot
    #[inline]
    pub fn validate_bounds(&self, max_slot_size: usize) -> bool {
        let off = self.offset as usize;
        let l = self.len as usize;
        match off.checked_add(l) {
            Some(end) => end <= max_slot_size,
            None => false,
        }
    }

    #[inline]
    pub fn matches_generation(&self, expected_gen: u32) -> bool {
        self.generation_id == expected_gen
    }
}

/// Description of an individual slot within the pool
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NetGrantSlot {
    pub slot_id: u32,
    pub generation: u32,
    pub phys_addr: u64,
    pub virt_addr: u64,
    pub flags: u32,
}

impl NetGrantSlot {
    pub const fn empty(slot_id: u32) -> Self {
        Self {
            slot_id,
            generation: 1,
            phys_addr: 0,
            virt_addr: 0,
            flags: 0,
        }
    }
}

/// NetGrant pool memory region registered in the IOMMU
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NetGrantRegion {
    pub phys_base: u64,
    pub virt_base: u64,
    pub total_size: usize,
    pub slot_size: usize,
    pub num_slots: usize,
}

impl NetGrantRegion {
    pub const fn new(phys_base: u64, virt_base: u64, total_size: usize, slot_size: usize) -> Self {
        let num_slots = if slot_size > 0 { total_size / slot_size } else { 0 };
        Self {
            phys_base,
            virt_base,
            total_size,
            slot_size,
            num_slots,
        }
    }

    #[inline]
    pub fn slot_phys_addr(&self, slot_id: usize) -> Option<u64> {
        if slot_id < self.num_slots {
            let offset = (slot_id as u64).checked_mul(self.slot_size as u64)?;
            self.phys_base.checked_add(offset)
        } else {
            None
        }
    }

    #[inline]
    pub fn slot_virt_addr(&self, slot_id: usize) -> Option<u64> {
        if slot_id < self.num_slots {
            let offset = (slot_id as u64).checked_mul(self.slot_size as u64)?;
            self.virt_base.checked_add(offset)
        } else {
            None
        }
    }
}
