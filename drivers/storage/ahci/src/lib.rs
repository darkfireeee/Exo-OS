#![no_std]
//! exo-ahci — Userspace AHCI / SATA (SATA HDD & SSD) driver for Exo-OS.
//!
//! **Real** driver compliant with Serial ATA AHCI 1.3.1. Exposes the same block
//! interface as `exo-virtio-blk` / `exo-nvme` (`read_block`/`write_block`/`flush`
//! on 4096-byte ExoFS blocks). The kernel provides DMA + MMIO via [`AhciHal`].
//!
//! ## Safety / anti-CVE
//! - **Synchronous** one-command-at-a-time I/O → no slot races.
//! - A **single** PRDT entry per transfer, bounded size (≤ 4 MiB, here 4 KiB).
//! - All hardware waits are **bounded** (anti-hang): command engine reset,
//!   BSY/DRQ, and CI.
//! - FIS/PRDT/Command-Header encoding isolated in [`structures`] and tested.
//! - Fail-closed `dma_alloc`.

#[cfg(test)]
extern crate alloc;

pub mod regs;
pub mod structures;

use structures::{CmdHeader, FisRegH2D, PrdtEntry, FIS_H2D_DWORDS};

pub const EXOFS_BLOCK_SIZE: usize = 4096;
const PAGE_SIZE: usize = 4096;
const CMD_LIST_BYTES: usize = 32 * 32; // 32 headers × 32 bytes
const CTBL_FIS_OFFSET: usize = 0x00;
const CTBL_PRDT_OFFSET: usize = 0x80;
const SPIN_LIMIT: u32 = 50_000_000;

#[derive(Clone, Copy, Debug)]
pub struct DmaRegion {
    pub phys: u64,
    pub virt: *mut u8,
    pub pages: usize,
}

/// Hardware primitives injected by the kernel (or a mock in tests).
pub trait AhciHal {
    fn dma_alloc(&self, pages: usize) -> Option<DmaRegion>;
    /// # Safety
    /// `region` must originate from `dma_alloc` and no longer be referenced.
    unsafe fn dma_dealloc(&self, region: DmaRegion);
    fn mmio_read32(&self, off: usize) -> u32;
    fn mmio_write32(&self, off: usize, val: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AhciError {
    DmaExhausted,
    NoSataDevice,
    PortTimeout,
    TaskFileError,
    InvalidBuffer,
    OutOfBounds,
    UnsupportedSectorSize(u32),
    PrdtBuild,
    IdentifyFailed,
}

pub struct AhciDevice<H: AhciHal> {
    hal: H,
    port: u32,
    clb: DmaRegion,   // command list (1 KiB used)
    fb: DmaRegion,    // received FIS (256 bytes used)
    ctbl: DmaRegion,  // command table (FIS + PRDT)
    data: DmaRegion,  // 1-page bounce buffer
    ncs: u32,         // number of command slots
    sector_size: u32, // bytes per logical sector (512 or 4096)
    capacity_sectors: u64,
}

impl<H: AhciHal> AhciDevice<H> {
    /// Initializes the HBA, detects the first SATA drive, configures it, and
    /// issues IDENTIFY DEVICE.
    pub fn new(hal: H) -> Result<Self, AhciError> {
        // 1. Enable AHCI mode.
        let ghc = hal.mmio_read32(regs::HBA_GHC);
        hal.mmio_write32(regs::HBA_GHC, ghc | regs::GHC_AE);

        let cap = hal.mmio_read32(regs::HBA_CAP);
        let ncs = regs::cap_ncs(cap);
        let pi = hal.mmio_read32(regs::HBA_PI);
        let np = regs::cap_np(cap);

        // 2. Find the first port with a SATA drive.
        let mut found: Option<u32> = None;
        let mut n = 0u32;
        while n < np.min(32) {
            if pi & (1 << n) != 0 {
                let ssts = hal.mmio_read32(regs::port_reg(n, regs::PORT_SSTS));
                if regs::ssts_device_ready(ssts) {
                    let sig = hal.mmio_read32(regs::port_reg(n, regs::PORT_SIG));
                    if sig == regs::SIG_SATA {
                        found = Some(n);
                        break;
                    }
                }
            }
            n += 1;
        }
        let port = found.ok_or(AhciError::NoSataDevice)?;

        // 3. Allocate the port's DMA regions.
        let clb = alloc_zeroed(&hal, 1)?;
        let fb = alloc_zeroed(&hal, 1)?;
        let ctbl = alloc_zeroed(&hal, 1)?;
        let data = alloc_zeroed(&hal, 1)?;

        let mut dev = Self {
            hal,
            port,
            clb,
            fb,
            ctbl,
            data,
            ncs,
            sector_size: 512,
            capacity_sectors: 0,
        };

        dev.rebase()?;
        dev.identify()?;
        Ok(dev)
    }

    /// Stops the command engine, programs CLB/FB, and restarts the engine.
    fn rebase(&mut self) -> Result<(), AhciError> {
        self.stop_cmd()?;

        // Command List Base (1 KiB aligned — guaranteed by page alignment).
        self.write_port(regs::PORT_CLB, self.clb.phys as u32);
        self.write_port(regs::PORT_CLBU, (self.clb.phys >> 32) as u32);
        // FIS Base (256-byte aligned).
        self.write_port(regs::PORT_FB, self.fb.phys as u32);
        self.write_port(regs::PORT_FBU, (self.fb.phys >> 32) as u32);

        // Clear SERR.
        self.write_port(regs::PORT_SERR, 0xFFFF_FFFF);

        self.start_cmd()?;
        Ok(())
    }

    fn stop_cmd(&self) -> Result<(), AhciError> {
        let mut cmd = self.read_port(regs::PORT_CMD);
        cmd &= !regs::CMD_ST;
        cmd &= !regs::CMD_FRE;
        self.write_port(regs::PORT_CMD, cmd);
        // Wait for CR and FR to clear (bounded).
        let mut spins = 0u32;
        loop {
            let c = self.read_port(regs::PORT_CMD);
            if c & (regs::CMD_CR | regs::CMD_FR) == 0 {
                return Ok(());
            }
            spins += 1;
            if spins >= SPIN_LIMIT {
                return Err(AhciError::PortTimeout);
            }
            core::hint::spin_loop();
        }
    }

    fn start_cmd(&self) -> Result<(), AhciError> {
        // Wait for CR=0 before (re)starting.
        let mut spins = 0u32;
        while self.read_port(regs::PORT_CMD) & regs::CMD_CR != 0 {
            spins += 1;
            if spins >= SPIN_LIMIT {
                return Err(AhciError::PortTimeout);
            }
            core::hint::spin_loop();
        }
        let mut cmd = self.read_port(regs::PORT_CMD);
        cmd |= regs::CMD_FRE;
        cmd |= regs::CMD_ST;
        self.write_port(regs::PORT_CMD, cmd);
        Ok(())
    }

    fn identify(&mut self) -> Result<(), AhciError> {
        let fis = FisRegH2D::identify();
        // IDENTIFY returns 512 bytes in the data buffer.
        self.issue_command(fis, false, 512)
            .map_err(|_| AhciError::IdentifyFailed)?;

        // SAFETY: data is a valid DMA page populated by IDENTIFY (512 bytes).
        let base = self.data.virt;
        let word = |w: usize| unsafe { read_u16(base, w * 2) };

        // Total LBA48 sectors: words 100-103.
        let total = (word(100) as u64)
            | ((word(101) as u64) << 16)
            | ((word(102) as u64) << 32)
            | ((word(103) as u64) << 48);

        // Logical sector size: word 106 bits 14 & 12.
        let w106 = word(106);
        let sector_size = if (w106 & (1 << 14)) != 0 && (w106 & (1 << 12)) != 0 {
            let words_per_sector = (word(117) as u32) | ((word(118) as u32) << 16);
            words_per_sector.saturating_mul(2)
        } else {
            512
        };
        let sector_size = if sector_size == 0 { 512 } else { sector_size };
        if EXOFS_BLOCK_SIZE % (sector_size as usize) != 0 {
            return Err(AhciError::UnsupportedSectorSize(sector_size));
        }
        self.sector_size = sector_size;
        self.capacity_sectors = total;
        Ok(())
    }

    /// Finds a free command slot (CI and SACT both 0).
    fn find_free_slot(&self) -> Option<u32> {
        let used = self.read_port(regs::PORT_CI) | self.read_port(regs::PORT_SACT);
        let mut slot = 0u32;
        while slot < self.ncs {
            if used & (1 << slot) == 0 {
                return Some(slot);
            }
            slot += 1;
        }
        None
    }

    /// Builds the command in a slot, issues it, and waits for completion.
    fn issue_command(
        &mut self,
        fis: FisRegH2D,
        write: bool,
        byte_count: usize,
    ) -> Result<(), AhciError> {
        let slot = self.find_free_slot().ok_or(AhciError::PortTimeout)?;

        // 1. PRDT: 0 entries for a data-less command (e.g. FLUSH), otherwise 1
        //    entry pointing to the data buffer.
        let prdtl: u16 = if byte_count == 0 { 0 } else { 1 };
        // SAFETY: ctbl is a DMA page; offsets are within the page.
        unsafe {
            // FIS in the command table.
            core::ptr::write_volatile(self.ctbl.virt.add(CTBL_FIS_OFFSET) as *mut FisRegH2D, fis);
            if prdtl == 1 {
                let prdt =
                    PrdtEntry::new(self.data.phys, byte_count, true).ok_or(AhciError::PrdtBuild)?;
                core::ptr::write_volatile(
                    self.ctbl.virt.add(CTBL_PRDT_OFFSET) as *mut PrdtEntry,
                    prdt,
                );
            }
        }

        // 2. Command header[slot]: CFL=5, W, PRDTL, CTBA=ctbl.
        let header = CmdHeader::new(FIS_H2D_DWORDS, write, prdtl, self.ctbl.phys);
        // SAFETY: clb is a DMA page; slot < 32.
        unsafe {
            core::ptr::write_volatile(
                (self.clb.virt as *mut CmdHeader).add(slot as usize),
                header,
            );
        }

        // 3. Clear port interrupts and wait for the device to be ready.
        self.write_port(regs::PORT_IS, 0xFFFF_FFFF);
        self.wait_not_busy()?;

        // 4. Issue the command.
        self.write_port(regs::PORT_CI, 1 << slot);

        // 5. Wait for completion (CI bit cleared) and check for errors.
        let mut spins = 0u32;
        loop {
            if self.read_port(regs::PORT_CI) & (1 << slot) == 0 {
                break;
            }
            if self.read_port(regs::PORT_IS) & regs::IS_TFES != 0 {
                return Err(AhciError::TaskFileError);
            }
            spins += 1;
            if spins >= SPIN_LIMIT {
                return Err(AhciError::PortTimeout);
            }
            core::hint::spin_loop();
        }
        if self.read_port(regs::PORT_IS) & regs::IS_TFES != 0 {
            return Err(AhciError::TaskFileError);
        }
        Ok(())
    }

    fn wait_not_busy(&self) -> Result<(), AhciError> {
        let mut spins = 0u32;
        while regs::tfd_busy(self.read_port(regs::PORT_TFD)) {
            spins += 1;
            if spins >= SPIN_LIMIT {
                return Err(AhciError::PortTimeout);
            }
            core::hint::spin_loop();
        }
        Ok(())
    }

    // ── Block interface ──────────────────────────────────────────────────────

    pub fn block_size(&self) -> u32 {
        EXOFS_BLOCK_SIZE as u32
    }

    fn sectors_per_block(&self) -> u64 {
        (EXOFS_BLOCK_SIZE as u64) / (self.sector_size as u64)
    }

    pub fn total_blocks(&self) -> u64 {
        let spb = self.sectors_per_block();
        if spb == 0 {
            0
        } else {
            self.capacity_sectors / spb
        }
    }

    fn block_to_lba(&self, block_id: u64) -> Result<(u64, u16), AhciError> {
        if block_id >= self.total_blocks() {
            return Err(AhciError::OutOfBounds);
        }
        let spb = self.sectors_per_block();
        let lba = block_id.checked_mul(spb).ok_or(AhciError::OutOfBounds)?;
        Ok((lba, spb as u16))
    }

    pub fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> Result<(), AhciError> {
        if buf.len() != EXOFS_BLOCK_SIZE {
            return Err(AhciError::InvalidBuffer);
        }
        let (lba, sectors) = self.block_to_lba(block_id)?;
        let fis = FisRegH2D::read_write(false, lba, sectors);
        self.issue_command(fis, false, EXOFS_BLOCK_SIZE)?;
        // SAFETY: data is a 4096-byte DMA page populated by the read.
        unsafe {
            core::ptr::copy_nonoverlapping(self.data.virt, buf.as_mut_ptr(), EXOFS_BLOCK_SIZE);
        }
        Ok(())
    }

    pub fn write_block(&mut self, block_id: u64, buf: &[u8]) -> Result<(), AhciError> {
        if buf.len() != EXOFS_BLOCK_SIZE {
            return Err(AhciError::InvalidBuffer);
        }
        let (lba, sectors) = self.block_to_lba(block_id)?;
        // SAFETY: data is a 4096-byte DMA page.
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), self.data.virt, EXOFS_BLOCK_SIZE);
        }
        let fis = FisRegH2D::read_write(true, lba, sectors);
        self.issue_command(fis, true, EXOFS_BLOCK_SIZE)
    }

    pub fn flush(&mut self) -> Result<(), AhciError> {
        let fis = FisRegH2D::flush();
        // FLUSH transfers no data → PRDTL=0 (byte_count=0).
        self.issue_command(fis, false, 0)
    }

    // ── Port register access ─────────────────────────────────────────────────

    #[inline]
    fn read_port(&self, reg: usize) -> u32 {
        self.hal.mmio_read32(regs::port_reg(self.port, reg))
    }
    #[inline]
    fn write_port(&self, reg: usize, val: u32) {
        self.hal.mmio_write32(regs::port_reg(self.port, reg), val);
    }
}

impl<H: AhciHal> Drop for AhciDevice<H> {
    fn drop(&mut self) {
        let _ = self.stop_cmd();
        // SAFETY: the regions originate from dma_alloc and are no longer in use.
        unsafe {
            self.hal.dma_dealloc(self.clb);
            self.hal.dma_dealloc(self.fb);
            self.hal.dma_dealloc(self.ctbl);
            self.hal.dma_dealloc(self.data);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

fn alloc_zeroed<H: AhciHal>(hal: &H, pages: usize) -> Result<DmaRegion, AhciError> {
    let region = hal.dma_alloc(pages).ok_or(AhciError::DmaExhausted)?;
    let _ = CMD_LIST_BYTES; // documents the command list size
    // SAFETY: dma_alloc guarantees pages*PAGE_SIZE valid bytes at virt.
    unsafe {
        core::ptr::write_bytes(region.virt, 0, pages * PAGE_SIZE);
    }
    Ok(region)
}

#[inline]
unsafe fn read_u16(base: *const u8, off: usize) -> u16 {
    let lo = core::ptr::read_volatile(base.add(off));
    let hi = core::ptr::read_volatile(base.add(off + 1));
    (lo as u16) | ((hi as u16) << 8)
}

// ─────────────────────────────────────────────────────────────────────────────
// Implementations for ExoUserspaceStorageHal
// ─────────────────────────────────────────────────────────────────────────────

impl AhciHal for exo_storage_common_hal::ExoUserspaceStorageHal {
    fn dma_alloc(&self, pages: usize) -> Option<DmaRegion> {
        let (phys, virt) = self.dma_alloc(pages)?;
        Some(DmaRegion { phys, virt, pages })
    }

    unsafe fn dma_dealloc(&self, region: DmaRegion) {
        self.dma_dealloc(region.phys, region.pages);
    }

    fn mmio_read32(&self, off: usize) -> u32 {
        self.mmio_read32(off)
    }

    fn mmio_write32(&self, off: usize, val: u32) {
        self.mmio_write32(off, val)
    }
}

impl exo_storage_common_hal::BlockDeviceOps for AhciDevice<exo_storage_common_hal::ExoUserspaceStorageHal> {
    fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), i64> {
        self.read_block(lba, buf).map_err(|_| -5)
    }

    fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), i64> {
        self.write_block(lba, buf).map_err(|_| -5)
    }

    fn flush(&mut self) -> Result<(), i64> {
        self.flush().map_err(|_| -5)
    }

    fn total_blocks(&self) -> u64 {
        self.total_blocks()
    }

    fn block_size(&self) -> u32 {
        self.block_size()
    }
}

#[cfg(test)]
mod tests;

