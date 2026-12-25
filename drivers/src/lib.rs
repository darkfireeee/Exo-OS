//! # exo_os_drivers — Universal Ring 3 Driver Framework for Exo-OS
//!
//! Compliant with TLA+ formal specifications:
//! - S24: PCI topology before IRQ (`SYS_PCI_SET_TOPOLOGY` before `SYS_IRQ_REGISTER`).
//! - S19/S20: Atomic BDF/MMIO uniqueness (`SYS_PCI_CLAIM`).
//! - S39/S40: Immutable IOMMU whitelist for DMA.
//! - S21-S23: 8-step `do_exit` teardown with link retraining.
//! - SRV-02: Pure #![no_std], integer arithmetic, no floating-point or SIMD.

#![no_std]
#![allow(dead_code)]

use exo_syscall_abi as syscall;

/// Hardware device matching criteria (in priority order)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceMatch {
    /// Exact Vendor ID / Device ID match (Priority 1)
    Exact { vendor: u16, device: u16 },
    /// PCI class and subclass match (Priority 2)
    ClassSub { class: u8, sub: u8 },
    /// PCI class-only match (Priority 3 - fallback)
    Class { class: u8 },
}

/// Result of probing a device
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeResult {
    /// Guaranteed optimal support
    Yes,
    /// Generic or degraded support
    Maybe,
    /// Unsupported device
    No,
}

/// Result of handling a hardware interrupt (IRQ)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqResult {
    /// Interrupt successfully handled by this driver
    Handled,
    /// Interrupt not intended for this driver (shared line)
    NotMine,
    /// Hardware or protocol error
    Error(DriverError),
}

/// Standard error codes for Exo-OS hardware drivers
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverError {
    DeviceNotFound,
    ClaimFailed(i64),
    MmioMapFailed(i64),
    IrqRegisterFailed(i64),
    DmaAllocFailed(i64),
    BusMasterFailed(i64),
    TopologyFailed(i64),
    HardwareTimeout,
    InvalidConfiguration,
    IoError(i64),
}

/// Hardware description discovered via PCI or static table
#[derive(Debug, Clone, Copy)]
pub struct DeviceInfo {
    pub vendor_id: u16,
    pub device_id: u16,
    pub class: u8,
    pub subclass: u8,
    pub bdf_raw: u32,
    pub bar0_phys: u64,
    pub bar0_size: u64,
    pub irq_line: u8,
}

/// MMIO region mapped into the driver's virtual address space
#[derive(Debug, Clone, Copy)]
pub struct MmioRegion {
    pub phys_addr: u64,
    pub virt_addr: *mut u8,
    pub size: usize,
}

impl MmioRegion {
    pub const fn empty() -> Self {
        Self {
            phys_addr: 0,
            virt_addr: core::ptr::null_mut(),
            size: 0,
        }
    }

    #[inline]
    pub unsafe fn read8(&self, offset: usize) -> u8 {
        if offset + 1 <= self.size && !self.virt_addr.is_null() {
            core::ptr::read_volatile(self.virt_addr.add(offset) as *const u8)
        } else {
            0
        }
    }

    #[inline]
    pub unsafe fn write8(&self, offset: usize, value: u8) {
        if offset + 1 <= self.size && !self.virt_addr.is_null() {
            core::ptr::write_volatile(self.virt_addr.add(offset) as *mut u8, value);
        }
    }

    #[inline]
    pub unsafe fn read16(&self, offset: usize) -> u16 {
        if offset + 2 <= self.size && !self.virt_addr.is_null() {
            core::ptr::read_volatile(self.virt_addr.add(offset) as *const u16)
        } else {
            0
        }
    }

    #[inline]
    pub unsafe fn write16(&self, offset: usize, value: u16) {
        if offset + 2 <= self.size && !self.virt_addr.is_null() {
            core::ptr::write_volatile(self.virt_addr.add(offset) as *mut u16, value);
        }
    }

    #[inline]
    pub unsafe fn read32(&self, offset: usize) -> u32 {
        if offset + 4 <= self.size && !self.virt_addr.is_null() {
            core::ptr::read_volatile(self.virt_addr.add(offset) as *const u32)
        } else {
            0
        }
    }

    #[inline]
    pub unsafe fn write32(&self, offset: usize, value: u32) {
        if offset + 4 <= self.size && !self.virt_addr.is_null() {
            core::ptr::write_volatile(self.virt_addr.add(offset) as *mut u32, value);
        }
    }
}

/// Handle for a registered interrupt line
#[derive(Debug, Clone, Copy)]
pub struct IrqHandle {
    pub irq_line: u8,
    pub reg_id: u64,
}

impl IrqHandle {
    pub const fn empty() -> Self {
        Self {
            irq_line: 0,
            reg_id: 0,
        }
    }

    /// Explicit interrupt acknowledgment compliant with IrqRouting.tla
    pub fn ack(&self, wave_gen: u64, handled: bool) -> Result<(), DriverError> {
        let result_raw = if handled { 0 } else { 1 };
        let rc = unsafe {
            syscall::syscall5(
                syscall::SYS_IRQ_ACK,
                self.irq_line as u64 + 32,
                self.reg_id,
                0,
                wave_gen,
                result_raw,
            )
        };
        if rc < 0 {
            Err(DriverError::IoError(rc))
        } else {
            Ok(())
        }
    }
}

/// Device handle containing all allocated resources
pub struct DeviceHandle {
    pub info: DeviceInfo,
    pub mmio: MmioRegion,
    pub irq: IrqHandle,
    pub pid: u64,
}

impl DeviceHandle {
    /// Lets the device reach memory. To be called once it is reset: the firmware may have left it at work,
    /// and the kernel stops a driver whose device goes where it may not.
    pub fn start_dma(&self) -> Result<(), DriverError> {
        // SAFETY: no pointer; about the device that this process has claimed.
        let rc = unsafe { syscall::syscall1(syscall::SYS_PCI_BUS_MASTER, 1) };
        if rc < 0 { Err(DriverError::BusMasterFailed(rc)) } else { Ok(()) }
    }

    /// Initializes and claims a PCI device while upholding TLA+ invariants. It reaches no memory before
    /// [`Self::start_dma`].
    pub fn claim_and_map(info: DeviceInfo) -> Result<Self, DriverError> {
        let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
        if pid <= 0 {
            return Err(DriverError::ClaimFailed(syscall::EACCES));
        }

        // 1. Atomic BDF / MMIO claim (TLA+ S19, S20)
        let claim = unsafe {
            syscall::syscall5(
                syscall::SYS_PCI_CLAIM,
                info.bar0_phys,
                info.bar0_size,
                pid as u64,
                info.bdf_raw as u64,
                1,
            )
        };
        if claim < 0 {
            return Err(DriverError::ClaimFailed(claim));
        }

        // 2. Map MMIO into user-space virtual memory
        let mapped = unsafe { syscall::syscall2(syscall::SYS_MMIO_MAP, info.bar0_phys, info.bar0_size) };
        if mapped < 0 {
            return Err(DriverError::MmioMapFailed(mapped));
        }

        // 3. TLA+ S24 invariant: Set topology before any IRQ registration
        let topo = unsafe {
            syscall::syscall3(
                syscall::SYS_PCI_SET_TOPOLOGY,
                info.bdf_raw as u64,
                0, // Direct root bridge
                1, // has_parent
            )
        };
        if topo < 0 {
            return Err(DriverError::TopologyFailed(topo));
        }

        Ok(Self {
            info,
            mmio: MmioRegion {
                phys_addr: info.bar0_phys,
                virt_addr: mapped as u64 as *mut u8,
                size: info.bar0_size as usize,
            },
            irq: IrqHandle::empty(),
            pid: pid as u64,
        })
    }

    /// Registers the interrupt handler for this device
    pub fn register_irq(&mut self, endpoint_id: u64) -> Result<(), DriverError> {
        if self.info.irq_line == 0 || self.info.irq_line == u8::MAX {
            return Err(DriverError::InvalidConfiguration);
        }
        let rc = unsafe {
            syscall::syscall6(
                syscall::SYS_IRQ_REGISTER,
                self.info.irq_line as u64 + 32,
                endpoint_id,
                0,
                1, // IOAPIC_LEVEL
                self.info.bdf_raw as u64,
                1,
            )
        };
        if rc < 0 {
            Err(DriverError::IrqRegisterFailed(rc))
        } else {
            self.irq = IrqHandle {
                irq_line: self.info.irq_line,
                reg_id: rc as u64,
                // A handler that has just been registered. Any other number is refused by the
                // kernel, and the line stays masked.
                };
            Ok(())
        }
    }
}

/// Universal trait for user-space (Ring 3) hardware drivers
pub trait ExoDriver: Send + Sync {
    /// Matching criteria supported by this driver
    fn supported_ids() -> &'static [DeviceMatch]
    where
        Self: Sized;

    /// Tests whether the device is supported
    fn probe(&self, info: &DeviceInfo) -> ProbeResult;

    /// Initializes and starts the driver on the device
    fn attach(&mut self, handle: DeviceHandle) -> Result<(), DriverError>;

    /// Hardware interrupt handling (MUST return in < 5ms)
    fn handle_irq(&mut self, irq: u8) -> IrqResult;

    /// Detaches and deallocates the device's resources
    fn detach(&mut self);

    /// Suspend / power management
    fn suspend(&mut self) -> Result<(), DriverError> {
        Ok(())
    }

    /// Resume from suspend
    fn resume(&mut self) -> Result<(), DriverError> {
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Specialized traits by device class
// ─────────────────────────────────────────────────────────────────────────────

/// Block storage device access error
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveError {
    IoError,
    Timeout,
    InvalidLba,
    OutOfBounds,
    WriteProtected,
    DeviceBusy,
    UnsupportedOperation,
}

/// Block access interface for storage devices (NVMe, AHCI, VirtIO-Blk)
pub trait BlockDevice: Send + Sync {
    fn read_blocks(&self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), DriveError>;
    fn write_blocks(&self, lba: u64, data: &[u8]) -> Result<(), DriveError>;
    fn block_count(&self) -> u64;
    fn block_size(&self) -> u32;
    fn flush(&self) -> Result<(), DriveError>;
}

/// Keyboard / mouse / touch input event
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub timestamp_ms: u64,
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

/// Keyboard LED status flags
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedFlags(pub u8);

impl LedFlags {
    pub const SCROLL_LOCK: Self = Self(1 << 0);
    pub const NUM_LOCK: Self = Self(1 << 1);
    pub const CAPS_LOCK: Self = Self(1 << 2);
}

/// Interface for input devices (PS/2, USB HID)
pub trait InputDevice: Send + Sync {
    fn poll_event(&self) -> Option<InputEvent>;
    fn set_led(&self, led: LedFlags);
}

/// Audio device errors
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioError {
    BufferFull,
    DeviceBusy,
    FormatUnsupported,
    HwError,
}

/// Interface for audio output devices (Intel HDA)
pub trait AudioDevice: Send + Sync {
    fn play_pcm(&self, data: &[i16], rate: u32, channels: u8) -> Result<(), AudioError>;
    fn stop(&self);
}

/// Low-level network errors
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    LinkDown,
    TxQueueFull,
    RxQueueEmpty,
    BufferTooSmall,
    IoError,
}

/// Generic interface for network interface controllers (NICs)
pub trait NetDevice: Send + Sync {
    fn send(&self, frame: &[u8]) -> Result<(), NetError>;
    fn recv(&self, buf: &mut [u8]) -> Result<usize, NetError>;
    fn mac_addr(&self) -> [u8; 6];
}

/// Hardware device classes for hotplug and routing
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceClass {
    Storage,
    Network,
    Display,
    Input,
    Audio,
    Bridge,
    Serial,
    Other(u8),
}

/// Device manager event (hotplug / unbind)
#[derive(Debug, Clone, Copy)]
pub enum DeviceEvent {
    Attached {
        device_id: u32,
        class: DeviceClass,
        info: DeviceInfo,
    },
    Detached {
        device_id: u32,
    },
}
