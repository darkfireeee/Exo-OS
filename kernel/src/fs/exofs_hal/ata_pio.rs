//! ATA PIO legacy IDE block adapter (primary channel master, port 0x1F0).
//!
//! Lives in `fs/exofs_hal/` so `fs/exofs/` remains free of direct x86_64 I/O
//! port code. All port operations go through `crate::arch::x86_64::{inb, inw, outb, outw}`.

extern crate alloc;

use crate::arch::x86_64::{inb, inw, outb, outw};
use crate::drivers::disk_io::{is_one_block, parts};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use alloc::sync::Arc;
use spin::Mutex;

const ATA_IO: u16 = 0x1F0;
const ATA_CTRL: u16 = 0x3F6;

const REG_DATA: u16 = 0;
const REG_SECCOUNT: u16 = 2;
const REG_LBA0: u16 = 3;
const REG_LBA1: u16 = 4;
const REG_LBA2: u16 = 5;
const REG_DRIVE: u16 = 6;
const REG_STATUS: u16 = 7;
const REG_CMD: u16 = 7;

const ST_BSY: u8 = 0x80;
const ST_DRQ: u8 = 0x08;
const ST_ERR: u8 = 0x01;
const ST_DF: u8 = 0x20;

const CMD_READ_PIO: u8 = 0x20;
const CMD_WRITE_PIO: u8 = 0x30;
const CMD_IDENTIFY: u8 = 0xEC;
const CMD_CACHE_FLUSH: u8 = 0xE7;

const EXOFS_BLOCK_SIZE: usize = 4096;
const ATA_SECTOR: usize = 512;
const SECTORS_PER_BLOCK: u64 = (EXOFS_BLOCK_SIZE / ATA_SECTOR) as u64;

const SPIN_TIMEOUT: u32 = 50_000_000;

#[inline(always)]
unsafe fn io_wait() {
    let mut i = 0;
    while i < 4 {
        let _ = inb(ATA_CTRL);
        i += 1;
    }
}

/// Returns the status once the disk is no longer busy, or 0xFF if it stays so.
unsafe fn wait_bsy_clear() -> u8 {
    let mut spins = 0u32;
    loop {
        let status = inb(ATA_IO + REG_STATUS);
        if status & ST_BSY == 0 {
            return status;
        }
        spins += 1;
        if spins > SPIN_TIMEOUT {
            return 0xFF;
        }
    }
}

unsafe fn wait_success() -> Result<(), ()> {
    if wait_bsy_clear() & (ST_BSY | ST_ERR | ST_DF) == 0 {
        Ok(())
    } else {
        Err(())
    }
}

unsafe fn wait_drq() -> Result<(), ()> {
    let mut spins = 0u32;
    loop {
        let st = inb(ATA_IO + REG_STATUS);
        if st & ST_BSY == 0 {
            if st & (ST_ERR | ST_DF) != 0 {
                return Err(());
            }
            if st & ST_DRQ != 0 {
                return Ok(());
            }
        }
        spins += 1;
        if spins > SPIN_TIMEOUT {
            return Err(());
        }
    }
}

unsafe fn ata_setup(lba: u32, count: u8, cmd: u8) {
    wait_bsy_clear();
    outb(ATA_IO + REG_DRIVE, 0xE0 | (((lba >> 24) & 0x0F) as u8));
    io_wait();
    outb(ATA_IO + REG_SECCOUNT, count);
    outb(ATA_IO + REG_LBA0, (lba & 0xFF) as u8);
    outb(ATA_IO + REG_LBA1, ((lba >> 8) & 0xFF) as u8);
    outb(ATA_IO + REG_LBA2, ((lba >> 16) & 0xFF) as u8);
    outb(ATA_IO + REG_CMD, cmd);
}

unsafe fn ata_read_sectors(lba: u32, count: u8, buf: &mut [u8]) -> Result<(), ()> {
    if buf.len() < (count as usize) * ATA_SECTOR {
        return Err(());
    }
    ata_setup(lba, count, CMD_READ_PIO);
    let mut off = 0usize;
    let mut s = 0u8;
    while s < count {
        wait_drq()?;
        // The processor carries each word itself: a long transfer is not one that is stuck.
        crate::exophoenix::stall_watch::still_working();
        let mut w = 0;
        while w < ATA_SECTOR / 2 {
            let word = inw(ATA_IO + REG_DATA);
            buf[off] = (word & 0xFF) as u8;
            buf[off + 1] = (word >> 8) as u8;
            off += 2;
            w += 1;
        }
        s += 1;
    }
    Ok(())
}

unsafe fn ata_write_sectors(lba: u32, count: u8, buf: &[u8]) -> Result<(), ()> {
    if buf.len() < (count as usize) * ATA_SECTOR {
        return Err(());
    }
    ata_setup(lba, count, CMD_WRITE_PIO);
    let mut off = 0usize;
    let mut s = 0u8;
    while s < count {
        wait_drq()?;
        // The processor carries each word itself: a long transfer is not one that is stuck.
        crate::exophoenix::stall_watch::still_working();
        let mut w = 0;
        while w < ATA_SECTOR / 2 {
            let word = (buf[off] as u16) | ((buf[off + 1] as u16) << 8);
            outw(ATA_IO + REG_DATA, word);
            off += 2;
            w += 1;
        }
        s += 1;
    }
    io_wait();
    wait_success()
}

unsafe fn ata_identify() -> u64 {
    // Nothing on the bus: every read gives 0xFF, which looks like a busy disk.
    if inb(ATA_IO + REG_STATUS) == 0xFF {
        return 0;
    }
    wait_bsy_clear();
    outb(ATA_IO + REG_DRIVE, 0xE0);
    io_wait();
    outb(ATA_IO + REG_SECCOUNT, 0);
    outb(ATA_IO + REG_LBA0, 0);
    outb(ATA_IO + REG_LBA1, 0);
    outb(ATA_IO + REG_LBA2, 0);
    outb(ATA_IO + REG_CMD, CMD_IDENTIFY);
    if inb(ATA_IO + REG_STATUS) == 0 {
        return 0;
    }
    if wait_drq().is_err() {
        return 0;
    }
    let mut id = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        id[i] = inw(ATA_IO + REG_DATA);
        i += 1;
    }
    (id[60] as u64) | ((id[61] as u64) << 16)
}

pub struct AtaPioDisk {
    total_sectors: u64,
    lock: Mutex<()>,
}

// SAFETY: all IDE port accesses are serialized by `lock`.
unsafe impl Send for AtaPioDisk {}
unsafe impl Sync for AtaPioDisk {}

const MOST_AT_ONCE: usize = 31;

impl AtaPioDisk {
    /// These commands have 28 bits for the first sector.
    fn sector_of(&self, lba: u64, bytes: usize) -> ExofsResult<u32> {
        let sector = lba.checked_mul(SECTORS_PER_BLOCK).filter(|sector| sector + (bytes / ATA_SECTOR) as u64 <= self.total_sectors.min(1 << 28));
        sector.map(|sector| sector as u32).ok_or(ExofsError::OffsetOverflow)
    }
}

impl BlockDevice for AtaPioDisk {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        is_one_block(buf)?;
        self.read_blocks(lba, buf)
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        is_one_block(buf)?;
        self.write_blocks(lba, buf)
    }

    // A command moves 255 sectors at most.
    fn read_blocks(&self, lba: u64, out: &mut [u8]) -> ExofsResult<()> {
        for (lba, part) in parts(lba, out.len(), MOST_AT_ONCE)? {
            let sector = self.sector_of(lba, part.len())?;
            let _g = self.lock.lock();
            // SAFETY: the lock gives the only access to the ports of the disk.
            unsafe { ata_read_sectors(sector, (part.len() / ATA_SECTOR) as u8, &mut out[part]) }.map_err(|_| ExofsError::IoError)?;
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, bytes: &[u8]) -> ExofsResult<()> {
        for (lba, part) in parts(lba, bytes.len(), MOST_AT_ONCE)? {
            let sector = self.sector_of(lba, part.len())?;
            let _g = self.lock.lock();
            // SAFETY: the lock gives the only access to the ports of the disk.
            unsafe { ata_write_sectors(sector, (part.len() / ATA_SECTOR) as u8, &bytes[part]) }.map_err(|_| ExofsError::IoError)?;
        }
        Ok(())
    }

    fn block_size(&self) -> u32 {
        EXOFS_BLOCK_SIZE as u32
    }

    fn total_blocks(&self) -> u64 {
        self.total_sectors / SECTORS_PER_BLOCK
    }

    fn flush(&self) -> ExofsResult<()> {
        let _g = self.lock.lock();
        // SAFETY: the lock gives the only access to the ports of the disk.
        unsafe {
            wait_bsy_clear();
            outb(ATA_IO + REG_DRIVE, 0xE0);
            io_wait();
            outb(ATA_IO + REG_CMD, CMD_CACHE_FLUSH);
            io_wait();
            wait_success()
        }
        .map_err(|_| ExofsError::IoError)
    }
}

/// Opens the legacy primary-master IDE disk (PIO), without registering it.
pub fn open() -> Option<Arc<dyn BlockDevice>> {
    // SAFETY: called once at boot, before anything else uses these ports.
    let sectors = unsafe { ata_identify() };
    (sectors >= SECTORS_PER_BLOCK).then(|| {
        Arc::new(AtaPioDisk { total_sectors: sectors, lock: Mutex::new(()) }) as Arc<dyn BlockDevice>
    })
}
