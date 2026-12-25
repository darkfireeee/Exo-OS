//! A card made of memory: it checks the order in which it is prepared, and moves packets as the real ones do.

use super::*;
use crate::ring::{OWNED, RING_BYTES};
use core::ptr::NonNull;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const MAC: [u8; 6] = [0x00, 0xE0, 0x4C, 1, 2, 3];

struct Fake {
    memory: RefCell<Vec<u8>>,
    family: Family,
    /// It never ends its reset.
    is_stuck: bool,
    was_reset: Cell<bool>,
    /// What was written, in order.
    writes: RefCell<Vec<(usize, u32)>>,
    waited_us: Cell<u64>,
}

#[derive(Clone)]
struct FakeRegisters(Rc<Fake>);

impl Fake {
    fn new(family: Family, version: u32) -> Rc<Self> {
        let mut memory = vec![0; 256];
        memory[..6].copy_from_slice(&MAC);
        // Left at work by the firmware, with a gate that is closed.
        memory[regs::COMMAND] = regs::RECEIVER_ON | regs::SENDER_ON;
        memory[regs::SEND_CONFIG..][..4].copy_from_slice(&(version << 20).to_le_bytes());
        memory[regs::MODE..][..2].copy_from_slice(&0x2061u16.to_le_bytes());
        memory[regs::MISC..][..4].copy_from_slice(&(1u32 << 19 | 1).to_le_bytes());
        Rc::new(Self {
            memory: RefCell::new(memory),
            family,
            is_stuck: false,
            was_reset: Cell::new(false),
            writes: RefCell::default(),
            waited_us: Cell::new(0),
        })
    }

    fn get(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.memory.borrow()[at..at + 4].try_into().unwrap())
    }

    fn set(&self, at: usize, value: u32, size: usize) {
        self.writes.borrow_mut().push((at, value));
        let is_command = at == regs::COMMAND;
        let mut memory = self.memory.borrow_mut();
        if is_command && value as u8 & regs::RESET != 0 {
            self.was_reset.set(true);
            memory[at] = if self.is_stuck { regs::RESET } else { 0 };
            return;
        }
        assert!(self.was_reset.get() || at == regs::INTERRUPTS_WANTED, "{at:#x} before the reset");
        match at {
            // Seen interrupts go away when they are written.
            regs::INTERRUPTS_SEEN => {
                let seen = u16::from_le_bytes(memory[at..at + 2].try_into().unwrap()) & !(value as u16);
                memory[at..at + 2].copy_from_slice(&seen.to_le_bytes());
                return;
            }
            regs::PHY | regs::PHY_BY_ADDRESS => return,
            _ => {}
        }
        memory[at..at + size].copy_from_slice(&value.to_le_bytes()[..size]);
    }
}

impl Registers for FakeRegisters {
    fn read8(&self, at: usize) -> u8 {
        self.0.memory.borrow()[at]
    }
    fn read16(&self, at: usize) -> u16 {
        u16::from_le_bytes(self.0.memory.borrow()[at..at + 2].try_into().unwrap())
    }
    fn read32(&self, at: usize) -> u32 {
        self.0.get(at)
    }
    fn write8(&self, at: usize, value: u8) {
        self.0.set(at, value.into(), 1);
    }
    fn write16(&self, at: usize, value: u16) {
        self.0.set(at, value.into(), 2);
    }
    fn write32(&self, at: usize, value: u32) {
        self.0.set(at, value, 4);
    }
    fn pause_us(&self, us: u32) {
        self.0.waited_us.set(self.0.waited_us.get() + u64::from(us));
    }
}

fn ring() -> (Ring, *mut [u32; 4]) {
    #[repr(align(256))]
    #[derive(Clone, Copy)]
    struct Line([u8; 256]);
    let lines = vec![Line([0; 256]); RING_BYTES / 256].leak();
    assert_eq!(lines[0].0[0], 0);
    let memory = NonNull::from(lines).cast::<u8>();
    // SAFETY: leaked memory, that only this ring and the fake card use, one after the other.
    (unsafe { Ring::new(memory, memory.as_ptr() as u64) }, memory.as_ptr().cast())
}

const POOL: Pool = Pool { received: 0x10_0000, sent: 0x90_0000, offset: 16, count: 256 };

/// The other side of the rings.
struct Hardware {
    fake: Rc<Fake>,
    receive: *mut [u32; 4],
    send: *mut [u32; 4],
    next: usize,
}

impl Hardware {
    fn slot(ring: *mut [u32; 4], i: usize) -> &'static mut [u32; 4] {
        // SAFETY: inside the leaked ring; the driver does not run at the same time.
        unsafe { &mut *ring.add(i) }
    }

    /// Fills the next slot, if the card has one. Returns its buffer.
    fn arrive(&mut self, size: usize, marks: u32) -> Option<u64> {
        let slot = Self::slot(self.receive, self.next);
        if slot[0] >> 31 == 0 {
            return None;
        }
        assert_eq!(slot[0] & 0x3FFF, 2048, "size of the buffer");
        let is_last = slot[0] >> 30 & 1;
        slot[0] = is_last << 30 | marks | size as u32;
        self.next = if is_last == 1 { 0 } else { self.next + 1 };
        Some(u64::from(slot[2]) | u64::from(slot[3]) << 32)
    }
}

fn started(family: Family, version: u32) -> (Card<FakeRegisters>, Hardware) {
    let fake = Fake::new(family, version);
    let ((receive, at_receive), (send, at_send)) = (ring(), ring());
    let mut card = Card::reset(FakeRegisters(fake.clone()), family).unwrap().start(receive, send).unwrap();
    assert_eq!(card.address(), MAC);
    card.use_pool(POOL);
    (card, Hardware { fake, receive: at_receive, send: at_send, next: 0 })
}

const WHOLE: u32 = FIRST | LAST;
const CARDS: [(Family, u32); 4] =
    [(Family::Fast, 0x74), (Family::Gigabit, 0x040), (Family::Gigabit, 0x480), (Family::Gigabit, 0x541)];

#[test]
fn every_card_is_ready_for_its_packets() {
    for (family, version) in CARDS {
        let (_, hardware) = started(family, version);
        let (fake, writes) = (&hardware.fake, hardware.fake.writes.borrow());
        assert_eq!(fake.family, family);
        assert_eq!(fake.get(regs::RECEIVE_RING), hardware.receive as u64 as u32);
        assert_eq!(fake.get(regs::RECEIVE_RING + 4), (hardware.receive as u64 >> 32) as u32);
        assert_eq!(fake.get(regs::SEND_RING), hardware.send as u64 as u32);
        assert_eq!(fake.memory.borrow()[regs::COMMAND], regs::RECEIVER_ON | regs::SENDER_ON);
        assert_eq!(fake.memory.borrow()[regs::LOCK], 0, "locked again");
        assert_eq!(fake.get(regs::INTERRUPTS_WANTED) as u16, INTERRUPTS);
        // The rings are known before the receiver runs, and its rules come after: it ignores them when it is off.
        let last = |at: usize| writes.iter().rposition(|write| write.0 == at).unwrap();
        assert!(last(regs::RECEIVE_RING) < last(regs::COMMAND) && last(regs::COMMAND) < last(regs::RECEIVE_CONFIG));
        let has_gate = version == 0x541;
        assert_eq!(fake.get(regs::MISC) >> 19 & 1 == 0, has_gate, "{version:#x}");
        let phy = [regs::PHY, regs::PHY_BY_ADDRESS].map(|at| writes.iter().any(|write| write.0 == at));
        assert_eq!(phy, [family == Family::Gigabit && !has_gate, has_gate]);
    }
}

#[test]
fn packets_come_in_order_and_buffers_go_back() {
    for (family, version) in CARDS {
        let (mut card, mut hardware) = started(family, version);
        assert_eq!(card.receive(), None);
        for i in 0..200usize {
            let buffer = hardware.arrive(60 + i + CHECKSUM, WHOLE).expect("a free buffer");
            let slot = (i % MAX_SLOTS) as u16;
            assert_eq!(buffer, POOL.received + u64::from(slot) * PAGE + 16);
            assert_eq!(card.receive(), Some((slot, 60 + i as u16)));
            assert_eq!(card.receive(), None);
            assert!(card.release(slot) && !card.release(slot), "once, not twice");
        }
        // Without any buffer back, the card stops at the end of the ring.
        let arrived = (0..100).filter(|_| hardware.arrive(100, WHOLE).is_some()).count();
        assert_eq!(arrived, MAX_SLOTS);
        let taken: Vec<_> = core::iter::from_fn(|| card.receive()).take(200).map(|(slot, _)| slot).collect();
        assert_eq!(taken.len(), MAX_SLOTS);
        // The network server gives them back in any order.
        assert!(taken.iter().rev().all(|&slot| card.release(slot)));
        assert!(hardware.arrive(100, WHOLE).is_some());
    }
}

#[test]
fn a_wrong_packet_is_dropped_and_its_buffer_serves_again() {
    for (family, version) in CARDS {
        let (mut card, mut hardware) = started(family, version);
        let error = 1 << if family == Family::Fast { 20 } else { 21 };
        let wrong = [(100, 0), (100, FIRST), (100, LAST), (100, WHOLE | error), (17, WHOLE), (0, WHOLE), (1523, WHOLE), (0x1FFF, WHOLE)];
        for (size, marks) in wrong {
            hardware.arrive(size, marks).unwrap();
            assert_eq!(card.receive(), None, "{size} {marks:#x}");
        }
        // Many times around the ring: no buffer is lost.
        for _ in 0..500 {
            hardware.arrive(9, WHOLE).expect("a free buffer");
            assert_eq!(card.receive(), None);
        }
        hardware.arrive(64, WHOLE).unwrap();
        assert!(matches!(card.receive(), Some((_, 60))));
        // A buffer that the card has, one that does not exist: nothing happens.
        assert!(!card.release(63) && !card.release(64) && !card.release(u16::MAX));
    }
}

#[test]
fn packets_leave_in_order() {
    let (mut card, hardware) = started(Family::Gigabit, 0x541);
    assert_eq!([card.send(1, 5), card.send(1, 1600)], [Sending::Refused; 2], "not a packet");
    for buffer in 0..MAX_SLOTS as u16 - 1 {
        assert_eq!(card.send(buffer * 3, 60 + buffer), Sending::Started);
    }
    assert_eq!(card.send(200, 60), Sending::Full);
    assert_eq!(card.sent(), None);
    for i in 0..500usize {
        let slot = Hardware::slot(hardware.send, i % MAX_SLOTS);
        assert_eq!(slot[0] >> 31, 1);
        assert_eq!(slot[0] >> 30 & 1 == 1, i % MAX_SLOTS == MAX_SLOTS - 1, "end of the ring");
        assert_eq!(slot[0] & WHOLE, WHOLE);
        let buffer = (u64::from(slot[2]) - POOL.sent - 16) / PAGE;
        slot[0] &= !(1 << 31);
        assert_eq!(card.sent(), Some(buffer as u16));
        assert_eq!(card.sent(), None);
        assert_eq!(card.send((i % 200) as u16, 100), Sending::Started);
    }
}

#[test]
fn only_reads_the_buffers_of_the_pool() {
    let (mut card, hardware) = started(Family::Fast, 0x74);
    for buffer in [POOL.count as u16, u16::MAX] {
        assert_eq!(card.send(buffer, 100), Sending::Refused, "buffer {buffer}");
    }
    assert_eq!(Hardware::slot(hardware.send, 0)[0] & OWNED, 0, "nothing was given to the card");
    assert_eq!(card.send(POOL.count as u16 - 1, 100), Sending::Started);
}

#[test]
fn a_card_that_does_not_work_is_left_alone() {
    let mut fake = Fake::new(Family::Fast, 0);
    Rc::get_mut(&mut fake).unwrap().is_stuck = true;
    assert_eq!(Card::reset(FakeRegisters(fake.clone()), Family::Fast).err(), Some(CardError::Stuck));
    assert!(fake.waited_us.get() <= 200_000);
    for wrong in [[0u8; 6], [0xFF; 6], [1, 0, 0, 0, 0, 1]] {
        let fake = Fake::new(Family::Fast, 0);
        fake.memory.borrow_mut()[..6].copy_from_slice(&wrong);
        let stopped = Card::reset(FakeRegisters(fake), Family::Fast).ok().unwrap();
        assert_eq!(stopped.start(ring().0, ring().0).err(), Some(CardError::NoAddress));
    }
    // A card that is gone answers `1` everywhere, and nobody writes to it any more.
    let (card, hardware) = started(Family::Fast, 0);
    hardware.fake.memory.borrow_mut().fill(0xFF);
    let writes = hardware.fake.writes.borrow().len();
    assert_eq!(card.causes(), u16::MAX);
    assert_eq!(hardware.fake.writes.borrow().len(), writes);
}

#[test]
fn a_new_pool_forgets_the_former_one() {
    let (mut card, mut hardware) = started(Family::Fast, 0);
    hardware.arrive(100, WHOLE).unwrap();
    let (slot, _) = card.receive().unwrap();
    assert_eq!(card.send(3, 100), Sending::Started);
    card.use_pool(Pool { received: 0x50_0000, sent: 0x60_0000, offset: 16, count: 10 });
    assert!(!card.release(slot), "a buffer of the former pool");
    assert_eq!((card.sent(), card.receive()), (None, None));
    hardware.next = 0;
    for i in 0..25 {
        let buffer = hardware.arrive(100, WHOLE).unwrap();
        assert_eq!(buffer, 0x50_0000 + (i % 10) * PAGE + 16);
        let (slot, _) = card.receive().unwrap();
        assert!(card.release(slot));
    }
}
