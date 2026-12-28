//! Multiboot2 in-memory ramdisk block adapter for ExoFS (Live ISO fallback).
//!
//! Lives in `fs/exofs_hal/` so `fs/exofs/` does not depend directly on
//! `crate::arch::x86_64::boot::multiboot2`.

extern crate alloc;

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::memory::core::{phys_to_virt, PhysAddr};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

pub struct RamdiskBlockDevice {
    base_virt: *mut u8,
    size_bytes: usize,
    block_size: u32,
    lock: Mutex<()>,
}

// SAFETY: write access to the ramdisk buffer is serialized by `lock`; concurrent
// reads only touch isolated boot-module memory.
unsafe impl Send for RamdiskBlockDevice {}
unsafe impl Sync for RamdiskBlockDevice {}

impl RamdiskBlockDevice {
    fn check(&self, lba: u64, bytes: usize) -> ExofsResult<()> {
        let end = usize::try_from(lba).ok().and_then(|lba| lba.checked_mul(self.block_size as usize)?.checked_add(bytes));
        if end.is_some_and(|end| end <= self.size_bytes) { Ok(()) } else { Err(ExofsError::OffsetOverflow) }
    }
}

impl BlockDevice for RamdiskBlockDevice {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        let block_size = self.block_size as usize;
        let offset = (lba as usize)
            .checked_mul(block_size)
            .ok_or(ExofsError::IoError)?;
        if offset >= self.size_bytes {
            return Err(ExofsError::IoError);
        }
        let to_copy = buf.len().min(self.size_bytes - offset);
        unsafe {
            core::ptr::copy_nonoverlapping(self.base_virt.add(offset), buf.as_mut_ptr(), to_copy);
        }
        if to_copy < buf.len() {
            buf[to_copy..].fill(0);
        }
        Ok(())
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        let block_size = self.block_size as usize;
        let offset = (lba as usize)
            .checked_mul(block_size)
            .ok_or(ExofsError::IoError)?;
        if offset >= self.size_bytes {
            return Err(ExofsError::IoError);
        }
        let to_copy = buf.len().min(self.size_bytes - offset);
        let _g = self.lock.lock();
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), self.base_virt.add(offset), to_copy);
        }
        Ok(())
    }

    // The whole request must be inside: a part of it would pass for zeros.
    fn read_blocks(&self, lba: u64, out: &mut [u8]) -> ExofsResult<()> {
        self.check(lba, out.len())?;
        self.read_block(lba, out)
    }

    fn write_blocks(&self, lba: u64, bytes: &[u8]) -> ExofsResult<()> {
        self.check(lba, bytes.len())?;
        self.write_block(lba, bytes)
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn total_blocks(&self) -> u64 {
        (self.size_bytes / self.block_size as usize) as u64
    }

    fn flush(&self) -> ExofsResult<()> {
        Ok(())
    }
}

static RAMDISK_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Initializes the ramdisk from the Multiboot2 rootfs module and registers it as `GLOBAL_DISK`.
pub fn init_global_disk_ramdisk() -> bool {
    if RAMDISK_REGISTERED.swap(true, Ordering::AcqRel) {
        return false;
    }
    let Some((start_phys, end_phys)) =
        crate::arch::x86_64::boot::multiboot2::get_multiboot2_module()
    else {
        return false;
    };
    if end_phys <= start_phys {
        return false;
    }
    let size_bytes = (end_phys - start_phys) as usize;
    if size_bytes < 512 {
        return false;
    }

    let virt_addr = phys_to_virt(PhysAddr::new(start_phys));
    let base_virt = virt_addr.as_u64() as *mut u8;

    let dev = Arc::new(RamdiskBlockDevice {
        base_virt,
        size_bytes,
        block_size: 4096,
        lock: Mutex::new(()),
    });

    super::virtio_adapter::register_global_disk(dev)
}
