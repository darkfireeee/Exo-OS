//! The disk, by blocks of 4 KiB whatever its own are.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::format::{Bytes, BLOCK};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::syscall::object_store::maybe_yield_io;

pub(super) struct Disk {
    device: Arc<dyn BlockDevice>,
    /// How many of its blocks are one of ours.
    ratio: u64,
    blocks: u64,
}

/// Blocks in one request, before the others can go on.
const AT_ONCE: usize = 64;

impl Disk {
    pub fn new(device: Arc<dyn BlockDevice>) -> ExofsResult<Self> {
        let size = device.block_size() as usize;
        if size == 0 || !BLOCK.is_multiple_of(size) {
            return Err(ExofsError::InvalidSize);
        }
        let ratio = (BLOCK / size) as u64;
        let blocks = device.total_blocks() / ratio;
        Ok(Self { device, ratio, blocks })
    }

    pub fn blocks(&self) -> u64 {
        self.blocks
    }

    fn check(&self, block: u64, size: usize) -> ExofsResult<()> {
        let is_inside = size.is_multiple_of(BLOCK) && block.checked_add((size / BLOCK) as u64).is_some_and(|end| end <= self.blocks);
        if is_inside { Ok(()) } else { Err(ExofsError::OffsetOverflow) }
    }

    /// Reads whole blocks.
    pub fn read(&self, block: u64, out: &mut [u8]) -> ExofsResult<()> {
        self.check(block, out.len())?;
        for (i, part) in out.chunks_mut(AT_ONCE * BLOCK).enumerate() {
            self.device.read_blocks((block + (i * AT_ONCE) as u64) * self.ratio, part)?;
            maybe_yield_io();
        }
        Ok(())
    }

    pub fn read_one(&self, block: u64) -> ExofsResult<alloc::boxed::Box<Bytes>> {
        let mut out = alloc::boxed::Box::try_new([0; BLOCK]).map_err(|_| ExofsError::NoMemory)?;
        self.read(block, &mut out[..])?;
        Ok(out)
    }

    /// Writes whole blocks.
    pub fn write(&self, block: u64, bytes: &[u8]) -> ExofsResult<()> {
        self.check(block, bytes.len())?;
        for (i, part) in bytes.chunks(AT_ONCE * BLOCK).enumerate() {
            self.device.write_blocks((block + (i * AT_ONCE) as u64) * self.ratio, part)?;
            maybe_yield_io();
        }
        Ok(())
    }

    /// Returns once all that was written is there to stay.
    pub fn flush(&self) -> ExofsResult<()> {
        self.device.flush().map_err(|_| ExofsError::NvmeFlushFailed)
    }
}

/// Blocks to write, put together when they follow each other.
pub(super) struct Writer<'a> {
    disk: &'a Disk,
    start: u64,
    bytes: Vec<u8>,
}

impl<'a> Writer<'a> {
    pub fn new(disk: &'a Disk) -> Self {
        Self { disk, start: 0, bytes: Vec::new() }
    }

    pub fn write(&mut self, block: u64, bytes: &Bytes) -> ExofsResult<()> {
        if self.start + (self.bytes.len() / BLOCK) as u64 != block || self.bytes.len() == AT_ONCE * BLOCK {
            self.end()?;
            self.start = block;
        }
        self.bytes.try_reserve(BLOCK).map_err(|_| ExofsError::NoMemory)?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    /// Writes what is left.
    pub fn end(&mut self) -> ExofsResult<()> {
        if !self.bytes.is_empty() {
            self.disk.write(self.start, &self.bytes)?;
            self.bytes.clear();
        }
        Ok(())
    }
}
