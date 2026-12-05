//! ids.rs — Strict newtypes for fundamental Exo-OS identifiers (#![no_std])
//!
//! Guarantees type separation to prevent confusion between PID, TID, BDF, and EndpointId.

/// Process identifier (PID)
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Pid(pub u32);

impl Pid {
    /// Idle PID / kernel idle init
    pub const IDLE: Self = Self(0);
    /// Error sentinel / invalid PID
    pub const INVALID: Self = Self(u32::MAX);

    /// Constructs a new `Pid`
    #[inline(always)]
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    /// Checks whether the PID is valid (different from 0 and u32::MAX)
    #[inline(always)]
    pub const fn is_valid(self) -> bool {
        self.0 != u32::MAX && self.0 != 0
    }

    /// Raw u32 value
    #[inline(always)]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

/// Thread identifier (TID)
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Tid(pub u32);

impl Tid {
    /// Invalid TID sentinel
    pub const INVALID: Self = Self(u32::MAX);

    /// Constructs a new `Tid`
    #[inline(always)]
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    /// Checks whether the TID is valid
    #[inline(always)]
    pub const fn is_valid(self) -> bool {
        self.0 != u32::MAX
    }

    /// Raw u32 value
    #[inline(always)]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

/// PCI Bus/Device/Function (BDF) address
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Bdf(pub u32);

impl Bdf {
    /// Constructs a new `Bdf` from bus, device, and function components
    #[inline(always)]
    pub const fn new(bus: u8, dev: u8, func: u8) -> Self {
        Self(((bus as u32) << 8) | (((dev & 0x1F) as u32) << 3) | ((func & 0x07) as u32))
    }

    /// PCI bus number
    #[inline(always)]
    pub const fn bus(self) -> u8 {
        ((self.0 >> 8) & 0xFF) as u8
    }

    /// PCI device number
    #[inline(always)]
    pub const fn device(self) -> u8 {
        ((self.0 >> 3) & 0x1F) as u8
    }

    /// PCI function number
    #[inline(always)]
    pub const fn function(self) -> u8 {
        (self.0 & 0x07) as u8
    }

    /// Raw encoded value
    #[inline(always)]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// IPC communication endpoint identifier (64-bit)
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct EndpointId(pub u64);

impl EndpointId {
    /// Invalid endpoint sentinel
    pub const INVALID: Self = Self(0);

    /// Constructs a new `EndpointId` from a raw u64 value
    #[inline(always)]
    pub const fn new(val: u64) -> Self {
        Self(val)
    }

    /// Constructs a canonical `EndpointId` composed of a PID and a channel
    #[inline(always)]
    pub const fn from_pid_channel(pid: u32, channel: u32) -> Self {
        Self(((pid as u64) << 32) | (channel as u64))
    }

    /// PID of the endpoint owner
    #[inline(always)]
    pub const fn pid(self) -> u32 {
        (self.0 >> 32) as u32
    }

    /// Associated service channel
    #[inline(always)]
    pub const fn channel(self) -> u32 {
        (self.0 & 0xFFFF_FFFF) as u32
    }

    /// Raw u64 value
    #[inline(always)]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}
