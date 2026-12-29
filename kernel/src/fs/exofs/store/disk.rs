//! The disk, by blocks of 4 KiB whatever its own are.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::format::{Bytes, BLOCK};
use crate::arch::x86_64::smp::kernel_lock;
use crate::exophoenix::stall_watch;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::syscall::task_lock;

static MOVED: AtomicU64 = AtomicU64::new(0);

/// Changes as long as the disk is being read or written: tells slow from stuck.
pub fn progress() -> u64 {
    MOVED.load(Ordering::Relaxed)
}

/// Called between two requests to the disk. A task that has a `TaskLock`, to save what has changed or to
/// find a file, lets the others go on: this is what these locks are for, and those who want one sleep. The other
/// transfers of a system call may be in the middle of something that nobody else should see: they only let the
/// interrupts in.
pub fn pause() {
    use crate::scheduler::core::switch;
    MOVED.fetch_add(1, Ordering::Relaxed);
    // No interrupt handler uses a `TaskLock`.
    let harmless = task_lock::held_by_current_task();
    if harmless != 0 {
        switch::make_room(harmless);
    } else {
        switch::maybe_yield_kthread();
        switch::let_interrupts_in(harmless);
    }
}

/// Runs one request. The others go on while this processor waits for the disk, where they may ([`pause`]).
fn request<T>(run: impl FnOnce() -> T) -> T {
    let run = || stall_watch::waiting_for_a_device(run);
    if task_lock::held_by_current_task() != 0 && task_lock::may_wait() { kernel_lock::with_others(run) } else { run() }
}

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
            request(|| self.device.read_blocks((block + (i * AT_ONCE) as u64) * self.ratio, part))?;
            pause();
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
            request(|| self.device.write_blocks((block + (i * AT_ONCE) as u64) * self.ratio, part))?;
            pause();
        }
        Ok(())
    }

    /// Returns once all that was written is there to stay.
    pub fn flush(&self) -> ExofsResult<()> {
        request(|| self.device.flush()).map_err(|_| ExofsError::NvmeFlushFailed)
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
