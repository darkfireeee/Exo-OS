//! Canonical ExoNet V5 BSD-socket RPC (`net_bridge` ↔ `network_server`) and
//! Ring 1 NIC driver control-plane (`e1000`, `virtio_net`, `loopback` ↔ `network_server`) wire types.

use crate::ip::Ip;
use crate::ipc::{IPC_ENVELOPE_SIZE, IPC_HEADER_SIZE, IPC_INLINE_PAYLOAD_SIZE};

pub const NET_OP_OPEN: u32 = 0x4E00;
pub const NET_OP_CONNECT: u32 = 0x4E01;
pub const NET_OP_BIND: u32 = 0x4E02;
pub const NET_OP_LISTEN: u32 = 0x4E03;
pub const NET_OP_ACCEPT: u32 = 0x4E04;
pub const NET_OP_SENDTO: u32 = 0x4E05;
pub const NET_OP_RECVFROM: u32 = 0x4E06;
pub const NET_OP_SENDMSG: u32 = 0x4E07;
pub const NET_OP_RECVMSG: u32 = 0x4E08;
pub const NET_OP_SHUTDOWN: u32 = 0x4E09;
pub const NET_OP_GETSOCKNAME: u32 = 0x4E0A;
pub const NET_OP_SOCKETPAIR: u32 = 0x4E0B;
pub const NET_OP_SETSOCKOPT: u32 = 0x4E0C;
pub const NET_OP_GETSOCKOPT: u32 = 0x4E0D;
pub const NET_OP_CLOSE: u32 = 0x4E0E;
pub const NET_OP_GETPEERNAME: u32 = 0x4E0F;
pub const NET_OP_HANDSHAKE: u32 = 0x4E10;
pub const NET_OP_POLL: u32 = 0x4E11;

pub const NET_FLAG_USE_DATA_WINDOW: u32 = 0x8000_0000;
pub const NET_DATA_WINDOW_SIZE: usize = 65536;

pub const NET_CTRL_DRIVER_INIT: u32 = 0x4F00;
pub const NET_CTRL_MAC_QUERY: u32 = 0x4F02;
pub const NET_CTRL_MAC_REPLY: u32 = 0x4F03;
pub const NET_CTRL_RX_READY: u32 = 0x4F04;
pub const NET_CTRL_TX_SUBMIT: u32 = 0x4F05;

/// Wakes `network_server`: a link has changed ([`crate::link::Links::ring`]).
pub const LINK_BELL: &[u8] = b"link";

pub const NET_CALL_MAGIC: u32 = 0x4558_4F43;

/// Header of a call: magic, size, cookie, endpoint of the answer.
const CALL_HEADER_SIZE: usize = 24;
/// Bytes of a program that fit in the message itself.
pub const NET_INLINE_DATA_MAX: usize = IPC_ENVELOPE_SIZE - CALL_HEADER_SIZE - core::mem::size_of::<NetMsg>();

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NetMsg {
    pub opcode: u32,
    pub sender_pid: u32,
    pub fd: u32,
    pub _pad0: u32,
    pub arg1: u64,
    pub arg2: u64,
    pub arg3: u32,
    pub arg4: u32,
    /// Network policy subject of the caller, stamped by the kernel bridge from the
    /// caller's executable identity (`netpolicy::subject_from_image`). `0` = none.
    pub subject: u64,
    /// The one that the caller names. [`Ip::ANY`]: none.
    pub addr: Ip,
}

const _: () = assert!(core::mem::size_of::<NetMsg>() == 64);

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NetReply {
    pub status: i64,
    /// For a socket: its number (0..8), an address (8..24) and its port (24..26).
    pub payload: [u8; 40],
}

impl NetReply {
    #[inline]
    pub const fn ok(status: i64) -> Self {
        Self {
            status,
            payload: [0; 40],
        }
    }

    #[inline]
    pub const fn error(status: i64) -> Self {
        Self {
            status,
            payload: [0; 40],
        }
    }

    #[inline]
    pub fn with_u64(mut self, offset: usize, value: u64) -> Self {
        self.payload[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        self
    }

    #[inline]
    pub fn with_u32(mut self, offset: usize, value: u32) -> Self {
        self.payload[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        self
    }

    #[inline]
    pub fn with_u16(mut self, offset: usize, value: u16) -> Self {
        self.payload[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        self
    }

    /// Answer about a socket.
    #[inline]
    pub fn socket(status: i64, handle: u32, addr: Ip, port: u16) -> Self {
        let mut reply = Self::ok(status).with_u64(0, handle.into()).with_u16(24, port);
        reply.payload[8..24].copy_from_slice(&addr.0);
        reply
    }

    /// Adds that the bytes of this connection go by link `number`: see [`crate::link`].
    #[inline]
    pub fn with_link(self, number: usize) -> Self {
        self.with_u32(28, number as u32 + 1)
    }

    /// Number of the link of [`Self::with_link`].
    #[inline]
    pub fn link(&self) -> Option<usize> {
        let mut number = [0; 4];
        number.copy_from_slice(&self.payload[28..32]);
        (u32::from_le_bytes(number) as usize).checked_sub(1).filter(|&number| number < crate::link::LINKS)
    }

    /// The address and the port of [`Self::socket`].
    #[inline]
    pub fn endpoint(&self) -> (Ip, u16) {
        let mut addr = Ip::ANY;
        addr.0.copy_from_slice(&self.payload[8..24]);
        (addr, u16::from_le_bytes([self.payload[24], self.payload[25]]))
    }
}

const _: () = assert!(core::mem::size_of::<NetReply>() == 48);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DriverInitMsg {
    pub opcode: u32,
    pub pool_count: u32,
    pub rx_base_iova: u64,
    pub tx_base_iova: u64,
    pub hdr_size: u32,
    pub _pad: u32,
}

const _: () = assert!(core::mem::size_of::<DriverInitMsg>() == 32);

/// A buffer and the size of its packet.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PacketRef {
    pub buffer: u16,
    pub len: u16,
}

/// What `network_server` and the driver of a card tell each other. Each message wakes whoever gets it, so that it says
/// as much as possible, and what can wait goes with the next one.
///
/// - [`NET_CTRL_RX_READY`], from the driver: packets that have come, and buffers whose packet has left.
/// - [`NET_CTRL_TX_SUBMIT`], to the driver: packets to send, and buffers that the card can fill again.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PacketsMsg {
    pub opcode: u32,
    packet_count: u32,
    packets: [PacketRef; Self::PACKETS],
    free_count: u32,
    free: [u16; Self::FREE],
}

const _: () = assert!(core::mem::size_of::<PacketsMsg>() == 188);
const _: () = assert!(core::mem::size_of::<PacketsMsg>() <= IPC_INLINE_PAYLOAD_SIZE);

impl PacketsMsg {
    pub const PACKETS: usize = 30;
    pub const FREE: usize = 28;
    /// Free buffers alone are worth a message from this number on. The smallest ring of a card has 64 buffers.
    pub const FREE_AT_ONCE: usize = 16;

    pub const fn new(opcode: u32) -> Self {
        let packets = [PacketRef { buffer: 0, len: 0 }; Self::PACKETS];
        Self { opcode, packet_count: 0, packets, free_count: 0, free: [0; Self::FREE] }
    }

    /// The packets, whatever the other side has written.
    pub fn packets(&self) -> &[PacketRef] {
        &self.packets[..Self::PACKETS.min(self.packet_count as usize)]
    }

    /// The free buffers, as above.
    pub fn free(&self) -> &[u16] {
        &self.free[..Self::FREE.min(self.free_count as usize)]
    }

    /// `false`: there is no room.
    #[must_use]
    pub fn add_packet(&mut self, buffer: u16, len: u16) -> bool {
        let Some(place) = self.packets.get_mut(self.packet_count as usize) else { return false };
        *place = PacketRef { buffer, len };
        self.packet_count += 1;
        true
    }

    /// `false`: there is no room.
    #[must_use]
    pub fn add_free(&mut self, buffer: u16) -> bool {
        let Some(place) = self.free.get_mut(self.free_count as usize) else { return false };
        *place = buffer;
        self.free_count += 1;
        true
    }

    pub fn is_empty(&self) -> bool {
        self.packet_count == 0 && self.free_count == 0
    }

    /// Whether the other side needs it now.
    pub fn is_urgent(&self) -> bool {
        self.packet_count != 0 || self.free_count as usize >= Self::FREE_AT_ONCE
    }
}

/// For the drivers: what waits for the next message to `network_server`.
pub struct Outbox(PacketsMsg);

impl Outbox {
    pub const fn new() -> Self {
        Self(PacketsMsg::new(NET_CTRL_RX_READY))
    }

    /// A packet that has come.
    pub fn packet(&mut self, buffer: u16, len: u16, mut send: impl FnMut(&PacketsMsg)) {
        while !self.0.add_packet(buffer, len) {
            send(&core::mem::replace(self, Self::new()).0);
        }
    }

    /// A buffer whose packet has left.
    pub fn free(&mut self, buffer: u16, mut send: impl FnMut(&PacketsMsg)) {
        while !self.0.add_free(buffer) {
            send(&core::mem::replace(self, Self::new()).0);
        }
    }

    /// Nothing more comes for now.
    pub fn flush(&mut self, send: impl FnOnce(&PacketsMsg)) {
        if self.0.is_urgent() {
            send(&core::mem::replace(self, Self::new()).0);
        }
    }

    /// `network_server` starts again, and has all its buffers: given back, they would be used twice.
    pub fn forget(&mut self) {
        *self = Self::new();
    }
}

impl Default for Outbox {
    fn default() -> Self {
        Self::new()
    }
}

/// For the drivers: packets to send that wait for a place in the ring of the card. All the buffers of
/// `network_server` fit in it.
pub struct Waiting {
    packets: [PacketRef; Self::SIZE],
    first: usize,
    count: usize,
}

impl Waiting {
    const SIZE: usize = 256;

    pub const fn new() -> Self {
        Self { packets: [PacketRef { buffer: 0, len: 0 }; Self::SIZE], first: 0, count: 0 }
    }

    /// `false`: there is no room, which only happens if a buffer is given twice.
    #[must_use]
    pub fn add(&mut self, packet: PacketRef) -> bool {
        if self.count == Self::SIZE {
            return false;
        }
        self.packets[(self.first + self.count) % Self::SIZE] = packet;
        self.count += 1;
        true
    }

    /// The next one, that stays there until [`Self::pass`].
    pub fn first(&self) -> Option<PacketRef> {
        (self.count != 0).then(|| self.packets[self.first])
    }

    pub fn pass(&mut self) {
        if self.count != 0 {
            (self.first, self.count) = ((self.first + 1) % Self::SIZE, self.count - 1);
        }
    }

    pub fn forget(&mut self) {
        (self.first, self.count) = (0, 0);
    }
}

impl Default for Waiting {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// All that goes in comes out once, in order, whatever the mix, and few messages are needed.
    #[test]
    fn nothing_is_lost_or_told_twice() {
        let mut outbox = Outbox::new();
        let (mut packets, mut free, mut messages) = (Vec::new(), Vec::new(), 0);
        let mut told = |message: &PacketsMsg| {
            assert!(message.opcode == NET_CTRL_RX_READY && !message.is_empty());
            packets.extend(message.packets().iter().map(|packet| (packet.buffer, packet.len)));
            free.extend_from_slice(message.free());
            messages += 1;
        };
        let mut seed = 1u32;
        let (mut came, mut left) = (0u16, 0u16);
        for _ in 0..5000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            match seed >> 29 {
                0 => outbox.flush(&mut told),
                1..=4 => {
                    outbox.packet(came, came ^ 7, &mut told);
                    came += 1;
                }
                _ => {
                    outbox.free(left, &mut told);
                    left += 1;
                }
            }
        }
        (0..16).for_each(|i| outbox.free(left + i, &mut told));
        outbox.flush(&mut told);
        assert!(packets.iter().copied().eq((0..came).map(|i| (i, i ^ 7))));
        assert!(free.iter().copied().eq(0..left + 16));
        assert!(messages < 800, "{messages}");
    }

    #[test]
    fn a_few_free_buffers_wait_and_a_packet_does_not() {
        let mut outbox = Outbox::new();
        let mut count = 0;
        (0..15).for_each(|i| outbox.free(i, |_| count += 1));
        outbox.flush(|_| count += 1);
        assert_eq!(count, 0);
        outbox.packet(3, 60, |_| count += 1);
        outbox.flush(|message| {
            assert_eq!((message.packets().len(), message.free().len()), (1, 15));
            count += 1;
        });
        assert_eq!(count, 1);
        // Those of a server that has started again are its own already.
        outbox.free(7, |_| count += 1);
        outbox.forget();
        (0..16).for_each(|i| outbox.free(100 + i, |_| count += 1));
        outbox.flush(|message| assert!(message.free().len() == 16 && !message.free().contains(&7)));
    }

    /// The other side can write anything.
    #[test]
    fn wrong_counts_are_not_believed() {
        let mut message = PacketsMsg::new(NET_CTRL_TX_SUBMIT);
        (message.packet_count, message.free_count) = (u32::MAX, 29);
        assert_eq!((message.packets().len(), message.free().len()), (PacketsMsg::PACKETS, PacketsMsg::FREE));
        assert!(!message.add_packet(1, 60) && !message.add_free(1));
    }

    #[test]
    fn packets_wait_in_order_for_the_card() {
        let mut waiting = Waiting::new();
        let packet = |i: usize| PacketRef { buffer: i as u16, len: 60 };
        for turn in 0..5 {
            assert!((0..256).all(|i| waiting.add(packet(turn + i))));
            assert!(!waiting.add(packet(9)));
            // A card that takes one in two times.
            for i in 0..256 {
                assert_eq!((waiting.first(), waiting.first()), (Some(packet(turn + i)), Some(packet(turn + i))));
                waiting.pass();
            }
            assert_eq!(waiting.first(), None);
            waiting.pass();
            assert!(waiting.add(packet(1)));
            waiting.pass();
        }
        assert!(waiting.add(packet(1)));
        waiting.forget();
        assert_eq!(waiting.first(), None);
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MacReplyMsg {
    pub opcode: u32,
    pub mac: [u8; 6],
    pub _pad: [u8; 2],
}

const _: () = assert!(core::mem::size_of::<MacReplyMsg>() == 12);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DriverCtrlMsg {
    pub sender_pid: u32,
    pub msg_type: u32,
    pub payload: [u8; IPC_INLINE_PAYLOAD_SIZE],
}

impl DriverCtrlMsg {
    #[inline(always)]
    pub const fn zeroed() -> Self {
        Self {
            sender_pid: 0,
            msg_type: 0,
            payload: [0; IPC_INLINE_PAYLOAD_SIZE],
        }
    }
}

const _: () = assert!(core::mem::size_of::<DriverCtrlMsg>() == IPC_ENVELOPE_SIZE);
const _: () = assert!(core::mem::offset_of!(DriverCtrlMsg, payload) == IPC_HEADER_SIZE);
