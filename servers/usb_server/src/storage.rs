//! USB sticks and disks: SCSI commands over bulk transfers ("Bulk-Only Transport" 1.0).
//!
//! A command of 31 bytes goes out, then the data one way or the other, then a status of 13 bytes comes
//! back. Devices make mistakes at each step; the only cure that all of them know is a reset.

use crate::xhci::UsbError;
use exo_fat::{Disk, Error, Result};

/// The two endpoints of a stick, and what brings them back to life.
pub trait Pipe {
    fn send(&mut self, data: &[u8]) -> core::result::Result<(), UsbError>;
    /// Returns how many bytes came.
    fn receive(&mut self, out: &mut [u8]) -> core::result::Result<usize, UsbError>;
    /// An endpoint refused to go on (`input`: the one that receives).
    fn unblock(&mut self, input: bool) -> core::result::Result<(), UsbError>;
    /// Starts the exchange again from nothing.
    fn reset(&mut self) -> core::result::Result<(), UsbError>;
    fn pause_ms(&mut self, ms: u64);
    /// Largest transfer.
    fn most(&self) -> usize;
}

enum Data<'a> {
    None,
    In(&'a mut [u8]),
    Out(&'a [u8]),
}

const TEST_READY: u8 = 0x00;
const REQUEST_SENSE: u8 = 0x03;
const INQUIRY: u8 = 0x12;
const MODE_SENSE: u8 = 0x1A;
const READ_CAPACITY: u8 = 0x25;
const READ: u8 = 0x28;
const WRITE: u8 = 0x2A;
const SYNCHRONIZE: u8 = 0x35;
const LONG_COMMAND: u8 = 0x9E;
const READ_CAPACITY_16: u8 = 0x10;

const COMMAND_SIGN: u32 = 0x4342_5355;
const STATUS_SIGN: u32 = 0x5342_5355;

/// Completion code of the controller when a device refuses.
const STALL: UsbError = UsbError::Failed(6);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// The device or the cable.
    Usb(UsbError),
    /// The command, with the key and the code that say why.
    Command { key: u8, code: u8 },
}

pub struct Stick<P: Pipe> {
    pub pipe: P,
    unit: u8,
    tag: u32,
    block: usize,
    blocks: u64,
    is_read_only: bool,
}

fn big32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn little32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

impl<P: Pipe> Stick<P> {
    /// Finds out what this device is. A card reader has one unit for each slot: the first one with a card
    /// is used.
    pub fn open(pipe: P, last_unit: u8) -> Result<Self> {
        let mut stick = Self { pipe, unit: 0, tag: 0, block: 0, blocks: 0, is_read_only: false };
        for unit in 0..=last_unit.min(7) {
            stick.unit = unit;
            if stick.start().is_ok() {
                return Ok(stick);
            }
        }
        Err(Error::Io)
    }

    fn start(&mut self) -> core::result::Result<(), Refusal> {
        const NO_CARD: u8 = 0x3A;
        const READY_TRIES: u32 = 50;
        let refused = Refusal::Usb(UsbError::Unsupported);
        let mut about = [0u8; 36];
        self.run(&[INQUIRY, 0, 0, 0, 36, 0], Data::In(&mut about))?;
        const DISK: u8 = 0;
        if about[0] & 0x1F != DISK {
            return Err(refused);
        }
        // It may have to start turning, and says so. The first refusal only tells that it was just plugged in.
        let mut tries = 0;
        while let Err(why) = self.run(&[TEST_READY, 0, 0, 0, 0, 0], Data::None) {
            tries += 1;
            if tries == READY_TRIES || matches!(why, Refusal::Usb(_) | Refusal::Command { code: NO_CARD, .. }) {
                return Err(why);
            }
            self.pipe.pause_ms(100);
        }
        let mut size = [0u8; 8];
        self.run(&[READ_CAPACITY, 0, 0, 0, 0, 0, 0, 0, 0, 0], Data::In(&mut size))?;
        let (mut last, mut block) = (u64::from(big32(&size)), big32(&size[4..]));
        if last == u64::from(u32::MAX) {
            let mut long = [0u8; 32];
            let command = [LONG_COMMAND, READ_CAPACITY_16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0];
            self.run(&command, Data::In(&mut long))?;
            (last, block) = (u64::from(big32(&long)) << 32 | u64::from(big32(&long[4..])), big32(&long[8..]));
        }
        // READ(10) reaches 2 TiB with blocks of 512 bytes: nothing larger is used.
        if !matches!(block, 512 | 1024 | 2048 | 4096) || last == 0 || last >= u64::from(u32::MAX) {
            return Err(refused);
        }
        (self.block, self.blocks) = (block as usize, last + 1);
        // Some do not know this one: they have no switch either.
        let mut mode = [0u8; 4];
        let is_known = self.run(&[MODE_SENSE, 0, 0x3F, 0, 4, 0], Data::In(&mut mode)).is_ok();
        self.is_read_only = is_known && mode[2] & 0x80 != 0;
        Ok(())
    }

    /// Runs a command, and asks why if it is refused.
    fn run(&mut self, command: &[u8], data: Data) -> core::result::Result<(), Refusal> {
        let is_read = matches!(data, Data::In(_));
        let expected = match &data {
            Data::None => 0,
            Data::In(out) => out.len(),
            Data::Out(data) => data.len(),
        };
        match self.exchange(command, data) {
            // The answer may be shorter when it says so; a block of a file may not.
            Ok((true, got)) if got == expected || is_read && !matches!(command[0], READ) && got > 0 => Ok(()),
            Ok((true, _)) => Err(Refusal::Usb(UsbError::BadAnswer)),
            Ok((false, _)) => {
                let mut sense = [0u8; 18];
                match self.exchange(&[REQUEST_SENSE, 0, 0, 0, 18, 0], Data::In(&mut sense)) {
                    Ok((true, _)) => Err(Refusal::Command { key: sense[2] & 0xF, code: sense[12] }),
                    Ok((false, _)) => Err(Refusal::Command { key: 0, code: 0 }),
                    Err(error) => self.give_up(error),
                }
            }
            Err(error) => self.give_up(error),
        }
    }

    fn give_up(&mut self, error: UsbError) -> core::result::Result<(), Refusal> {
        // If even this fails, the next command will say it.
        let _ = self.pipe.reset();
        Err(Refusal::Usb(error))
    }

    /// One command. Returns whether it was accepted, and how many bytes of data were exchanged.
    fn exchange(&mut self, command: &[u8], data: Data) -> core::result::Result<(bool, usize), UsbError> {
        self.tag = self.tag.wrapping_add(1);
        let (size, input) = match &data {
            Data::None => (0, false),
            Data::In(out) => (out.len(), true),
            Data::Out(data) => (data.len(), false),
        };
        let mut wrapper = [0u8; 31];
        wrapper[..4].copy_from_slice(&COMMAND_SIGN.to_le_bytes());
        wrapper[4..8].copy_from_slice(&self.tag.to_le_bytes());
        wrapper[8..12].copy_from_slice(&(size as u32).to_le_bytes());
        wrapper[12] = u8::from(input) << 7;
        wrapper[13] = self.unit;
        wrapper[14] = command.len() as u8;
        wrapper[15..15 + command.len()].copy_from_slice(command);
        self.pipe.send(&wrapper)?;
        let mut moved = 0;
        let done = match data {
            Data::None => Ok(()),
            Data::In(out) => self.pipe.receive(out).map(|got| moved = got),
            Data::Out(data) => self.pipe.send(data).map(|()| moved = data.len()),
        };
        match done {
            // It has less to say than asked, or refuses the rest: the status tells which.
            Err(STALL) => self.pipe.unblock(input)?,
            done => done?,
        }
        let mut status = [0u8; 13];
        let got = match self.pipe.receive(&mut status) {
            Err(STALL) => {
                self.pipe.unblock(true)?;
                self.pipe.receive(&mut status)?
            }
            got => got?,
        };
        if got != status.len() || little32(&status) != STATUS_SIGN || little32(&status[4..]) != self.tag {
            return Err(UsbError::BadAnswer);
        }
        let left = little32(&status[8..]) as usize;
        match status[12] {
            0 => Ok((true, moved.min(size.saturating_sub(left)))),
            1 => Ok((false, 0)),
            _ => Err(UsbError::BadAnswer),
        }
    }

    fn move_blocks(&mut self, code: u8, block: u64, size: usize, mut step: impl FnMut(&mut Self, &[u8; 10], core::ops::Range<usize>) -> core::result::Result<(), Refusal>) -> Result<()> {
        let count = size / self.block;
        if size % self.block != 0 || block.checked_add(count as u64).is_none_or(|end| end > self.blocks) {
            return Err(Error::Damaged);
        }
        let most = (self.pipe.most() / self.block).max(1);
        let mut done = 0;
        while done < count {
            let part = most.min(count - done);
            let at = (block + done as u64) as u32;
            let mut command = [0u8; 10];
            command[0] = code;
            command[2..6].copy_from_slice(&at.to_be_bytes());
            command[7..9].copy_from_slice(&(part as u16).to_be_bytes());
            let range = done * self.block..(done + part) * self.block;
            // Once more: a stick that was busy, or a transfer that was cut.
            if step(self, &command, range.clone()).is_err() {
                step(self, &command, range).map_err(|_| Error::Io)?;
            }
            done += part;
        }
        Ok(())
    }
}

impl<P: Pipe> Disk for Stick<P> {
    fn block_size(&self) -> usize {
        self.block
    }

    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, block: u64, out: &mut [u8]) -> Result<()> {
        self.move_blocks(READ, block, out.len(), |stick, command, range| stick.run(command, Data::In(&mut out[range])))
    }

    fn write(&mut self, block: u64, data: &[u8]) -> Result<()> {
        if self.is_read_only {
            return Err(Error::ReadOnly);
        }
        self.move_blocks(WRITE, block, data.len(), |stick, command, range| stick.run(command, Data::Out(&data[range])))
    }

    fn flush(&mut self) -> Result<()> {
        const NOT_KNOWN: u8 = 0x05;
        match self.run(&[SYNCHRONIZE, 0, 0, 0, 0, 0, 0, 0, 0, 0], Data::None) {
            // No memory of its own: everything is there already.
            Ok(()) | Err(Refusal::Command { key: NOT_KNOWN, .. }) => Ok(()),
            Err(_) => Err(Error::Io),
        }
    }

    fn is_read_only(&self) -> bool {
        self.is_read_only
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    /// A stick as they are sold: it follows the specification, except for the fault it is asked for.
    struct Fake {
        disk: Vec<u8>,
        block: usize,
        command: Option<([u8; 16], usize, u32, bool)>,
        waiting: Vec<u8>,
        blocked: [bool; 2],
        sense: (u8, u8),
        fault: Fault,
        /// Commands before the fault.
        before: u32,
        resets: u32,
        not_ready: u32,
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Fault {
        None,
        StallData,
        StallStatus,
        WrongTag,
        ShortStatus,
        Silent,
        PhaseError,
        ShortData,
        Refused,
    }

    impl Fake {
        fn new(blocks: usize, block: usize) -> Self {
            Self { disk: (0..blocks * block).map(|i| (i * 7 / 3) as u8).collect(), block, command: None, waiting: Vec::new(), blocked: [false; 2], sense: (6, 0x28), fault: Fault::None, before: 0, resets: 0, not_ready: 2 }
        }

        fn due(&mut self) -> Fault {
            if self.fault != Fault::None && self.before == 0 {
                return core::mem::replace(&mut self.fault, Fault::None);
            }
            self.before = self.before.saturating_sub(1);
            Fault::None
        }

        fn status(&mut self, tag: u32, left: usize, status: u8) {
            self.waiting.extend(STATUS_SIGN.to_le_bytes());
            self.waiting.extend(tag.to_le_bytes());
            self.waiting.extend((left as u32).to_le_bytes());
            self.waiting.push(status);
        }
    }

    impl Pipe for &mut Fake {
        fn send(&mut self, data: &[u8]) -> core::result::Result<(), UsbError> {
            if self.blocked[0] {
                return Err(STALL);
            }
            if let Some((command, size, tag, _)) = self.command.take() {
                assert_eq!((command[0], data.len()), (WRITE, size));
                let at = big32(&command[2..]) as usize * self.block;
                match self.due() {
                    Fault::StallData => {
                        self.blocked[0] = true;
                        self.sense = (3, 0x0C);
                        self.status(tag, size, 1);
                        return Err(STALL);
                    }
                    Fault::Silent => return Err(UsbError::Timeout),
                    Fault::PhaseError => self.status(tag, 0, 2),
                    Fault::WrongTag => self.status(tag ^ 1, 0, 0),
                    Fault::ShortData => self.status(tag, 512, 0),
                    _ => {
                        self.disk[at..at + size].copy_from_slice(data);
                        self.status(tag, 0, 0);
                    }
                }
                return Ok(());
            }
            assert_eq!((data.len(), little32(data)), (31, COMMAND_SIGN));
            let (tag, size) = (little32(&data[4..]), little32(&data[8..]) as usize);
            let mut command = [0u8; 16];
            command.copy_from_slice(&data[15..31]);
            let mut answer: Vec<u8> = match command[0] {
                TEST_READY if self.not_ready > 0 => {
                    self.not_ready -= 1;
                    self.sense = (2, 4);
                    self.status(tag, 0, 1);
                    return Ok(());
                }
                TEST_READY | SYNCHRONIZE => Vec::new(),
                REQUEST_SENSE => {
                    let mut sense = std::vec![0u8; 18];
                    (sense[2], sense[12]) = core::mem::replace(&mut self.sense, (0, 0));
                    sense
                }
                INQUIRY => std::vec![0u8; 36],
                MODE_SENSE => std::vec![3, 0, 0, 0],
                READ_CAPACITY => {
                    let last = (self.disk.len() / self.block - 1) as u32;
                    [last.to_be_bytes(), (self.block as u32).to_be_bytes()].concat()
                }
                READ => {
                    let at = big32(&command[2..]) as usize * self.block;
                    self.disk[at..at + size].to_vec()
                }
                WRITE => {
                    self.command = Some((command, size, tag, false));
                    return Ok(());
                }
                other => panic!("command {other:#x}"),
            };
            let fault = if command[0] == READ { self.due() } else { Fault::None };
            match fault {
                Fault::Refused | Fault::StallData => {
                    self.sense = (3, 0x11);
                    self.blocked[1] = true;
                    self.status(tag, size, 1);
                }
                Fault::StallStatus => {
                    self.waiting = answer;
                    self.command = Some((command, usize::MAX, tag, true));
                }
                Fault::WrongTag => {
                    self.waiting = answer;
                    self.status(tag ^ 1, 0, 0);
                }
                Fault::ShortStatus => {
                    self.waiting = answer;
                    self.waiting.extend([1, 2, 3]);
                }
                Fault::Silent => return Err(UsbError::Timeout),
                Fault::PhaseError => {
                    self.waiting = answer;
                    self.status(tag, 0, 2);
                }
                Fault::ShortData => {
                    let left = size / 2;
                    answer.truncate(size - left);
                    self.waiting = answer;
                    self.status(tag, left, 0);
                }
                Fault::None => {
                    let left = size - answer.len();
                    self.waiting = answer;
                    self.status(tag, left, 0);
                }
            }
            Ok(())
        }

        fn receive(&mut self, out: &mut [u8]) -> core::result::Result<usize, UsbError> {
            if self.blocked[1] {
                return Err(STALL);
            }
            if self.waiting.is_empty() {
                if let Some((_, usize::MAX, tag, true)) = self.command.take() {
                    // The first question about the status is refused.
                    self.blocked[1] = true;
                    self.status(tag, 0, 0);
                    return Err(STALL);
                }
                return Err(UsbError::Timeout);
            }
            // The status is its own transfer.
            let data = self.waiting.len().saturating_sub(13);
            let size = if out.len() == 13 { self.waiting.len().min(13) } else { data.min(out.len()) };
            out[..size].copy_from_slice(&self.waiting[..size]);
            self.waiting.drain(..size);
            Ok(size)
        }

        fn unblock(&mut self, input: bool) -> core::result::Result<(), UsbError> {
            self.blocked[usize::from(input)] = false;
            Ok(())
        }

        fn reset(&mut self) -> core::result::Result<(), UsbError> {
            (self.blocked, self.command) = ([false; 2], None);
            self.waiting.clear();
            self.resets += 1;
            Ok(())
        }

        fn pause_ms(&mut self, _: u64) {}

        fn most(&self) -> usize {
            64 * 1024
        }
    }

    #[test]
    fn blocks_go_there_and_back() {
        for block in [512, 4096] {
            let mut fake = Fake::new(1000, block);
            let content = fake.disk.clone();
            let mut stick = Stick::open(&mut fake, 0).unwrap();
            assert_eq!((stick.block_size(), stick.blocks(), stick.is_read_only()), (block, 1000, false));
            let mut out = std::vec![0; 300 * block];
            stick.read(5, &mut out).unwrap();
            assert!(out[..] == content[5 * block..305 * block]);
            let new: Vec<u8> = (0..200 * block).map(|i| (i % 249) as u8).collect();
            stick.write(700, &new).unwrap();
            stick.flush().unwrap();
            assert_eq!(stick.read(999, &mut std::vec![0; 2 * block]), Err(Error::Damaged));
            assert_eq!(stick.write(1000, &std::vec![0; block]), Err(Error::Damaged));
            assert!(fake.disk[700 * block..900 * block] == new[..] && fake.disk[..700 * block] == content[..700 * block]);
        }
    }

    /// Each fault once: the second try works. Never a wrong content taken for a good one.
    #[test]
    fn one_fault_is_forgiven_and_none_gives_a_wrong_content() {
        let faults = [Fault::StallData, Fault::StallStatus, Fault::WrongTag, Fault::ShortStatus, Fault::Silent, Fault::PhaseError, Fault::ShortData, Fault::Refused];
        for fault in faults {
            let mut fake = Fake::new(400, 512);
            let content = fake.disk.clone();
            let mut stick = Stick::open(&mut fake, 0).unwrap();
            stick.pipe.fault = fault;
            stick.pipe.before = 1;
            let mut out = std::vec![0; 300 * 512];
            stick.read(1, &mut out).unwrap_or_else(|error| panic!("{fault:?}: {error:?}"));
            assert!(out[..] == content[512..301 * 512], "{fault:?}");
            assert_eq!(stick.pipe.fault, Fault::None);
            stick.pipe.fault = fault;
            stick.pipe.before = 1;
            let new = std::vec![0x5A; 300 * 512];
            stick.write(1, &new).unwrap_or_else(|error| panic!("{fault:?}: {error:?}"));
            assert!(fake.disk[512..301 * 512] == new[..], "{fault:?}");
        }
    }

    #[test]
    fn a_reader_without_a_card_is_refused_at_once() {
        let mut fake = Fake::new(400, 512);
        fake.not_ready = u32::MAX;
        assert!(Stick::open(&mut fake, 0).is_err());
        assert!(fake.resets < 3);
    }
}
