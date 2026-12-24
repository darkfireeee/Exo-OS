//! Ring 3 Intel High Definition Audio (HDA) driver for Exo-OS
//!
//! Intel HDA 1.0a specification / PCI Class 0x04, Subclass 0x03.
//! Manages HDA controller initialization, output stream setup (Stream 0),
//! and DMA playback of 44.1 kHz 16-bit stereo PCM buffers via BDL (Buffer Descriptor List).

use crate::synth;
use exo_os_drivers::{
    AudioDevice, AudioError, DeviceHandle, DeviceInfo, DeviceMatch, DriverError, ExoDriver,
    IrqResult, ProbeResult,
};
use exo_syscall_abi as syscall;

// ── Intel HDA General Registers ──────────────────────────────────────────────
pub const HDA_REG_GCAP: usize = 0x00; // Global Capabilities (u16)
pub const HDA_REG_VMIN: usize = 0x02; // Minor Version (u8)
pub const HDA_REG_VMAJ: usize = 0x03; // Major Version (u8)
pub const HDA_REG_GCTL: usize = 0x08; // Global Control (u32)
pub const HDA_REG_WAKEEN: usize = 0x0C; // Wake Enable (u16)
pub const HDA_REG_STATESTS: usize = 0x0E; // State Change Status (u16)
pub const HDA_REG_GSTS: usize = 0x10; // Global Status (u16)

// ── Global Control (GCTL) ────────────────────────────────────────────────────
pub const HDA_GCTL_CRST: u32 = 1 << 0; // Controller Reset (1 = operational, 0 = reset)

// ── Stream Descriptor (SDn) Registers ────────────────────────────────────────
pub const HDA_SD_CTL: usize = 0x00; // Control (u32/u8)
pub const HDA_SD_STS: usize = 0x03; // Status (u8)
pub const HDA_SD_LPIB: usize = 0x04; // Link Position in Buffer (u32)
pub const HDA_SD_CBL: usize = 0x08; // Cyclic Buffer Length (u32)
pub const HDA_SD_LVI: usize = 0x0C; // Last Valid Index (u16)
pub const HDA_SD_FIFOD: usize = 0x0E; // FIFO Size (u16)
pub const HDA_SD_FMT: usize = 0x12; // Format (u16)
pub const HDA_SD_BDPL: usize = 0x18; // BDL Pointer Lower (u32)
pub const HDA_SD_BDPU: usize = 0x1C; // BDL Pointer Upper (u32)
pub const HDA_SD_STRIDE: usize = 0x20;
pub const HDA_SD_STS_W1C_MASK: u8 = 0x1C; // BCIS (bit 2) | FIFOE (bit 3) | DESE (bit 4)

// ── Immediate Command (ICW / IRR / ICS) ──────────────────────────────────────
pub const HDA_REG_ICW: usize = 0x60; // Immediate Command Write (u32)
pub const HDA_REG_IRR: usize = 0x64; // Immediate Response Read (u32)
pub const HDA_REG_ICS: usize = 0x68; // Immediate Command Status (u16)
pub const HDA_ICS_ICB: u16 = 1 << 0; // Immediate Command Busy
pub const HDA_ICS_IRV: u16 = 1 << 1; // Immediate Result Valid

// SD_CTL bits
pub const HDA_SD_CTL_SRST: u32 = 1 << 0; // Stream Reset
pub const HDA_SD_CTL_RUN: u32 = 1 << 1; // Stream Run
pub const HDA_SD_CTL_IOCE: u32 = 1 << 2; // Interrupt on Completion Enable
pub const HDA_SD_CTL_FEIE: u32 = 1 << 3; // FIFO Error Interrupt Enable
pub const HDA_SD_CTL_DEIE: u32 = 1 << 4; // Descriptor Error Interrupt Enable

// PCM format: 44.1 kHz, 16-bit, 2 channels (Stereo):
// Bit 14: Base rate (1 = 44.1 kHz, 0 = 48.0 kHz) -> 1
// Bits 13..11: Mult (000 = x1)
// Bits 10..8: Div (000 = /1)
// Bits 6..4: Bits per sample (001 = 16 bits)
// Bits 3..0: Channels (0001 = 2 channels)
// 0x4000 | (1 << 4) | 1 = 0x4011
pub const HDA_FMT_44100_16BIT_STEREO: u16 = 0x4011;

const HDA_PCM_DMA_SIZE: usize = 32 * 4096; // 128 KiB
const HDA_BDL_DMA_SIZE: usize = 4096; // 4 KiB

/// Buffer Descriptor List (BDL) entry.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct HdaBdlEntry {
    pub addr_lo: u32,
    pub addr_hi: u32,
    pub length: u32,
    pub ioc: u32, // Bit 0 = Interrupt on Completion
}

pub struct HdaDriver {
    pub handle: Option<DeviceHandle>,
    pub num_iss: u8,
    pub num_oss: u8,
    pub out_sd_offset: usize,
    pub dma_buffer_phys: u64,
    pub dma_buffer_virt: *mut u8,
    pub dma_buffer_size: usize,
    pub bdl_phys: u64,
    pub bdl_virt: *mut HdaBdlEntry,
}

// SAFETY: `HdaDriver` is owned exclusively by the single-threaded `audio_server` event loop;
// raw DMA pointers remain valid for the driver's lifetime until `detach()` frees them.
unsafe impl Send for HdaDriver {}
// SAFETY: Shared references to `HdaDriver` are only used by the single-threaded `audio_server`.
unsafe impl Sync for HdaDriver {}

impl Default for HdaDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl HdaDriver {
    pub const fn new() -> Self {
        Self {
            handle: None,
            num_iss: 0,
            num_oss: 0,
            out_sd_offset: 0x80,
            dma_buffer_phys: 0,
            dma_buffer_virt: core::ptr::null_mut(),
            dma_buffer_size: 0,
            bdl_phys: 0,
            bdl_virt: core::ptr::null_mut(),
        }
    }

    fn free_dma_buffers(&mut self) {
        if self.dma_buffer_phys != 0 && self.dma_buffer_size > 0 {
            // SAFETY: stream has been stopped before deallocating owned DMA pages.
            unsafe {
                let _ = syscall::syscall2(
                    syscall::SYS_DMA_FREE,
                    self.dma_buffer_phys,
                    self.dma_buffer_size as u64,
                );
            }
            self.dma_buffer_phys = 0;
            self.dma_buffer_virt = core::ptr::null_mut();
            self.dma_buffer_size = 0;
        }
        if self.bdl_phys != 0 {
            // SAFETY: stream has been stopped before deallocating owned BDL DMA page.
            unsafe {
                let _ = syscall::syscall2(
                    syscall::SYS_DMA_FREE,
                    self.bdl_phys,
                    HDA_BDL_DMA_SIZE as u64,
                );
            }
            self.bdl_phys = 0;
            self.bdl_virt = core::ptr::null_mut();
        }
    }

    /// Resets the Intel HDA controller via `GCTL.CRST`.
    pub fn reset_controller(&mut self) -> Result<(), DriverError> {
        let Some(ref h) = self.handle else {
            return Err(DriverError::DeviceNotFound);
        };

        // SAFETY: `h.mmio` is a claimed, bounds-checked Intel HDA BAR0 MMIO mapping.
        unsafe {
            let gctl = h.mmio.read32(HDA_REG_GCTL);
            h.mmio.write32(HDA_REG_GCTL, gctl & !HDA_GCTL_CRST);

            let mut timeout = 10_000usize;
            while (h.mmio.read32(HDA_REG_GCTL) & HDA_GCTL_CRST) != 0 && timeout > 0 {
                core::hint::spin_loop();
                timeout -= 1;
            }
            if timeout == 0 {
                return Err(DriverError::HardwareTimeout);
            }

            h.mmio.write32(HDA_REG_GCTL, HDA_GCTL_CRST);
            timeout = 100_000usize;
            while (h.mmio.read32(HDA_REG_GCTL) & HDA_GCTL_CRST) == 0 && timeout > 0 {
                core::hint::spin_loop();
                timeout -= 1;
            }
            if timeout == 0 {
                return Err(DriverError::HardwareTimeout);
            }

            for _ in 0..10_000 {
                core::hint::spin_loop();
            }
        }

        h.start_dma()
    }

    /// Allocates DMA pages required for the PCM buffer and BDL table.
    pub fn setup_dma(&mut self) -> Result<(), DriverError> {
        let mut pcm_virt = 0u64;
        // SAFETY: `&mut pcm_virt` is a valid stack pointer for `SYS_DMA_ALLOC`.
        let pcm_dma = unsafe {
            syscall::syscall5(
                syscall::SYS_DMA_ALLOC,
                HDA_PCM_DMA_SIZE as u64,
                syscall::DMA_TO_DEVICE,
                &mut pcm_virt as *mut u64 as u64,
                0,
                0,
            )
        };
        if pcm_dma <= 0 || pcm_virt == 0 {
            return Err(DriverError::DmaAllocFailed(pcm_dma));
        }

        let mut bdl_virt = 0u64;
        // SAFETY: `&mut bdl_virt` is a valid stack pointer for `SYS_DMA_ALLOC`.
        let bdl_dma = unsafe {
            syscall::syscall5(
                syscall::SYS_DMA_ALLOC,
                HDA_BDL_DMA_SIZE as u64,
                syscall::DMA_TO_DEVICE,
                &mut bdl_virt as *mut u64 as u64,
                0,
                0,
            )
        };
        if bdl_dma <= 0 || bdl_virt == 0 {
            // SAFETY: frees the just-allocated PCM DMA region before returning error.
            unsafe {
                let _ = syscall::syscall2(
                    syscall::SYS_DMA_FREE,
                    pcm_dma as u64,
                    HDA_PCM_DMA_SIZE as u64,
                );
            }
            return Err(DriverError::DmaAllocFailed(bdl_dma));
        }

        self.dma_buffer_phys = pcm_dma as u64;
        self.dma_buffer_virt = pcm_virt as *mut u8;
        self.dma_buffer_size = HDA_PCM_DMA_SIZE;

        self.bdl_phys = bdl_dma as u64;
        self.bdl_virt = bdl_virt as *mut HdaBdlEntry;

        Ok(())
    }

    /// Sends a 32-bit verb to the codec via Immediate Command (`ICW`/`IRR`/`ICS`).
    pub fn send_verb(&self, verb: u32) -> Result<u32, DriverError> {
        let Some(ref h) = self.handle else {
            return Err(DriverError::DeviceNotFound);
        };

        // SAFETY: `h.mmio` is a claimed, bounds-checked Intel HDA BAR0 MMIO mapping.
        unsafe {
            let mut timeout = 20_000usize;
            while (h.mmio.read16(HDA_REG_ICS) & HDA_ICS_ICB) != 0 && timeout > 0 {
                core::hint::spin_loop();
                timeout -= 1;
            }
            if timeout == 0 {
                return Err(DriverError::HardwareTimeout);
            }

            // Clear previous IRV bit (W1C), write verb to ICW, trigger ICB = 1.
            h.mmio.write16(HDA_REG_ICS, HDA_ICS_IRV);
            h.mmio.write32(HDA_REG_ICW, verb);
            h.mmio.write16(HDA_REG_ICS, HDA_ICS_ICB);

            timeout = 50_000usize;
            while (h.mmio.read16(HDA_REG_ICS) & HDA_ICS_ICB) != 0 && timeout > 0 {
                core::hint::spin_loop();
                timeout -= 1;
            }
            if timeout == 0 {
                return Err(DriverError::HardwareTimeout);
            }

            Ok(h.mmio.read32(HDA_REG_IRR))
        }
    }

    /// Configures HDA codec nodes (DAC + Pin Out) to route the PCM stream.
    pub fn init_codecs(&mut self) -> Result<(), DriverError> {
        // Mandatory DAC 0x02 setup: Power D0, unmute 0 dB, stream tag 1, 44.1 kHz 16-bit stereo.
        self.send_verb(0x0027_0500)?;
        self.send_verb(0x0023_B07F)?;
        self.send_verb(0x0027_0610)?;
        self.send_verb(0x0022_0000 | (HDA_FMT_44100_16BIT_STEREO as u32))?;

        // Enable at least one output pin (0x03 Line Out on hda-duplex or 0x04 Speaker on hda-micro).
        let pin3_ok = self.send_verb(0x0037_0500).is_ok()
            && self.send_verb(0x0037_0740).is_ok()
            && self.send_verb(0x0033_B07F).is_ok();
        let pin4_ok = self.send_verb(0x0047_0500).is_ok()
            && self.send_verb(0x0047_0740).is_ok()
            && self.send_verb(0x0043_B07F).is_ok();

        if !pin3_ok && !pin4_ok {
            return Err(DriverError::HardwareTimeout);
        }
        Ok(())
    }
}

impl ExoDriver for HdaDriver {
    fn supported_ids() -> &'static [DeviceMatch] {
        static IDS: [DeviceMatch; 2] = [
            DeviceMatch::Exact {
                vendor: 0x8086,
                device: 0x2668,
            },
            DeviceMatch::ClassSub {
                class: 0x04,
                sub: 0x03,
            },
        ];
        &IDS
    }

    fn probe(&self, info: &DeviceInfo) -> ProbeResult {
        if info.class == 0x04 && info.subclass == 0x03 {
            ProbeResult::Yes
        } else {
            ProbeResult::No
        }
    }

    fn attach(&mut self, handle: DeviceHandle) -> Result<(), DriverError> {
        if handle.mmio.size < 0xA0 || handle.mmio.virt_addr.is_null() {
            return Err(DriverError::InvalidConfiguration);
        }
        self.handle = Some(handle);

        let (gcap, mmio_size) = {
            let Some(ref h) = self.handle else {
                return Err(DriverError::DeviceNotFound);
            };
            // SAFETY: `h.mmio` has been verified non-null and >= 0xA0 bytes.
            (unsafe { h.mmio.read16(HDA_REG_GCAP) }, h.mmio.size)
        };
        if gcap == 0xFFFF {
            self.handle = None;
            return Err(DriverError::InvalidConfiguration);
        }
        self.num_iss = ((gcap >> 8) & 0x0F) as u8;
        self.num_oss = ((gcap >> 12) & 0x0F) as u8;
        let out_sd_offset = 0x80usize + (self.num_iss as usize) * HDA_SD_STRIDE;
        if self.num_oss == 0 || out_sd_offset.saturating_add(HDA_SD_STRIDE) > mmio_size {
            self.handle = None;
            return Err(DriverError::InvalidConfiguration);
        }
        self.out_sd_offset = out_sd_offset;

        if let Err(err) = self
            .reset_controller()
            .and_then(|()| self.setup_dma())
            .and_then(|()| self.init_codecs())
        {
            self.stop();
            self.free_dma_buffers();
            self.handle = None;
            return Err(err);
        }

        Ok(())
    }

    fn handle_irq(&mut self, _irq: u8) -> IrqResult {
        IrqResult::Handled
    }

    fn detach(&mut self) {
        self.stop();
        self.free_dma_buffers();
        self.handle = None;
    }
}

impl AudioDevice for HdaDriver {
    fn play_pcm(&self, data: &[i16], rate: u32, channels: u8) -> Result<(), AudioError> {
        let Some(ref h) = self.handle else {
            return Err(AudioError::HwError);
        };
        if rate != synth::SAMPLE_RATE || channels != synth::CHANNELS {
            return Err(AudioError::FormatUnsupported);
        }
        if self.dma_buffer_virt.is_null() || self.bdl_virt.is_null() || self.dma_buffer_size < 8 {
            return Err(AudioError::HwError);
        }

        let Some(byte_len) = data.len().checked_mul(2) else {
            return Err(AudioError::FormatUnsupported);
        };
        // Align to 4-byte 16-bit stereo frames and require >= 2 frames so both BDL entries are non-empty.
        let copy_len = byte_len.min(self.dma_buffer_size) & !3;
        if copy_len < 8 {
            return Err(AudioError::FormatUnsupported);
        }

        let half = (copy_len / 2) & !3;
        let second_half = copy_len - half;
        if half == 0 || second_half == 0 {
            return Err(AudioError::FormatUnsupported);
        }

        // SAFETY: `h.mmio` bounds and DMA/BDL buffer capacities were validated in `attach()` and above.
        unsafe {
            let sd_base = self.out_sd_offset;
            h.mmio.write32(sd_base + HDA_SD_CTL, 0);
            let mut stop_wait = 10_000usize;
            while (h.mmio.read32(sd_base + HDA_SD_CTL) & HDA_SD_CTL_RUN) != 0 && stop_wait > 0 {
                core::hint::spin_loop();
                stop_wait -= 1;
            }
            h.mmio.write8(sd_base + HDA_SD_STS, HDA_SD_STS_W1C_MASK);

            core::ptr::copy_nonoverlapping(
                data.as_ptr() as *const u8,
                self.dma_buffer_virt,
                copy_len,
            );

            let bdl_entry0 = HdaBdlEntry {
                addr_lo: self.dma_buffer_phys as u32,
                addr_hi: (self.dma_buffer_phys >> 32) as u32,
                length: half as u32,
                ioc: 0,
            };
            let bdl_entry1 = HdaBdlEntry {
                addr_lo: (self.dma_buffer_phys + half as u64) as u32,
                addr_hi: ((self.dma_buffer_phys + half as u64) >> 32) as u32,
                length: second_half as u32,
                ioc: 1,
            };
            core::ptr::write(self.bdl_virt, bdl_entry0);
            core::ptr::write(self.bdl_virt.add(1), bdl_entry1);

            h.mmio.write32(sd_base + HDA_SD_BDPL, self.bdl_phys as u32);
            h.mmio
                .write32(sd_base + HDA_SD_BDPU, (self.bdl_phys >> 32) as u32);
            h.mmio.write32(sd_base + HDA_SD_CBL, copy_len as u32);
            h.mmio.write16(sd_base + HDA_SD_LVI, 1);
            h.mmio
                .write16(sd_base + HDA_SD_FMT, HDA_FMT_44100_16BIT_STEREO);

            let ctl = (1 << 20) | HDA_SD_CTL_RUN | HDA_SD_CTL_IOCE;
            h.mmio.write32(sd_base + HDA_SD_CTL, ctl);
        }

        Ok(())
    }

    fn stop(&self) {
        if let Some(ref h) = self.handle {
            // SAFETY: `h.mmio` is a claimed, bounds-checked Intel HDA BAR0 MMIO mapping.
            unsafe {
                let sd_base = self.out_sd_offset;
                h.mmio.write32(sd_base + HDA_SD_CTL, 0);
                h.mmio.write8(sd_base + HDA_SD_STS, HDA_SD_STS_W1C_MASK);
            }
        }
    }
}
