//! Packets from this machine to itself. They stay where they were written until they have been read.

use core::cell::UnsafeCell;
use smoltcp::phy::{Checksum, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;

/// The largest packet of IP: the cost of one hardly depends on its size.
pub const LOOPBACK_MTU: usize = 65_535;
const LOOPBACK_RING_LEN: usize = 64;
const _: () = assert!(LOOPBACK_RING_LEN.is_power_of_two());

/// One place for each packet of the queue, and a last one for those that do not fit.
struct Places([UnsafeCell<[u8; LOOPBACK_MTU]>; LOOPBACK_RING_LEN + 1]);

// SAFETY: only used under NETWORK_SERVICE. A place is written by the token that has just taken it, and read by the
// one that gives it back.
unsafe impl Sync for Places {}

static PLACES: Places = Places([const { UnsafeCell::new([0; LOOPBACK_MTU]) }; LOOPBACK_RING_LEN + 1]);

pub struct LoopbackQueue {
    /// Place and size of the packets that wait, in the order in which they came.
    waiting: [(usize, usize); LOOPBACK_RING_LEN],
    head: usize,
    count: usize,
    /// The places that no packet has. The last one to be given back is the first one to be taken: most of the time, there
    /// are few packets, and the memory of the others is never used.
    free: [usize; LOOPBACK_RING_LEN],
}

impl LoopbackQueue {
    const fn new() -> Self {
        let mut free = [0; LOOPBACK_RING_LEN];
        let mut place = 0;
        while place < LOOPBACK_RING_LEN {
            free[place] = place;
            place += 1;
        }
        Self { waiting: [(0, 0); LOOPBACK_RING_LEN], head: 0, count: 0, free }
    }

    /// Takes a place for a packet of `len` bytes. `None` if there is none left.
    fn take_place(&mut self, len: usize) -> Option<usize> {
        if self.count >= LOOPBACK_RING_LEN || len > LOOPBACK_MTU {
            return None;
        }
        let place = self.free[LOOPBACK_RING_LEN - 1 - self.count];
        self.waiting[self.head.wrapping_add(self.count) & (LOOPBACK_RING_LEN - 1)] = (place, len);
        self.count += 1;
        Some(place)
    }

    /// Place and size of the next packet to come out.
    fn next(&self) -> Option<(usize, usize)> {
        (self.count != 0).then(|| self.waiting[self.head & (LOOPBACK_RING_LEN - 1)])
    }

    /// The next packet has been read: its place is free.
    fn give_back(&mut self) {
        let Some((place, _)) = self.next() else { return };
        self.head = self.head.wrapping_add(1);
        self.count -= 1;
        self.free[LOOPBACK_RING_LEN - 1 - self.count] = place;
    }

    /// The next packet to come out.
    pub fn first(&self) -> Option<&[u8]> {
        // SAFETY: nobody writes in the place of a packet that waits.
        self.next().map(|(place, len)| unsafe { &(&*PLACES.0[place].get())[..len] })
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }
}

pub struct LoopbackStorage {
    pub queue: UnsafeCell<LoopbackQueue>,
}

// SAFETY: only borrowed under NETWORK_SERVICE.
unsafe impl Sync for LoopbackStorage {}

pub static LOOPBACK_QUEUE: LoopbackStorage = LoopbackStorage {
    queue: UnsafeCell::new(LoopbackQueue::new()),
};

/// The queue, or one packet that is not in it.
#[derive(Default)]
pub struct LoopbackIpDevice<'g> {
    given: Option<Given<'g>>,
}

impl<'g> LoopbackIpDevice<'g> {
    /// Brings `packet`, and what is answered goes to the queue.
    pub const fn giving(packet: Given<'g>) -> Self {
        Self { given: Some(packet) }
    }
}

pub struct Given<'g>(pub &'g [u8]);

pub enum LoopbackRxToken<'g> {
    Given(Given<'g>),
    /// Place and size of the next packet of the queue.
    Queued(usize, usize),
}

pub struct LoopbackTxToken;

impl RxToken for LoopbackRxToken<'_> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        match self {
            Self::Given(packet) => f(packet.0),
            Self::Queued(place, size) => {
                // SAFETY: the place belongs to this packet until `give_back`: what `f` sends goes to others.
                let result = f(unsafe { &(&*PLACES.0[place].get())[..size] });
                // SAFETY: access serialized by NETWORK_SERVICE, and `f` has kept no reference to the queue.
                unsafe { &mut *LOOPBACK_QUEUE.queue.get() }.give_back();
                result
            }
        }
    }
}

impl TxToken for LoopbackTxToken {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        // SAFETY: access serialized by NETWORK_SERVICE.
        let place = unsafe { &mut *LOOPBACK_QUEUE.queue.get() }.take_place(len);
        // SAFETY: this place is for this packet only. The last one is for the packets that are lost.
        let bytes = unsafe { &mut *PLACES.0[place.unwrap_or(LOOPBACK_RING_LEN)].get() };
        f(&mut bytes[..len.min(LOOPBACK_MTU)])
    }
}

impl<'g> Device for LoopbackIpDevice<'g> {
    type RxToken<'a>
        = LoopbackRxToken<'g>
    where
        Self: 'a;
    type TxToken<'a>
        = LoopbackTxToken
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if let Some(packet) = self.given.take() {
            return Some((LoopbackRxToken::Given(packet), LoopbackTxToken));
        }
        // SAFETY: access serialized by NETWORK_SERVICE.
        let (place, size) = unsafe { &*LOOPBACK_QUEUE.queue.get() }.next()?;
        Some((LoopbackRxToken::Queued(place, size), LoopbackTxToken))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        // SAFETY: access serialized by NETWORK_SERVICE.
        let has_room = unsafe { &*LOOPBACK_QUEUE.queue.get() }.count < LOOPBACK_RING_LEN;
        has_room.then_some(LoopbackTxToken)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = LOOPBACK_MTU;
        caps.max_burst_size = Some(16);
        // The memory of this machine is not a cable. The other protocols have small packets, that programs also read
        // with their headers.
        caps.checksum.tcp = Checksum::None;
        caps
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    /// Packets of every size, in and out in turns that never match: each comes out once, whole and in order, and the
    /// answers written during a reading do not touch what is read.
    #[test]
    fn packets_stay_whole_until_they_are_read() {
        let mut device = LoopbackIpDevice::default();
        let (mut sent, mut read, mut lost) = (0u32, 0u32, 0);
        let size = |i: u32| 4 + (i as usize * 7919) % (LOOPBACK_MTU - 3);
        let mut waiting = std::collections::VecDeque::new();
        let mut write = |bytes: &mut [u8], i: u32| {
            bytes.fill(i as u8);
            bytes[..4].copy_from_slice(&i.to_le_bytes());
        };
        for turn in 0..4000u32 {
            for _ in 0..turn * 7 % 11 {
                match device.transmit(Instant::ZERO) {
                    Some(token) => {
                        token.consume(size(sent), |bytes| write(bytes, sent));
                        waiting.push_back(sent);
                        sent += 1;
                    }
                    None => assert_eq!(waiting.len(), LOOPBACK_RING_LEN),
                }
            }
            for _ in 0..turn * 5 % 9 {
                let Some((packet, answer)) = device.receive(Instant::ZERO) else {
                    assert!(waiting.is_empty());
                    break;
                };
                let expected = waiting.pop_front().unwrap();
                let was_full = waiting.len() + 1 == LOOPBACK_RING_LEN;
                packet.consume(|bytes| {
                    // The answer goes out before the packet is read to its end.
                    answer.consume(LOOPBACK_MTU, |bytes| write(bytes, sent));
                    assert_eq!(bytes[..4], expected.to_le_bytes());
                    assert!(bytes[4..].iter().all(|&byte| byte == expected as u8));
                });
                // A queue that is full loses the answer, not a packet that waits.
                if was_full { lost += 1 } else { waiting.push_back(sent) }
                sent += 1;
                read += 1;
            }
        }
        assert!(read > 5000 && lost > 10, "{read} read, {lost} lost");
    }
}
