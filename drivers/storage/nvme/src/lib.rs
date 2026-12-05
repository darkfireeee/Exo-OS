#![no_std]
//! exo-nvme — Userspace NVMe (SSD) driver for Exo-OS.
//!
//! **Real** driver compliant with NVM Express base spec 1.4, written for the
//! Exo-OS microkernel (drivers run in Ring 3; the kernel provides DMA + MMIO
//! mapping via [`NvmeHal`]). Exposes the same block interface as
//! `exo-virtio-blk` (`read_block`/`write_block`/`flush` on 4096-byte ExoFS
//! blocks).
//!
//! ## Safety / anti-CVE
//! - **Synchronous** one-command-at-a-time I/O: no races on the rings.
//! - Ring indices, phase tag, command encoding, and PRP bounds are isolated in
//!   [`regs`], [`cmd`], [`queue`] and exhaustively tested.
//! - Transfers are bounded to 1 page (= 1 ExoFS block) → single PRP, never a
//!   malformed PRP list.
//! - All hardware waits are **bounded** (spin counter) → no hangs.
//! - `dma_alloc` fails cleanly (fail-closed) rather than fabricating a dummy
//!   physical address.

#[cfg(test)]
extern crate alloc;

pub mod cmd;
pub mod queue;
pub mod regs;

use cmd::{cns, Completion, Sqe};
use queue::{CqRing, SqRing};

/// Exposed ExoFS block size.
pub const EXOFS_BLOCK_SIZE: usize = 4096;
/// I/O queue size (entries). Conservative: fits within a single page.
const IO_QUEUE_ENTRIES: u16 = 64;
const ADMIN_QUEUE_ENTRIES: u16 = 64;
const PAGE_SIZE: usize = 4096;
const IO_QID: u16 = 1;
/// Spin wait bound for CSTS.RDY and completions — anti-hang.
const SPIN_LIMIT: u32 = 50_000_000;

// ─────────────────────────────────────────────────────────────────────────────
// HAL — primitives provided by the kernel (or a test mock)
// ─────────────────────────────────────────────────────────────────────────────

/// Contiguous DMA region: physical address (device view) + virtual address (driver view).
#[derive(Clone, Copy, Debug)]
pub struct DmaRegion {
    pub phys: u64,
    pub virt: *mut u8,
    pub pages: usize,
}

/// Hardware abstraction injected by the caller. The kernel implements it on top
/// of its DMA allocator and BAR0 MMIO mapping; tests implement it on the heap.
pub trait NvmeHal {
    fn dma_alloc(&self, pages: usize) -> Option<DmaRegion>;
    /// # Safety
    /// `region` must have been returned by `dma_alloc` and must no longer be referenced.
    unsafe fn dma_dealloc(&self, region: DmaRegion);
    fn mmio_read32(&self, off: usize) -> u32;
    fn mmio_write32(&self, off: usize, val: u32);
    fn mmio_read64(&self, off: usize) -> u64;
    fn mmio_write64(&self, off: usize, val: u64);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvmeError {
    DmaExhausted,
    ControllerTimeout,
    ControllerFatal,
    AdminCommandFailed(u16),
    IoCommandFailed(u16),
    UnsupportedLbaSize(u32),
    InvalidBuffer,
    OutOfBounds,
    PrpUnsupported,
    NotInitialized,
}

// ─────────────────────────────────────────────────────────────────────────────
// Driver
// ─────────────────────────────────────────────────────────────────────────────

pub struct NvmeDevice<H: NvmeHal> {
    hal: H,
    doorbell_stride: usize,
    asq: DmaRegion,
    acq: DmaRegion,
    iosq: DmaRegion,
    iocq: DmaRegion,
    data: DmaRegion, // 1-page bounce buffer for block transfers
    admin_sq: SqRing,
    admin_cq: CqRing,
    io_sq: SqRing,
    io_cq: CqRing,
    next_cid: u16,
    nsid: u32,
    lba_size: u32,
    capacity_lba: u64,
}

impl<H: NvmeHal> NvmeDevice<H> {
    /// Initializes the controller: reset, admin queues, enable, I/O queues, identify.
    pub fn new(hal: H) -> Result<Self, NvmeError> {
        let cap = hal.mmio_read64(regs::REG_CAP);
        let stride = regs::cap_doorbell_stride(cap);

        // Cap queue size to what the controller supports AND to a single page.
        let max_entries = regs::cap_max_queue_entries(cap).min(IO_QUEUE_ENTRIES as u32) as u16;
        let q_entries = max_entries.max(2);

        let asq = alloc_zeroed(&hal, 1)?;
        let acq = alloc_zeroed(&hal, 1)?;
        let iosq = alloc_zeroed(&hal, 1)?;
        let iocq = alloc_zeroed(&hal, 1)?;
        let data = alloc_zeroed(&hal, 1)?;

        let mut dev = Self {
            hal,
            doorbell_stride: stride,
            asq,
            acq,
            iosq,
            iocq,
            data,
            admin_sq: SqRing::new(ADMIN_QUEUE_ENTRIES.min(q_entries)),
            admin_cq: CqRing::new(ADMIN_QUEUE_ENTRIES.min(q_entries)),
            io_sq: SqRing::new(q_entries),
            io_cq: CqRing::new(q_entries),
            next_cid: 1,
            nsid: 1,
            lba_size: 512,
            capacity_lba: 0,
        };

        dev.reset_and_enable(cap)?;
        dev.create_io_queues()?;
        dev.identify_namespace()?;
        Ok(dev)
    }

    fn reset_and_enable(&mut self, cap: u64) -> Result<(), NvmeError> {
        // 1. Disable the controller (CC.EN=0) and wait for CSTS.RDY=0.
        self.hal.mmio_write32(regs::REG_CC, 0);
        self.wait_ready(false)?;

        // 2. Program AQA / ASQ / ACQ.
        self.hal.mmio_write32(
            regs::REG_AQA,
            regs::aqa_value(self.admin_sq.size as u32, self.admin_cq.size as u32),
        );
        self.hal.mmio_write64(regs::REG_ASQ, self.asq.phys);
        self.hal.mmio_write64(regs::REG_ACQ, self.acq.phys);

        // 3. MPS = 4 KiB page (must be >= CAP.MPSMIN). Enable.
        let mps = 0u32; // 2^(12+0) = 4096
        debug_assert!(regs::cap_mpsmin_shift(cap) <= 12 + mps);
        self.hal
            .mmio_write32(regs::REG_CC, regs::cc_value(true, mps));

        // 4. Wait for CSTS.RDY=1.
        self.wait_ready(true)
    }

    fn wait_ready(&self, target: bool) -> Result<(), NvmeError> {
        let mut spins = 0u32;
        loop {
            let csts = self.hal.mmio_read32(regs::REG_CSTS);
            if regs::csts_fatal(csts) {
                return Err(NvmeError::ControllerFatal);
            }
            if regs::csts_ready(csts) == target {
                return Ok(());
            }
            spins += 1;
            if spins >= SPIN_LIMIT {
                return Err(NvmeError::ControllerTimeout);
            }
            core::hint::spin_loop();
        }
    }

    fn alloc_cid(&mut self) -> u16 {
        let cid = self.next_cid;
        self.next_cid = self.next_cid.wrapping_add(1);
        // CID 0 is conventionally reserved; avoid reusing it.
        if self.next_cid == 0 {
            self.next_cid = 1;
        }
        cid
    }

    fn create_io_queues(&mut self) -> Result<(), NvmeError> {
        // Required ordering: create the CQ BEFORE the SQ that references it.
        let cid = self.alloc_cid();
        let cqe = Sqe::create_io_cq(cid, IO_QID, self.io_cq.size, self.iocq.phys, false);
        self.submit_admin(cqe, cid)?;

        let cid = self.alloc_cid();
        let sqe = Sqe::create_io_sq(cid, IO_QID, self.io_sq.size, self.iosq.phys, IO_QID);
        self.submit_admin(sqe, cid)?;
        Ok(())
    }

    fn identify_namespace(&mut self) -> Result<(), NvmeError> {
        let cid = self.alloc_cid();
        let sqe = Sqe::identify(cid, self.nsid, cns::NAMESPACE, self.data.phys);
        self.submit_admin(sqe, cid)?;

        // Read NSZE (bytes 0-7) and FLBAS (byte 26) + LBAF.
        // SAFETY: `data` is a valid DMA page populated by the controller.
        let base = self.data.virt;
        let nsze = unsafe { read_u64(base, 0) };
        let flbas = unsafe { core::ptr::read_volatile(base.add(26)) } & 0x0F;
        let lbaf_off = 128 + (flbas as usize) * 4;
        let lbaf = unsafe { read_u32(base, lbaf_off) };
        let lbads = (lbaf >> 16) & 0xFF; // log2(LBA size)
        let lba_size = 1u32 << lbads;
        if lba_size == 0 || EXOFS_BLOCK_SIZE % (lba_size as usize) != 0 {
            return Err(NvmeError::UnsupportedLbaSize(lba_size));
        }
        self.lba_size = lba_size;
        self.capacity_lba = nsze;
        Ok(())
    }

    /// Submits an admin command and polls for its completion.
    fn submit_admin(&mut self, sqe: Sqe, expected_cid: u16) -> Result<Completion, NvmeError> {
        submit_and_poll(
            &self.hal,
            &self.asq,
            &self.acq,
            &mut self.admin_sq,
            &mut self.admin_cq,
            0,
            self.doorbell_stride,
            sqe,
            expected_cid,
        )
        .map_err(|status| NvmeError::AdminCommandFailed(status))
    }

    /// Submits an I/O command and waits for its completion.
    fn submit_io(&mut self, sqe: Sqe, expected_cid: u16) -> Result<Completion, NvmeError> {
        submit_and_poll(
            &self.hal,
            &self.iosq,
            &self.iocq,
            &mut self.io_sq,
            &mut self.io_cq,
            IO_QID,
            self.doorbell_stride,
            sqe,
            expected_cid,
        )
        .map_err(|status| NvmeError::IoCommandFailed(status))
    }

    // ── Block interface ──────────────────────────────────────────────────────

    pub fn block_size(&self) -> u32 {
        EXOFS_BLOCK_SIZE as u32
    }

    fn sectors_per_block(&self) -> u64 {
        (EXOFS_BLOCK_SIZE as u64) / (self.lba_size as u64)
    }

    pub fn total_blocks(&self) -> u64 {
        let spb = self.sectors_per_block();
        if spb == 0 {
            0
        } else {
            self.capacity_lba / spb
        }
    }

    fn block_to_slba(&self, block_id: u64) -> Result<(u64, u16), NvmeError> {
        if block_id >= self.total_blocks() {
            return Err(NvmeError::OutOfBounds);
        }
        let spb = self.sectors_per_block();
        let slba = block_id
            .checked_mul(spb)
            .ok_or(NvmeError::OutOfBounds)?;
        let nlb_zero_based = (spb - 1) as u16; // spb ∈ {1..8}, fits in u16
        Ok((slba, nlb_zero_based))
    }

    pub fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> Result<(), NvmeError> {
        if buf.len() != EXOFS_BLOCK_SIZE {
            return Err(NvmeError::InvalidBuffer);
        }
        let (slba, nlb) = self.block_to_slba(block_id)?;
        let (prp1, prp2) = cmd::build_prp(self.data.phys, EXOFS_BLOCK_SIZE, PAGE_SIZE)
            .ok_or(NvmeError::PrpUnsupported)?;
        let cid = self.alloc_cid();
        let sqe = Sqe::read_write(false, cid, self.nsid, slba, nlb, prp1, prp2);
        self.submit_io(sqe, cid)?;
        // Copy from the DMA bounce buffer to the caller.
        // SAFETY: `data` is a valid 4096-byte DMA page populated by the read.
        unsafe {
            core::ptr::copy_nonoverlapping(self.data.virt, buf.as_mut_ptr(), EXOFS_BLOCK_SIZE);
        }
        Ok(())
    }

    pub fn write_block(&mut self, block_id: u64, buf: &[u8]) -> Result<(), NvmeError> {
        if buf.len() != EXOFS_BLOCK_SIZE {
            return Err(NvmeError::InvalidBuffer);
        }
        let (slba, nlb) = self.block_to_slba(block_id)?;
        // Copy from the caller to the DMA bounce buffer.
        // SAFETY: `data` is a valid 4096-byte DMA page.
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), self.data.virt, EXOFS_BLOCK_SIZE);
        }
        let (prp1, prp2) = cmd::build_prp(self.data.phys, EXOFS_BLOCK_SIZE, PAGE_SIZE)
            .ok_or(NvmeError::PrpUnsupported)?;
        let cid = self.alloc_cid();
        let sqe = Sqe::read_write(true, cid, self.nsid, slba, nlb, prp1, prp2);
        self.submit_io(sqe, cid)?;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), NvmeError> {
        let cid = self.alloc_cid();
        let mut sqe = Sqe::zeroed();
        sqe.dword[0] = cmd::nvm::FLUSH as u32 | ((cid as u32) << 16);
        sqe.dword[1] = self.nsid;
        self.submit_io(sqe, cid)?;
        Ok(())
    }
}

impl<H: NvmeHal> Drop for NvmeDevice<H> {
    fn drop(&mut self) {
        // Disable the controller to stop any in-flight DMA accesses.
        self.hal.mmio_write32(regs::REG_CC, 0);
        // SAFETY: these regions came from dma_alloc and are no longer in use.
        unsafe {
            self.hal.dma_dealloc(self.asq);
            self.hal.dma_dealloc(self.acq);
            self.hal.dma_dealloc(self.iosq);
            self.hal.dma_dealloc(self.iocq);
            self.hal.dma_dealloc(self.data);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

fn alloc_zeroed<H: NvmeHal>(hal: &H, pages: usize) -> Result<DmaRegion, NvmeError> {
    let region = hal.dma_alloc(pages).ok_or(NvmeError::DmaExhausted)?;
    // SAFETY: dma_alloc guarantees `pages * PAGE_SIZE` valid bytes at `virt`.
    unsafe {
        core::ptr::write_bytes(region.virt, 0, pages * PAGE_SIZE);
    }
    Ok(region)
}

#[inline]
unsafe fn read_u32(base: *const u8, off: usize) -> u32 {
    let mut v = [0u8; 4];
    for (i, b) in v.iter_mut().enumerate() {
        *b = core::ptr::read_volatile(base.add(off + i));
    }
    u32::from_le_bytes(v)
}

#[inline]
unsafe fn read_u64(base: *const u8, off: usize) -> u64 {
    let mut v = [0u8; 8];
    for (i, b) in v.iter_mut().enumerate() {
        *b = core::ptr::read_volatile(base.add(off + i));
    }
    u64::from_le_bytes(v)
}

/// Writes `sqe` to the SQ at the current tail, rings the doorbell, then polls
/// the CQ until completion of `expected_cid`. Returns `Err(status)` on failure.
#[allow(clippy::too_many_arguments)]
fn submit_and_poll<H: NvmeHal>(
    hal: &H,
    sq: &DmaRegion,
    cq: &DmaRegion,
    sq_ring: &mut SqRing,
    cq_ring: &mut CqRing,
    qid: u16,
    stride: usize,
    sqe: Sqe,
    expected_cid: u16,
) -> Result<Completion, u16> {
    // 1. Write the entry at the tail index.
    let slot = sq_ring.tail() as usize;
    // SAFETY: `slot < sq.size` (ring) and the SQ is at least size*64 bytes.
    unsafe {
        let dst = (sq.virt as *mut Sqe).add(slot);
        core::ptr::write_volatile(dst, sqe);
    }
    // 2. Advance tail + ring the SQ tail doorbell.
    let new_tail = sq_ring.advance();
    hal.mmio_write32(
        regs::sq_tail_doorbell(qid as u32, stride),
        new_tail as u32,
    );

    // 3. Poll the CQ at head until a new entry arrives (phase tag).
    let mut spins = 0u32;
    loop {
        let head = cq_ring.head() as usize;
        // SAFETY: head < cq.size; each entry is 16 bytes.
        let dw = unsafe {
            let p = (cq.virt as *const u32).add(head * 4);
            [
                core::ptr::read_volatile(p),
                core::ptr::read_volatile(p.add(1)),
                core::ptr::read_volatile(p.add(2)),
                core::ptr::read_volatile(p.add(3)),
            ]
        };
        let c = Completion::from_dwords(dw);
        if cq_ring.entry_is_new(c.phase) {
            // Consume: advance head + ring the CQ head doorbell.
            let new_head = cq_ring.advance();
            hal.mmio_write32(
                regs::cq_head_doorbell(qid as u32, stride),
                new_head as u32,
            );
            if c.cid != expected_cid {
                // Completion for another command: should not happen with
                // synchronous I/O. Treat it as a protocol error.
                return Err(0xFFFF);
            }
            if c.is_success() {
                return Ok(c);
            }
            return Err(c.status);
        }
        spins += 1;
        if spins >= SPIN_LIMIT {
            return Err(0xFFFE); // timeout
        }
        core::hint::spin_loop();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Implementations for ExoUserspaceStorageHal
// ─────────────────────────────────────────────────────────────────────────────

impl NvmeHal for exo_storage_common_hal::ExoUserspaceStorageHal {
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

    fn mmio_read64(&self, off: usize) -> u64 {
        self.mmio_read64(off)
    }

    fn mmio_write64(&self, off: usize, val: u64) {
        self.mmio_write64(off, val)
    }
}

impl exo_storage_common_hal::BlockDeviceOps for NvmeDevice<exo_storage_common_hal::ExoUserspaceStorageHal> {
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

