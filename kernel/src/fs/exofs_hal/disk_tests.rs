//! NVMe and SATA adapters in front of controllers that lie, stall or break, and the choice of
//! the root disk in front of disks that belong to someone else.

use super::ahci::{start_controller, Ahci, AhciDisk, AhciError};
use super::nvme::{Nvme, NvmeDisk, NvmeError};
use crate::drivers::disk_io::{DiskHal, DmaPage, BLOCK};
use super::root_disk::{content_of, Content};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::storage::superblock::ExoSuperblockDisk;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::ptr::NonNull;
use spin::Mutex;

const DISK_BLOCKS: usize = 300;
/// A port that runs commands and receives answers.
const SATA_AT_WORK: u32 = 1 | 1 << 4 | 1 << 14 | 1 << 15;

fn pattern(seed: u8) -> Vec<u8> {
    (0..BLOCK).map(|i| (i as u8).wrapping_mul(31) ^ seed).collect()
}

/// Memory shared with the device: the bus address is the address.
fn at(address: u64) -> *mut u8 {
    address as *mut u8
}

fn word(address: u64) -> u32 {
    // SAFETY: the tests only follow addresses that the adapter took from `dma_page`.
    unsafe { at(address).cast::<u32>().read() }
}

fn set_word(address: u64, value: u32) {
    // SAFETY: as in `word`.
    unsafe { at(address).cast::<u32>().write(value) }
}

struct Fake {
    registers: BTreeMap<usize, u32>,
    clock_ms: u64,
    pages: usize,
    media: Vec<u8>,
    sector: usize,
    sectors: u64,
    /// What the next I/O commands do; empty: they work.
    faults: Vec<Fault>,
    /// See [`Fault::Late`]: what [`Fake::transfer`] is asked.
    late: Option<(bool, u64, usize, Vec<u64>)>,
    /// The largest request that it takes, in blocks.
    most: usize,
    /// The largest one that it was asked.
    largest: usize,
    commands: usize,
    resets: usize,
    /// The controller may reach memory.
    has_dma: bool,
    // NVMe
    tails: [usize; 2],
    heads: [usize; 2],
    phase: [bool; 2],
    queues: [(u64, u64); 2],
    metadata: u32,
    namespaces: Vec<u32>,
    never_ready: bool,
    // SATA
    signature: u32,
    address_48: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    /// No answer.
    Silent,
    /// An error status.
    Refused,
    /// Answers first for a command that nobody waits for any more.
    OldAnswerFirst,
    /// Says it worked, but moved less.
    Short,
    /// No answer, and the data move only after those of the next command, unless a reset forgets it.
    Late,
}

#[derive(Clone)]
struct Mock(Arc<Mutex<Fake>>, bool);

impl Mock {
    fn new(nvme: bool, change: impl FnOnce(&mut Fake)) -> Self {
        let mut fake = Fake {
            registers: BTreeMap::new(),
            clock_ms: 0,
            pages: 80,
            media: vec![0; DISK_BLOCKS * BLOCK],
            sector: 512,
            sectors: (DISK_BLOCKS * 8) as u64,
            faults: Vec::new(),
            late: None,
            most: 64,
            largest: 0,
            commands: 0,
            resets: 0,
            has_dma: false,
            tails: [0; 2],
            heads: [0; 2],
            phase: [true; 2],
            queues: [(0, 0); 2],
            metadata: 0,
            namespaces: vec![1],
            never_ready: false,
            signature: 0x101,
            address_48: true,
        };
        if nvme {
            // 64 entries, 500 ms, standard stride, NVM commands, 4 KiB pages.
            fake.registers.extend([(0x00, 63 | 1 << 24), (0x04, 1 << 5), (0x08, 0x0001_0400)]);
            // The firmware has left it at work.
            fake.registers.extend([(0x14, 1), (0x1C, 1)]);
        } else {
            fake.registers.extend([(0x0C, 0b10), (0x24, 1), (0x28, 1), (0x180 + 0x28, 0x123)]);
            fake.registers.insert(0x198, SATA_AT_WORK);
        }
        change(&mut fake);
        Mock(Arc::new(Mutex::new(fake)), nvme)
    }

    fn state<T>(&self, f: impl FnOnce(&mut Fake) -> T) -> T {
        f(&mut self.0.lock())
    }
}

impl DiskHal for Mock {
    fn read32(&self, offset: usize) -> u32 {
        let fake = self.0.lock();
        let value = fake.registers.get(&offset).copied().unwrap_or(0);
        match (self.1, offset) {
            (true, 0x1C) if fake.never_ready => 0,
            (false, 0x1A4) => fake.signature,
            _ => value,
        }
    }

    fn write32(&self, offset: usize, value: u32) {
        let mut fake = self.0.lock();
        if self.1 {
            fake.nvme_write(offset, value);
        } else {
            fake.sata_write(offset, value);
        }
    }

    fn window(&self) -> usize {
        0x2000
    }

    fn dma_page(&self) -> Option<DmaPage> {
        let mut fake = self.0.lock();
        fake.pages = fake.pages.checked_sub(1)?;
        #[repr(align(4096))]
        struct Page([u8; BLOCK]);
        let page = NonNull::from(alloc::boxed::Box::leak(alloc::boxed::Box::new(Page([0; BLOCK]))));
        // SAFETY: a leaked page, zeroed, that nobody else uses.
        Some(unsafe { DmaPage::new(page.as_ptr() as u64, page.cast()) })
    }

    fn start_dma(&self) {
        let mut fake = self.0.lock();
        let is_stopped = if self.1 { fake.registers[&0x1C] & 1 == 0 } else { fake.registers[&0x198] & SATA_AT_WORK == 0 };
        assert!(is_stopped, "it would write where the firmware told it to");
        fake.has_dma = true;
    }

    fn now_ns(&self) -> u64 {
        let mut fake = self.0.lock();
        fake.clock_ms += 1;
        fake.clock_ms * 1_000_000
    }
}

impl Fake {
    /// Moves sectors between the disk and the pages of the adapter. False past the end.
    fn transfer(&mut self, write: bool, sector: u64, bytes: usize, pages: &[u64]) -> bool {
        let start = sector as usize * self.sector;
        if start + bytes > self.media.len() {
            return false;
        }
        self.largest = self.largest.max(bytes / BLOCK);
        assert!(bytes <= self.most * BLOCK && pages.len() >= bytes.div_ceil(BLOCK), "{bytes} bytes in {} pages", pages.len());
        for (media, &address) in self.media[start..start + bytes].chunks_mut(BLOCK).zip(pages) {
            assert!(address != 0 && address as usize % BLOCK == 0);
            // SAFETY: in bounds on the disk side; on the other, a page of the adapter.
            unsafe {
                if write {
                    media.as_mut_ptr().copy_from(at(address), media.len());
                } else {
                    at(address).copy_from(media.as_ptr(), media.len());
                }
            }
        }
        true
    }

    /// The pages of a command: the first one, then the second one or a list of the others.
    fn nvme_pages(command: &[u32], bytes: usize) -> Vec<u64> {
        let address = |i: usize| u64::from(command[i]) | u64::from(command[i + 1]) << 32;
        let (first, second, count) = (address(6), address(8), bytes.div_ceil(BLOCK));
        let entry = |i: u64| u64::from(word(second + i * 8)) | u64::from(word(second + i * 8 + 4)) << 32;
        match count {
            0 | 1 => vec![first],
            2 => vec![first, second],
            _ => core::iter::once(first).chain((0..count as u64 - 1).map(entry)).collect(),
        }
    }

    fn late_ones(&mut self) {
        if let Some((write, sector, bytes, pages)) = self.late.take() {
            assert!(self.transfer(write, sector, bytes, &pages));
        }
    }

    fn nvme_write(&mut self, offset: usize, value: u32) {
        self.registers.insert(offset, value);
        match offset {
            0x14 => {
                self.late = None;
                self.registers.insert(0x1C, value & 1);
                if value & 1 != 0 {
                    self.resets += 1;
                    let get = |r: usize| u64::from(self.registers[&r]);
                    self.queues[0] = (get(0x28) | get(0x2C) << 32, get(0x30) | get(0x34) << 32);
                    (self.tails, self.heads, self.phase) = ([0; 2], [0; 2], [true; 2]);
                }
            }
            0x1000 | 0x1008 => self.nvme_run((offset - 0x1000) / 8, value as usize),
            _ => {}
        }
    }

    fn nvme_run(&mut self, queue: usize, tail: usize) {
        assert!(self.has_dma);
        while self.tails[queue] != tail {
            let entry = self.queues[queue].0 + self.tails[queue] as u64 * 64;
            self.tails[queue] = (self.tails[queue] + 1) % 64;
            let command: Vec<u32> = (0..16).map(|i| word(entry + i * 4)).collect();
            let address = u64::from(command[6]) | u64::from(command[7]) << 32;
            let id = command[0] >> 16;
            if queue == 0 {
                self.nvme_admin(&command, address);
                self.nvme_answer(0, id, 0);
                continue;
            }
            self.commands += 1;
            let fault = if self.faults.is_empty() { None } else { Some(self.faults.remove(0)) };
            let sector = u64::from(command[10]) | u64::from(command[11]) << 32;
            let bytes = (command[12] as usize + 1) * self.sector;
            let pages = if command[0] & 0xFF == 0 { Vec::new() } else { Self::nvme_pages(&command, bytes) };
            match fault {
                Some(Fault::Silent) => continue,
                Some(Fault::Refused) => {
                    self.nvme_answer(1, id, 0x281);
                    continue;
                }
                Some(Fault::OldAnswerFirst) => self.nvme_answer(1, id.wrapping_sub(7) & 0xFFFF, 0),
                Some(Fault::Late) => {
                    self.late = Some((command[0] & 0xFF == 1, sector, bytes, pages));
                    continue;
                }
                Some(Fault::Short) | None => {}
            }
            let good = command[0] & 0xFF == 0 || self.transfer(command[0] & 0xFF == 1, sector, bytes, &pages);
            self.late_ones();
            self.nvme_answer(1, id, if good { 0 } else { 0x80 });
        }
    }

    fn nvme_admin(&mut self, command: &[u32], address: u64) {
        match (command[0] & 0xFF, command[10]) {
            (0x05, _) => self.queues[1].1 = address,
            (0x01, _) => self.queues[1].0 = address,
            (0x06, 1) => set_word(address + 76, self.most.trailing_zeros() << 8),
            (0x06, 2) => {
                for (i, id) in self.namespaces.iter().enumerate() {
                    set_word(address + i as u64 * 4, *id);
                }
            }
            (0x06, 0) => {
                set_word(address, self.sectors as u32);
                set_word(address + 4, (self.sectors >> 32) as u32);
                set_word(address + 128, self.metadata | self.sector.trailing_zeros() << 16);
            }
            _ => {}
        }
    }

    fn nvme_answer(&mut self, queue: usize, id: u32, status: u32) {
        let entry = self.queues[queue].1 + self.heads[queue] as u64 * 16;
        set_word(entry + 12, id | u32::from(self.phase[queue]) << 16 | status << 17);
        self.heads[queue] = (self.heads[queue] + 1) % 64;
        self.phase[queue] ^= self.heads[queue] == 0;
    }

    fn sata_write(&mut self, offset: usize, value: u32) {
        match offset {
            // The firmware lets go.
            0x28 => drop(self.registers.insert(offset, value & !1)),
            // Bits written as 1 are cleared.
            0x190 | 0x1B0 => {
                let old = self.registers.get(&offset).copied().unwrap_or(0);
                self.registers.insert(offset, old & !value);
            }
            0x1AC => {
                self.resets += usize::from(value & 1 != 0);
                self.registers.insert(0x1A0, 0x50);
            }
            0x1B8 if value & 1 != 0 => self.sata_run(),
            0x198 => {
                if value & 1 == 0 {
                    self.late = None;
                }
                // It says that it works as long as it is asked to.
                let at_work = (value & 1) << 15 | (value & 1 << 4) << 10;
                self.registers.insert(offset, value & !(0b11 << 14) | at_work);
            }
            _ => drop(self.registers.insert(offset, value)),
        }
    }

    fn sata_run(&mut self) {
        assert!(self.has_dma);
        let list = u64::from(self.registers[&0x180]) | u64::from(self.registers[&0x184]) << 32;
        let table = u64::from(word(list + 8)) | u64::from(word(list + 12)) << 32;
        let command = (word(table) >> 16) as u8;
        let sector = u64::from(word(table + 4) & 0xFF_FFFF) | u64::from(word(table + 8) & 0xFF_FFFF) << 24;
        let address = u64::from(word(table + 0x80)) | u64::from(word(table + 0x84)) << 32;
        let descriptors = u64::from(word(list) >> 16);
        let descriptor = |i: u64| (u64::from(word(table + 0x80 + i * 16)) | u64::from(word(table + 0x84 + i * 16)) << 32, word(table + 0x8C + i * 16) as usize + 1);
        let bytes = (0..descriptors).map(|i| descriptor(i).1).sum::<usize>();
        let pages: Vec<u64> = (0..descriptors).map(|i| descriptor(i).0).collect();
        // Each of them is full, except the last one.
        assert!((1..descriptors).all(|i| descriptor(i - 1).1 == BLOCK));
        if matches!(command, 0x25 | 0x35) {
            assert_eq!(word(table + 12) as usize * self.sector, bytes, "the two sizes of the command");
        }
        self.registers.insert(0x1B8, 1);
        let mut moved = bytes;
        if command == 0xEC {
            let identify = |i: u64, value: u32| {
                let old = word(address + i / 2 * 4);
                let shift = i % 2 * 16;
                set_word(address + i / 2 * 4, old & !(0xFFFF << shift) | value << shift);
            };
            identify(83, 1 << 14 | u32::from(self.address_48) << 10);
            for i in 0..4 {
                identify(100 + i, (self.sectors >> (16 * i)) as u32 & 0xFFFF);
            }
            if self.sector != 512 {
                identify(106, 1 << 14 | 1 << 12);
                identify(117, self.sector as u32 / 2);
            }
        } else {
            self.commands += 1;
            match if self.faults.is_empty() { None } else { Some(self.faults.remove(0)) } {
                Some(Fault::Silent) => return,
                Some(Fault::Refused) => {
                    self.registers.insert(0x190, 1 << 30);
                    self.registers.insert(0x1A0, 0x51);
                    return;
                }
                Some(Fault::Short) => moved = 512,
                Some(Fault::Late) => {
                    self.late = Some((command == 0x35, sector, bytes, pages));
                    return;
                }
                Some(Fault::OldAnswerFirst) | None => {}
            }
            if command != 0xEA && !self.transfer(command == 0x35, sector, moved, &pages) {
                self.registers.insert(0x190, 1 << 30);
                return;
            }
        }
        self.late_ones();
        set_word(list + 4, moved as u32);
        self.registers.insert(0x1A0, 0x50);
        self.registers.insert(0x1B8, 0);
    }
}

fn nvme(mock: &Mock) -> Result<NvmeDisk<Mock>, NvmeError> {
    let mut disk = Nvme::open(mock.clone())?;
    let first = disk.namespaces()[0];
    disk.select(first)?;
    Ok(NvmeDisk(Mutex::new(disk)))
}

fn sata(mock: &Mock) -> Result<AhciDisk<Mock>, AhciError> {
    let ports = start_controller(mock);
    assert_eq!(ports, [1]);
    Ahci::open(mock.clone(), 1).map(|disk| AhciDisk(Mutex::new(disk)))
}

fn both() -> [(Mock, Arc<dyn BlockDevice>); 2] {
    let (a, b) = (Mock::new(true, |_| ()), Mock::new(false, |_| ()));
    let (n, s) = (nvme(&a).unwrap(), sata(&b).unwrap());
    [(a, Arc::new(n)), (b, Arc::new(s))]
}

fn read(disk: &dyn BlockDevice, lba: u64) -> ExofsResult<Vec<u8>> {
    let mut out = vec![0xEE; BLOCK];
    disk.read_block(lba, &mut out).map(|()| out)
}

#[test]
fn blocks_come_back_as_written_across_many_turns_of_the_queues() {
    for (mock, disk) in both() {
        assert_eq!((disk.block_size(), disk.total_blocks()), (4096, DISK_BLOCKS as u64));
        for lba in 0..DISK_BLOCKS as u64 {
            disk.write_block(lba, &pattern(lba as u8)).unwrap();
        }
        disk.flush().unwrap();
        for lba in (0..DISK_BLOCKS as u64).rev() {
            assert_eq!(read(disk.as_ref(), lba).unwrap(), pattern(lba as u8), "block {lba}");
        }
        assert_eq!(mock.state(|f| f.commands), 2 * DISK_BLOCKS + 1);
    }
}

/// Many blocks in one request, of every size, on controllers with limits and with little memory.
#[test]
fn large_requests_move_every_block_to_its_place() {
    let content = |seed: u8, count: usize| -> Vec<u8> { (0..count).flat_map(|i| pattern(seed ^ (i as u8).wrapping_mul(3))).collect() };
    for (most, pages) in [(64, 80), (8, 80), (2, 80), (64, 6), (64, 11)] {
        for is_nvme in [true, false] {
            // A controller of SATA has no such limit: what it takes depends on the pages alone.
            let mock = Mock::new(is_nvme, |f| (f.most, f.pages) = (if is_nvme { most } else { 64 }, pages));
            let disk: Arc<dyn BlockDevice> = if is_nvme { Arc::new(nvme(&mock).unwrap()) } else { Arc::new(sata(&mock).unwrap()) };
            let mut expected = vec![0; DISK_BLOCKS * BLOCK];
            for (seed, (lba, count)) in [(0, 1), (1, 2), (3, 3), (6, 64), (70, 65), (135, 130), (2, 128), (DISK_BLOCKS - 7, 7)].into_iter().enumerate() {
                let new = content(seed as u8, count);
                disk.write_blocks(lba as u64, &new).unwrap();
                expected[lba * BLOCK..][..new.len()].copy_from_slice(&new);
                let mut out = vec![0xEE; new.len()];
                disk.read_blocks(lba as u64, &mut out).unwrap();
                assert!(out == new, "{count} blocks at {lba}");
            }
            assert!(mock.state(|f| f.media == expected), "{most} {pages} {is_nvme}");
            let largest = mock.state(|f| f.largest);
            assert!(largest <= 64 && (largest == 64) == (pages == 80 && (most == 64 || !is_nvme)), "{largest}");
            // Not a block more than there are, and nothing is written in that case.
            for (lba, count) in [(DISK_BLOCKS - 1, 2), (DISK_BLOCKS, 1), (usize::MAX, 3)] {
                assert!(disk.write_blocks(lba as u64, &content(9, count)).is_err() && disk.read_blocks(lba as u64, &mut vec![0; count * BLOCK]).is_err());
            }
            for size in [0, 1, BLOCK - 1, BLOCK + 512] {
                assert!(disk.write_blocks(0, &vec![1; size]).is_err() && disk.read_blocks(0, &mut vec![1; size]).is_err());
            }
            let last = (DISK_BLOCKS - 1) * BLOCK;
            assert!(mock.state(|f| f.media[..last] == expected[..last]));
        }
    }
}

/// One of the commands of a large request fails, or answers late: the others do not see its bytes.
#[test]
fn a_failure_inside_a_large_request_is_repaired_too() {
    for fault in [Fault::Silent, Fault::Refused, Fault::OldAnswerFirst, Fault::Short, Fault::Late] {
        for (mock, disk) in both() {
            if fault == Fault::Short && mock.1 {
                continue;
            }
            let new: Vec<u8> = (0..200).flat_map(|i| pattern(i as u8 ^ 0x40)).collect();
            mock.state(|f| f.faults = vec![fault]);
            // Of a write, the disk says nothing if it has moved less: the checksum of each block tells.
            if fault != Fault::Short {
                disk.write_blocks(20, &new).unwrap();
            } else {
                mock.state(|f| f.faults.clear());
                disk.write_blocks(20, &new).unwrap();
            }
            mock.state(|f| f.faults = vec![fault]);
            let mut out = vec![0xEE; new.len()];
            disk.read_blocks(20, &mut out).unwrap();
            assert!(out == new, "{fault:?}");
        }
    }
}

#[test]
fn nothing_goes_past_the_end_of_the_disk() {
    for (mock, disk) in both() {
        let before = mock.state(|f| f.commands);
        for lba in [DISK_BLOCKS as u64, u64::MAX / 8, u64::MAX] {
            assert_eq!(disk.write_block(lba, &pattern(1)), Err(ExofsError::OffsetOverflow));
            assert!(read(disk.as_ref(), lba).is_err());
        }
        assert!(disk.write_block(0, &[0; 512]).is_err());
        assert!(disk.read_block(0, &mut [0; 8192]).is_err());
        assert_eq!(mock.state(|f| f.commands), before, "no command left");
    }
}

#[test]
fn one_failure_is_repaired_and_the_data_is_right() {
    for fault in [Fault::Silent, Fault::Refused, Fault::OldAnswerFirst, Fault::Short] {
        for (mock, disk) in both() {
            disk.write_block(5, &pattern(9)).unwrap();
            for step in 0..3 {
                mock.state(|f| f.faults = vec![fault]);
                match step {
                    0 => assert_eq!(read(disk.as_ref(), 5).unwrap(), pattern(9), "{fault:?}"),
                    1 => disk.write_block(6, &pattern(3)).unwrap(),
                    _ => disk.flush().unwrap(),
                }
            }
            // The bytes of a write stopped halfway are sent again, not those of the reset.
            if fault != Fault::Short {
                assert_eq!(read(disk.as_ref(), 6).unwrap(), pattern(3), "{fault:?}");
            }
            assert_eq!(read(disk.as_ref(), 5).unwrap(), pattern(9), "{fault:?}");
        }
    }
}

#[test]
fn a_broken_disk_gives_an_error_in_less_than_ten_seconds() {
    for fault in [Fault::Silent, Fault::Refused] {
        for (mock, disk) in both() {
            mock.state(|f| f.faults = vec![fault; 100]);
            for _ in 0..3 {
                let start = mock.state(|f| f.clock_ms);
                assert_eq!(read(disk.as_ref(), 1), Err(ExofsError::IoError));
                // After that, ExoPhoenix takes the kernel for stuck.
                assert!(mock.state(|f| f.clock_ms) - start < 9_500);
            }
            // Repaired, it works again.
            mock.state(|f| f.faults.clear());
            disk.write_block(1, &pattern(4)).unwrap();
            assert_eq!(read(disk.as_ref(), 1).unwrap(), pattern(4));
        }
    }
}

#[test]
fn a_command_given_up_never_touches_the_next_one() {
    for (mock, disk) in both() {
        disk.write_block(5, &pattern(9)).unwrap();
        disk.write_block(6, &pattern(3)).unwrap();
        mock.state(|f| f.faults = vec![Fault::Late; 2]);
        assert_eq!(read(disk.as_ref(), 5), Err(ExofsError::IoError));
        assert!(read(disk.as_ref(), 6).unwrap() == pattern(3), "bytes of another block");

        mock.state(|f| f.faults = vec![Fault::Late; 2]);
        assert_eq!(disk.write_block(5, &pattern(1)), Err(ExofsError::IoError));
        disk.write_block(6, &pattern(2)).unwrap();
        assert!(read(disk.as_ref(), 5).unwrap() == pattern(9), "written with the bytes of another block");
        assert_eq!(read(disk.as_ref(), 6).unwrap(), pattern(2));
    }
}

#[test]
fn a_short_read_never_shows_old_memory() {
    let mock = Mock::new(false, |_| ());
    let disk = sata(&mock).unwrap();
    disk.write_block(0, &pattern(0x77)).unwrap();
    mock.state(|f| f.faults = vec![Fault::Short; 2]);
    assert_eq!(read(&disk, 1), Err(ExofsError::IoError));
}

#[test]
fn nvme_controllers_that_make_no_sense_are_refused() {
    let refused = |change: fn(&mut Fake), expected: NvmeError| {
        assert_eq!(nvme(&Mock::new(true, change)).err(), Some(expected));
    };
    refused(|f| drop(f.registers.extend([(0, u32::MAX), (4, u32::MAX)])), NvmeError::Unsupported);
    refused(|f| drop(f.registers.insert(0, 1 << 24)), NvmeError::Unsupported); // one-entry queue
    refused(|f| drop(f.registers.insert(4, 1 << 5 | 0xF)), NvmeError::Unsupported); // doorbells out of the window
    refused(|f| drop(f.registers.insert(4, 1 << 5 | 1 << 16)), NvmeError::Unsupported); // 8 KiB pages
    refused(|f| f.never_ready = true, NvmeError::Dead);
    refused(|f| f.metadata = 8, NvmeError::Unsupported);
    refused(|f| f.sector = 8, NvmeError::Unsupported);
    refused(|f| f.sector = 1 << 16, NvmeError::Unsupported);
    refused(|f| f.pages = 5, NvmeError::NoMemory);
}

#[test]
fn sata_devices_that_are_not_usable_disks_are_refused() {
    let refused = |change: fn(&mut Fake), expected: AhciError| {
        assert_eq!(sata(&Mock::new(false, change)).err(), Some(expected));
    };
    refused(|f| f.signature = 0xEB14_0101, AhciError::Unsupported); // DVD drive
    refused(|f| f.address_48 = false, AhciError::Unsupported);
    refused(|f| f.sector = 520, AhciError::Unsupported);
    refused(|f| f.sector = 8192, AhciError::Unsupported);
    refused(|f| f.pages = 3, AhciError::NoMemory);
}

#[test]
fn sizes_announced_by_the_disk_never_overflow() {
    for sectors in [0, 7, u64::MAX] {
        let disk = nvme(&Mock::new(true, |f| f.sectors = sectors)).unwrap();
        assert_eq!(disk.total_blocks(), sectors / 8);
        assert!(disk.write_block(disk.total_blocks(), &pattern(0)).is_err());
    }
    // 4 KiB sectors.
    for nvme_disk in [true, false] {
        let mock = Mock::new(nvme_disk, |f| (f.sector, f.sectors) = (4096, DISK_BLOCKS as u64));
        let disk: Arc<dyn BlockDevice> =
            if nvme_disk { Arc::new(nvme(&mock).unwrap()) } else { Arc::new(sata(&mock).unwrap()) };
        disk.write_block(299, &pattern(8)).unwrap();
        assert_eq!(read(disk.as_ref(), 299).unwrap(), pattern(8));
    }
}

// ── Choice of the root disk ─────────────────────────────────────────────────

struct Memory(Mutex<Vec<u8>>, bool);

impl BlockDevice for Memory {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        if self.1 {
            return Err(ExofsError::IoError);
        }
        buf.copy_from_slice(&self.0.lock()[lba as usize * BLOCK..][..BLOCK]);
        Ok(())
    }
    fn write_block(&self, _lba: u64, _buf: &[u8]) -> ExofsResult<()> {
        panic!("nothing may be written while looking for the root")
    }
    fn block_size(&self) -> u32 {
        BLOCK as u32
    }
    fn total_blocks(&self) -> u64 {
        (self.0.lock().len() / BLOCK) as u64
    }
    fn flush(&self) -> ExofsResult<()> {
        Ok(())
    }
}

fn content(edit: impl FnOnce(&mut Vec<u8>)) -> ExofsResult<Content> {
    let mut bytes = vec![0; 400 * BLOCK];
    edit(&mut bytes);
    content_of(&(Arc::new(Memory(Mutex::new(bytes), false)) as Arc<dyn BlockDevice>))
}

#[test]
fn a_disk_of_someone_else_is_never_taken() {
    assert_eq!(content(|_| ()), Ok(Content::Blank));
    // MBR signature, ext4 (offset 1080), btrfs (64 KiB), one lost byte before 1 MiB.
    for (offset, bytes) in [(510, &[0x55, 0xAA][..]), (1080, &[0x53, 0xEF]), (0x10040, b"_BHRfS_M"), (1048575, &[1])] {
        let found = content(|disk| disk[offset..offset + bytes.len()].copy_from_slice(bytes));
        assert_eq!(found, Ok(Content::Foreign), "offset {offset}");
    }
    let unreadable: Arc<dyn BlockDevice> = Arc::new(Memory(Mutex::new(vec![0; BLOCK * 300]), true));
    assert_eq!(content_of(&unreadable), Err(ExofsError::IoError));
}

#[test]
fn an_exofs_disk_is_recognised_even_damaged() {
    let mut superblock = vec![0u8; core::mem::size_of::<ExoSuperblockDisk>()];
    superblock[..4].copy_from_slice(&0x4558_4F46u32.to_le_bytes());
    // The magic alone is not enough: anyone can write it.
    assert_eq!(content(|disk| disk[..4].copy_from_slice(&superblock[..4])), Ok(Content::Foreign));
    // One copy of the catalog is enough, whatever happened to the superblock.
    for lba in [64, 128, 192] {
        assert_eq!(content(|disk| disk[lba * BLOCK..][..4].copy_from_slice(b"IOXE")), Ok(Content::ExoFs));
    }
}
