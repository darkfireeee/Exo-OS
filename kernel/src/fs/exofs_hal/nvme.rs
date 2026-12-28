//! NVMe disk for the root volume: one queue, one command at a time, no interrupt.
//!
//! Follows NVM Express base specification 1.4. Everything read from the controller is taken as
//! hostile: sizes are checked, waits are bounded, and a completion that does not belong to the
//! current command is ignored.

use crate::drivers::disk_io::{is_one_block, parts, wait_until, Buffer, DiskHal, DmaPage, BLOCK, MS};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use spin::Mutex;

const CAP: usize = 0x00;
const VS: usize = 0x08;
const INTMS: usize = 0x0C;
const CC: usize = 0x14;
const CSTS: usize = 0x1C;
const AQA: usize = 0x24;
const ASQ: usize = 0x28;
const ACQ: usize = 0x30;
const DOORBELLS: usize = 0x1000;

const CC_ENABLE: u32 = 1;
/// 64-byte commands, 16-byte completions, 4 KiB pages.
const CC_VALUE: u32 = 6 << 16 | 4 << 20 | CC_ENABLE;
const CSTS_READY: u32 = 1;
const CSTS_FATAL: u32 = 2;

const ADMIN_CREATE_SQ: u32 = 0x01;
const ADMIN_CREATE_CQ: u32 = 0x05;
const ADMIN_IDENTIFY: u32 = 0x06;
const ADMIN_SET_FEATURES: u32 = 0x09;
const FEATURE_QUEUES: u32 = 0x07;
const IO_FLUSH: u32 = 0x00;
const IO_WRITE: u32 = 0x01;
const IO_READ: u32 = 0x02;

const IDENTIFY_NAMESPACE: u32 = 0;
const IDENTIFY_CONTROLLER: u32 = 1;
const IDENTIFY_ACTIVE: u32 = 2;

/// Below the 10 s after which ExoPhoenix takes the kernel for stuck, retry included.
const IO_LIMIT: u64 = 6000 * MS;
const RETRY_LIMIT: u64 = 2000 * MS;
const BOOT_READY_LIMIT: u64 = 30_000 * MS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvmeError {
    NoMemory,
    /// The controller cannot do what the adapter needs, or its registers make no sense.
    Unsupported,
    /// Fatal state, or gone from the bus.
    Dead,
    Timeout,
    /// Status of the completion (`SCT << 8 | SC`).
    Status(u16),
}

type Command = [u32; 16];

struct Queue {
    submissions: DmaPage,
    completions: DmaPage,
    id: usize,
    depth: usize,
    tail: usize,
    head: usize,
    phase: bool,
}

impl Queue {
    fn new<H: DiskHal>(hal: &H, id: usize, depth: usize) -> Result<Self, NvmeError> {
        let page = || hal.dma_page().ok_or(NvmeError::NoMemory);
        Ok(Self { submissions: page()?, completions: page()?, id, depth, tail: 0, head: 0, phase: true })
    }

    fn restart(&mut self) {
        self.submissions.clear();
        self.completions.clear();
        (self.tail, self.head, self.phase) = (0, 0, true);
    }
}

pub struct Nvme<H: DiskHal> {
    hal: H,
    stride: usize,
    ready_limit: u64,
    admin: Queue,
    io: Queue,
    data: Buffer,
    /// Where the pages of a request of more than two blocks are.
    list: DmaPage,
    /// Blocks of the largest request that the controller takes.
    most: usize,
    namespace: u32,
    /// log2 of the sectors in a block.
    sector_shift: u32,
    blocks: u64,
    last_id: u16,
    /// A command was given up: until a reset, the controller may still use `data`.
    is_stuck: bool,
}

impl<H: DiskHal> Nvme<H> {
    pub fn open(hal: H) -> Result<Self, NvmeError> {
        let cap = u64::from(hal.read32(CAP)) | u64::from(hal.read32(CAP + 4)) << 32;
        let (min_page, nvm_commands) = (12 + (cap >> 48 & 0xF), cap >> 37 & 1);
        let stride = 4usize << (cap >> 32 & 0xF);
        if cap == u64::MAX || min_page != 12 || nvm_commands == 0 || DOORBELLS + 4 * stride > hal.window() {
            return Err(NvmeError::Unsupported);
        }
        // 64 commands of 64 bytes fill one page.
        let depth = ((cap & 0xFFFF) as usize + 1).min(64);
        if depth < 2 {
            return Err(NvmeError::Unsupported);
        }
        let mut disk = Self {
            stride,
            ready_limit: ((cap >> 24 & 0xFF).max(1) * 500 * MS).min(BOOT_READY_LIMIT),
            admin: Queue::new(&hal, 0, depth)?,
            io: Queue::new(&hal, 1, depth)?,
            list: hal.dma_page().ok_or(NvmeError::NoMemory)?,
            data: Buffer::new(&hal).ok_or(NvmeError::NoMemory)?,
            most: 1,
            namespace: 0,
            sector_shift: 0,
            blocks: 0,
            last_id: 0,
            is_stuck: false,
            hal,
        };
        if let Err(error) = disk.reset().and_then(|()| disk.find_most()) {
            disk.stop();
            return Err(error);
        }
        // From now on, a reset happens under a system call.
        disk.ready_limit = disk.ready_limit.min(RETRY_LIMIT);
        Ok(disk)
    }

    /// Stops the controller: it no longer writes to memory.
    pub fn stop(&mut self) {
        self.hal.write32(CC, 0);
        self.wait_ready(false, RETRY_LIMIT);
    }

    fn wait_ready(&self, ready: bool, limit: u64) -> bool {
        wait_until(&self.hal, limit, || {
            let status = self.hal.read32(CSTS);
            status != u32::MAX && (status & CSTS_READY != 0) == ready
        })
    }

    fn reset(&mut self) -> Result<(), NvmeError> {
        // The firmware may have left it enabling: the specification wants it ready first.
        if self.hal.read32(CC) & CC_ENABLE != 0 {
            self.wait_ready(true, self.ready_limit);
        }
        self.hal.write32(CC, 0);
        if !self.wait_ready(false, self.ready_limit) {
            return Err(NvmeError::Dead);
        }
        self.hal.start_dma();
        self.admin.restart();
        self.io.restart();
        let last = self.admin.depth as u32 - 1;
        self.hal.write32(INTMS, u32::MAX);
        self.hal.write32(AQA, last << 16 | last);
        for (register, page) in [(ASQ, &self.admin.submissions), (ACQ, &self.admin.completions)] {
            self.hal.write32(register, page.phys() as u32);
            self.hal.write32(register + 4, (page.phys() >> 32) as u32);
        }
        self.hal.write32(CC, CC_VALUE);
        if !self.wait_ready(true, self.ready_limit) || self.hal.read32(CSTS) & CSTS_FATAL != 0 {
            return Err(NvmeError::Dead);
        }

        let one_pair = 0;
        self.admin(ADMIN_SET_FEATURES, 0, 0, [FEATURE_QUEUES, one_pair])?;
        let (id, size) = (self.io.id as u32, self.io.depth as u32 - 1);
        let contiguous = 1;
        self.admin(ADMIN_CREATE_CQ, 0, self.io.completions.phys(), [size << 16 | id, contiguous])?;
        self.admin(ADMIN_CREATE_SQ, 0, self.io.submissions.phys(), [size << 16 | id, id << 16 | contiguous])?;
        self.is_stuck = false;
        Ok(())
    }

    fn admin(&mut self, opcode: u32, namespace: u32, address: u64, args: [u32; 2]) -> Result<(), NvmeError> {
        let command = command(opcode, namespace, address, [args[0], args[1], 0]);
        run(&self.hal, self.stride, &mut self.admin, &mut self.last_id, command, RETRY_LIMIT)
    }

    fn identify(&mut self, namespace: u32, what: u32) -> Result<(), NvmeError> {
        self.data.first().clear();
        self.admin(ADMIN_IDENTIFY, namespace, self.data.first().phys(), [what, 0])
    }

    /// The largest request, as a power of two pages. 0: no limit.
    fn find_most(&mut self) -> Result<(), NvmeError> {
        self.identify(0, IDENTIFY_CONTROLLER)?;
        let limit = self.data.first().read32(76) >> 8 & 0xFF;
        self.most = if limit == 0 || limit > 6 { self.data.blocks() } else { self.data.blocks().min(1 << limit) };
        Ok(())
    }

    /// The first namespaces of the controller.
    pub fn namespaces(&mut self) -> Vec<u32> {
        const MAX: usize = 16;
        const VERSION_1_1: u32 = 0x0001_0100;
        let mut found = Vec::new();
        if self.hal.read32(VS) >= VERSION_1_1 && self.identify(0, IDENTIFY_ACTIVE).is_ok() {
            found.extend((0..MAX).map(|i| self.data.first().read32(i * 4)).take_while(|&id| id != 0));
        }
        if found.is_empty() {
            found.push(1);
        }
        found
    }

    pub fn select(&mut self, namespace: u32) -> Result<(), NvmeError> {
        self.blocks = 0;
        self.identify(namespace, IDENTIFY_NAMESPACE)?;
        let sectors = self.data.first().read64(0);
        // FLBAS: low 4 bits, and bits 5 and 6 as the high bits when there are more than 16 formats.
        let (count, flbas) = (self.data.first().read32(24) >> 8 & 0xFF, self.data.first().read32(24) >> 16 & 0xFF);
        let format = if count < 16 { flbas & 0xF } else { flbas & 0xF | (flbas >> 5 & 3) << 4 };
        let format = self.data.first().read32(128 + format as usize * 4);
        let (metadata, sector_log2) = (format & 0xFFFF, format >> 16 & 0xFF);
        if metadata != 0 || !(9..=12).contains(&sector_log2) {
            return Err(NvmeError::Unsupported);
        }
        self.namespace = namespace;
        self.sector_shift = 12 - sector_log2;
        self.blocks = sectors >> self.sector_shift;
        Ok(())
    }

    /// Runs an I/O command on `count` blocks, with the bytes of a write. After an error, the controller is reset if
    /// needed, and the command is tried once more.
    fn io(&mut self, opcode: u32, block: u64, count: usize, bytes: Option<&[u8]>) -> ExofsResult<()> {
        let is_inside = block < self.blocks && count as u64 <= self.blocks - block && (1..=self.most).contains(&count);
        if self.namespace == 0 || opcode != IO_FLUSH && !is_inside {
            return Err(ExofsError::OffsetOverflow);
        }
        let mut command = command(opcode, self.namespace, 0, [0; 3]);
        if opcode != IO_FLUSH {
            let sector = block << self.sector_shift;
            let last = ((count as u32) << self.sector_shift) - 1;
            command[10..13].copy_from_slice(&[sector as u32, (sector >> 32) as u32, last]);
            // The first page, then the second one, or the list of all the others.
            let pages = self.data.pages(count);
            pages.iter().skip(1).enumerate().for_each(|(i, page)| self.list.write64(i * 8, page.phys()));
            let second = match pages {
                [_] => 0,
                [_, second] => second.phys(),
                _ => self.list.phys(),
            };
            for (at, address) in [(6, pages[0].phys()), (8, second)] {
                (command[at], command[at + 1]) = (address as u32, (address >> 32) as u32);
            }
        }
        for limit in [IO_LIMIT, RETRY_LIMIT] {
            // The time of the first try has been spent by the call that has found it stuck.
            if self.is_stuck && (limit == IO_LIMIT || self.reset().is_err()) {
                continue;
            }
            // Only now: the controller no longer reads or writes this page for an older command.
            if let Some(bytes) = bytes {
                self.data.copy_from(bytes);
            }
            match run(&self.hal, self.stride, &mut self.io, &mut self.last_id, command, limit) {
                Ok(()) => return Ok(()),
                Err(error) => self.is_stuck = !matches!(error, NvmeError::Status(_)),
            }
        }
        Err(ExofsError::IoError)
    }
}

fn command(opcode: u32, namespace: u32, address: u64, args: [u32; 3]) -> Command {
    let mut command = [0; 16];
    (command[0], command[1]) = (opcode, namespace);
    (command[6], command[7]) = (address as u32, (address >> 32) as u32);
    command[10..13].copy_from_slice(&args);
    command
}

/// Sends one command and waits for its completion.
fn run<H: DiskHal>(
    hal: &H,
    stride: usize,
    queue: &mut Queue,
    last_id: &mut u16,
    mut command: Command,
    limit: u64,
) -> Result<(), NvmeError> {
    // The last identifier would mark a broken entry in some controllers.
    *last_id = if *last_id >= 0xFFFE { 1 } else { *last_id + 1 };
    let id = *last_id;
    command[0] |= u32::from(id) << 16;
    for (i, word) in command.iter().enumerate() {
        queue.submissions.write32(queue.tail * 64 + i * 4, *word);
    }
    fence(Ordering::SeqCst);
    queue.tail = (queue.tail + 1) % queue.depth;
    hal.write32(DOORBELLS + 2 * queue.id * stride, queue.tail as u32);

    let mut status = None;
    let answered = wait_until(hal, limit, || {
        let entry = queue.completions.read32(queue.head * 16 + 12);
        if (entry >> 16 & 1 != 0) != queue.phase {
            return false;
        }
        fence(Ordering::Acquire);
        queue.head = (queue.head + 1) % queue.depth;
        queue.phase ^= queue.head == 0;
        hal.write32(DOORBELLS + (2 * queue.id + 1) * stride, queue.head as u32);
        // An answer to an older command that had been given up is skipped.
        status = (entry as u16 == id).then_some((entry >> 17) as u16 & 0x7FF);
        status.is_some()
    });
    match status.filter(|_| answered) {
        Some(0) => Ok(()),
        Some(status) => Err(NvmeError::Status(status)),
        None if hal.read32(CSTS) & CSTS_FATAL != 0 => Err(NvmeError::Dead),
        None => Err(NvmeError::Timeout),
    }
}

pub struct NvmeDisk<H: DiskHal>(pub Mutex<Nvme<H>>);

impl<H: DiskHal> BlockDevice for NvmeDisk<H> {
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
        for (lba, part) in parts(lba, out.len(), disk.most)? {
            disk.io(IO_READ, lba, part.len() / BLOCK, None)?;
            disk.data.copy_to(&mut out[part]);
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, bytes: &[u8]) -> ExofsResult<()> {
        let mut disk = self.0.lock();
        parts(lba, bytes.len(), disk.most)?.try_for_each(|(lba, part)| disk.io(IO_WRITE, lba, part.len() / BLOCK, Some(&bytes[part])))
    }

    fn block_size(&self) -> u32 {
        BLOCK as u32
    }

    fn total_blocks(&self) -> u64 {
        self.0.lock().blocks
    }

    fn flush(&self) -> ExofsResult<()> {
        self.0.lock().io(IO_FLUSH, 0, 0, None)
    }
}
