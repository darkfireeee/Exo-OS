//! SATA disk (AHCI) for the root volume: one command at a time, no interrupt.
//!
//! Follows Serial ATA AHCI 1.3.1. Everything read from the controller and from the disk is
//! taken as hostile: sizes are checked, waits are bounded, and a read that moved fewer bytes
//! than asked is an error, not old memory.

use crate::drivers::disk_io::{is_one_block, parts, wait_until, Buffer, DiskHal, DmaPage, BLOCK, MS};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use spin::Mutex;

const GHC: usize = 0x04;
const PORTS_IMPLEMENTED: usize = 0x0C;
const CAP2: usize = 0x24;
const BOHC: usize = 0x28;
const GHC_AHCI: u32 = 1 << 31;
const GHC_INTERRUPTS: u32 = 1 << 1;

const fn port_base(port: u32) -> usize {
    0x100 + port as usize * 0x80
}

/// Smallest register window: the first port.
pub const MIN_WINDOW: usize = port_base(1);

const CLB: usize = 0x00;
const FB: usize = 0x08;
const IS: usize = 0x10;
const IE: usize = 0x14;
const CMD: usize = 0x18;
const TFD: usize = 0x20;
const SIG: usize = 0x24;
const SSTS: usize = 0x28;
const SCTL: usize = 0x2C;
const SERR: usize = 0x30;
const CI: usize = 0x38;

const CMD_START: u32 = 1;
const CMD_SPIN_UP: u32 = 1 << 1;
const CMD_POWER: u32 = 1 << 2;
const CMD_FIS: u32 = 1 << 4;
const CMD_FIS_RUNNING: u32 = 1 << 14;
const CMD_RUNNING: u32 = 1 << 15;
/// Task file, host bus and interface errors.
const IS_ERRORS: u32 = 1 << 30 | 1 << 29 | 1 << 28 | 1 << 27;
const TFD_BUSY: u32 = 0x80 | 0x08;
const TFD_ERROR: u32 = 0x01 | 0x20;
const LINK_UP: u32 = 3;
const SIGNATURE_ATAPI: u32 = 0xEB14_0101;

const ATA_READ: u8 = 0x25;
const ATA_WRITE: u8 = 0x35;
const ATA_FLUSH: u8 = 0xEA;
const ATA_IDENTIFY: u8 = 0xEC;

/// Offset of the data descriptor in the command table.
const DESCRIPTOR: usize = 0x80;

/// Below the 10 s after which ExoPhoenix takes the kernel for stuck, retry included.
const IO_LIMIT: u64 = 6000 * MS;
const RETRY_LIMIT: u64 = 2000 * MS;
/// A hard disk may have to start its motor.
const SPIN_UP_LIMIT: u64 = 15_000 * MS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AhciError {
    NoMemory,
    /// Not a disk, or one with sectors or addresses this adapter does not know.
    Unsupported,
    Timeout,
    /// The disk refused the command, or the link failed.
    Refused,
    /// Fewer bytes than asked.
    Short,
}

/// Prepares the controller. Returns the ports that have something plugged in.
pub fn start_controller<H: DiskHal>(hal: &H) -> Vec<u32> {
    const HANDOFF_SUPPORTED: u32 = 1;
    const OWNED_BY_BIOS: u32 = 1;
    const OWNED_BY_SYSTEM: u32 = 1 << 1;
    if hal.read32(CAP2) & HANDOFF_SUPPORTED != 0 {
        hal.write32(BOHC, hal.read32(BOHC) | OWNED_BY_SYSTEM);
        wait_until(hal, 2000 * MS, || hal.read32(BOHC) & OWNED_BY_BIOS == 0);
    }
    hal.write32(GHC, hal.read32(GHC) & !GHC_INTERRUPTS | GHC_AHCI);

    let implemented = hal.read32(PORTS_IMPLEMENTED);
    let ports: Vec<u32> =
        (0..32).filter(|&p| implemented >> p & 1 != 0 && port_base(p + 1) <= hal.window()).collect();
    // What the firmware has left at work.
    if ports.iter().filter(|&&port| !stop_port(hal, port)).count() == 0 {
        hal.start_dma();
    }
    for &port in &ports {
        let command = port_base(port) + CMD;
        hal.write32(command, hal.read32(command) | CMD_SPIN_UP | CMD_POWER);
    }
    let linked = |port: u32| hal.read32(port_base(port) + SSTS) & 0xF == LINK_UP;
    // The specification gives a link 10 ms to come up.
    wait_until(hal, 100 * MS, || ports.iter().all(|&p| linked(p)));
    ports.into_iter().filter(|&p| linked(p)).collect()
}

fn stop_port<H: DiskHal>(hal: &H, port: u32) -> bool {
    let command = port_base(port) + CMD;
    hal.write32(command, hal.read32(command) & !CMD_START);
    let stopped = wait_until(hal, 500 * MS, || hal.read32(command) & CMD_RUNNING == 0);
    hal.write32(command, hal.read32(command) & !CMD_FIS);
    stopped && wait_until(hal, 500 * MS, || hal.read32(command) & CMD_FIS_RUNNING == 0)
}

pub struct Ahci<H: DiskHal> {
    hal: H,
    port: u32,
    commands: DmaPage,
    received: DmaPage,
    table: DmaPage,
    data: Buffer,
    /// log2 of the sectors in a block.
    sector_shift: u32,
    blocks: u64,
    /// A command was given up: until the port starts again, the disk may still use `data`.
    is_stuck: bool,
}

impl<H: DiskHal> Ahci<H> {
    /// `port` comes from [`start_controller`].
    pub fn open(hal: H, port: u32) -> Result<Self, AhciError> {
        let page = || hal.dma_page().ok_or(AhciError::NoMemory);
        let (commands, received, table) = (page()?, page()?, page()?);
        let data = Buffer::new(&hal).ok_or(AhciError::NoMemory)?;
        let mut disk = Self { port, commands, received, table, data, sector_shift: 0, blocks: 0, is_stuck: false, hal };
        if let Err(error) = disk.restart(SPIN_UP_LIMIT).and_then(|()| disk.identify()) {
            disk.stop();
            return Err(error);
        }
        Ok(disk)
    }

    fn read(&self, register: usize) -> u32 {
        self.hal.read32(port_base(self.port) + register)
    }

    fn write(&self, register: usize, value: u32) {
        self.hal.write32(port_base(self.port) + register, value);
    }

    /// Stops the port: it no longer writes to memory.
    pub fn stop(&self) -> bool {
        stop_port(&self.hal, self.port)
    }

    /// Starts the port again from nothing.
    fn restart(&mut self, limit: u64) -> Result<(), AhciError> {
        let stopped = self.stop();
        if !stopped || self.read(TFD) & TFD_BUSY != 0 {
            // Reset of the link, held for 1 ms.
            self.write(SCTL, 0x301);
            wait_until(&self.hal, MS, || false);
            self.write(SCTL, 0x300);
            if !wait_until(&self.hal, 1000 * MS, || self.read(SSTS) & 0xF == LINK_UP) {
                return Err(AhciError::Timeout);
            }
        }
        self.write(IE, 0);
        for (register, page) in [(CLB, &self.commands), (FB, &self.received)] {
            self.write(register, page.phys() as u32);
            self.write(register + 4, (page.phys() >> 32) as u32);
        }
        self.write(SERR, u32::MAX);
        self.write(IS, u32::MAX);
        self.write(CMD, self.read(CMD) | CMD_FIS);
        if !wait_until(&self.hal, limit, || self.read(TFD) & TFD_BUSY == 0) {
            return Err(AhciError::Timeout);
        }
        self.write(CMD, self.read(CMD) | CMD_START);
        self.is_stuck = false;
        Ok(())
    }

    fn identify(&mut self) -> Result<(), AhciError> {
        if self.read(SIG) == SIGNATURE_ATAPI {
            return Err(AhciError::Unsupported);
        }
        self.data.first().clear();
        self.run(ATA_IDENTIFY, 0, 0, 512, IO_LIMIT)?;
        let word = |i: usize| self.data.first().read32(i / 2 * 4) >> (i % 2 * 16) & 0xFFFF;
        let (not_ata, address_48) = (word(0) >> 15 != 0, word(83) >> 14 == 1 && word(83) >> 10 & 1 != 0);
        // Bits 15:14 = 01 mark a valid word.
        let bytes = match word(106) {
            w if w >> 14 == 1 && w >> 12 & 1 != 0 => u64::from(word(117) | word(118) << 16) * 2,
            _ => 512,
        };
        if not_ata || !address_48 || !matches!(bytes, 512 | 1024 | 2048 | 4096) {
            return Err(AhciError::Unsupported);
        }
        self.sector_shift = 12 - bytes.trailing_zeros();
        let sectors = self.data.first().read64(200) & 0xFFFF_FFFF_FFFF;
        self.blocks = sectors >> self.sector_shift;
        Ok(())
    }

    /// Sends one command and waits for its end. `bytes` is what it must move.
    fn run(&mut self, command: u8, sector: u64, sectors: u32, bytes: u32, limit: u64) -> Result<(), AhciError> {
        const FIS_TO_DEVICE: u32 = 0x27 | 1 << 15;
        const LBA_MODE: u32 = 1 << 30;
        const FIS_WORDS: u32 = 5;
        const WRITE: u32 = 1 << 6;
        let fis = [
            FIS_TO_DEVICE | u32::from(command) << 16,
            sector as u32 & 0xFF_FFFF | LBA_MODE,
            (sector >> 24) as u32 & 0xFF_FFFF,
            sectors,
            0,
        ];
        for (i, word) in fis.iter().enumerate() {
            self.table.write32(i * 4, *word);
        }
        // One descriptor for each page.
        let descriptors = bytes.div_ceil(BLOCK as u32);
        for (i, page) in self.data.pages(descriptors as usize).iter().enumerate() {
            let at = DESCRIPTOR + i * 16;
            self.table.write64(at, page.phys());
            self.table.write32(at + 8, 0);
            self.table.write32(at + 12, (bytes - i as u32 * BLOCK as u32).min(BLOCK as u32) - 1);
        }
        let write = if command == ATA_WRITE { WRITE } else { 0 };
        self.commands.write32(0, FIS_WORDS | write | descriptors << 16);
        self.commands.write32(4, 0);
        self.commands.write64(8, self.table.phys());
        fence(Ordering::SeqCst);

        self.write(IS, u32::MAX);
        self.write(CI, 1);
        let ended = wait_until(&self.hal, limit, || self.read(CI) & 1 == 0 || self.read(IS) & IS_ERRORS != 0);
        fence(Ordering::Acquire);
        if !ended {
            return Err(AhciError::Timeout);
        }
        if self.read(IS) & IS_ERRORS != 0 || self.read(TFD) & TFD_ERROR != 0 {
            return Err(AhciError::Refused);
        }
        if command == ATA_READ && self.commands.read32(4) != bytes {
            return Err(AhciError::Short);
        }
        Ok(())
    }

    /// Runs an I/O command on `count` blocks, with the bytes of a write. After an error, the port is started again and
    /// the command is tried once more.
    fn io(&mut self, command: u8, block: u64, count: usize, content: Option<&[u8]>) -> ExofsResult<()> {
        let is_inside = block < self.blocks && count as u64 <= self.blocks - block && (1..=self.data.blocks()).contains(&count);
        if command != ATA_FLUSH && !is_inside {
            return Err(ExofsError::OffsetOverflow);
        }
        let (sector, sectors, bytes) = match command {
            ATA_FLUSH => (0, 0, 0),
            _ => (block << self.sector_shift, (count as u32) << self.sector_shift, (count * BLOCK) as u32),
        };
        for limit in [IO_LIMIT, RETRY_LIMIT] {
            // The time of the first try has been spent by the call that has found it stuck.
            if self.is_stuck && (limit == IO_LIMIT || self.restart(RETRY_LIMIT).is_err()) {
                continue;
            }
            // Only now: the disk no longer reads or writes this page for an older command.
            if let Some(content) = content {
                self.data.copy_from(content);
            }
            if self.run(command, sector, sectors, bytes, limit).is_ok() {
                return Ok(());
            }
            self.is_stuck = true;
        }
        Err(ExofsError::IoError)
    }
}

pub struct AhciDisk<H: DiskHal>(pub Mutex<Ahci<H>>);

impl<H: DiskHal> BlockDevice for AhciDisk<H> {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        is_one_block(buf)?;
        self.read_blocks(lba, buf)
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        is_one_block(buf)?;
        self.write_blocks(lba, buf)
    }

    fn read_blocks(&self, lba: u64, out: &mut [u8]) -> ExofsResult<()> {
        let mut disk = self.0.lock();
        for (lba, part) in parts(lba, out.len(), disk.data.blocks())? {
            disk.io(ATA_READ, lba, part.len() / BLOCK, None)?;
            disk.data.copy_to(&mut out[part]);
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, bytes: &[u8]) -> ExofsResult<()> {
        let mut disk = self.0.lock();
        parts(lba, bytes.len(), disk.data.blocks())?.try_for_each(|(lba, part)| disk.io(ATA_WRITE, lba, part.len() / BLOCK, Some(&bytes[part])))
    }

    fn block_size(&self) -> u32 {
        BLOCK as u32
    }

    fn total_blocks(&self) -> u64 {
        self.0.lock().blocks
    }

    fn flush(&self) -> ExofsResult<()> {
        self.0.lock().io(ATA_FLUSH, 0, 0, None)
    }
}
