//! A computer that accepts a connection, and then lies about what it has received: pieces that make no sense, that were
//! never sent, or that change all the time (as in CVE-2019-11477), acknowledgements that go back, windows that close.
//! It may slow its own connection down. It must not stop this one, nor get a wrong byte.

use smoltcp::iface::{Config, Interface, SocketSet, SocketStorage};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{
    HardwareAddress, IpAddress, IpCidr, IpProtocol, Ipv4Address, Ipv4Packet, Ipv4Repr, TcpControl, TcpPacket, TcpRepr, TcpSeqNumber,
};
use std::collections::VecDeque;

const ME: Ipv4Address = Ipv4Address::new(10, 0, 0, 1);
const LIAR: Ipv4Address = Ipv4Address::new(10, 0, 0, 2);
const PORTS: (u16, u16) = (4000, 80);
const START: u32 = u32::MAX - 100_000;

struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_mul(0xD1B5_4A32_D192_ED03).wrapping_add(0x9E37_79B9).rotate_left(23);
        (self.0 >> 20) % end
    }
}

#[derive(Default)]
struct Card {
    received: VecDeque<Vec<u8>>,
    sent: Vec<Vec<u8>>,
}

struct Received(Vec<u8>);
struct Sending<'a>(&'a mut Vec<Vec<u8>>);

impl RxToken for Received {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Sending<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let result = f(&mut packet);
        self.0.push(packet);
        result
    }
}

impl Device for Card {
    type RxToken<'a> = Received;
    type TxToken<'a> = Sending<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Received, Sending<'_>)> {
        Some((Received(self.received.pop_front()?), Sending(&mut self.sent)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Sending<'_>> {
        Some(Sending(&mut self.sent))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        (capabilities.medium, capabilities.max_transmission_unit) = (Medium::Ip, 1500);
        capabilities.checksum = ChecksumCapabilities::ignored();
        capabilities
    }
}

fn byte(place: u64) -> u8 {
    (place as u32).wrapping_mul(0x9E37_79B1).to_be_bytes()[0]
}

fn packet(control: TcpControl, seq: u32, ack: u32, window: u16, sack: [Option<(u32, u32)>; 3]) -> Vec<u8> {
    let is_syn = control == TcpControl::Syn;
    let tcp = TcpRepr {
        src_port: PORTS.1,
        dst_port: PORTS.0,
        control,
        seq_number: TcpSeqNumber(seq as i32),
        ack_number: Some(TcpSeqNumber(ack as i32)),
        window_len: window,
        window_scale: is_syn.then_some(6),
        max_seg_size: is_syn.then_some(1460),
        sack_permitted: is_syn,
        sack_ranges: sack,
        timestamp: None,
        payload: &[],
    };
    let ip = Ipv4Repr { src_addr: LIAR, dst_addr: ME, next_header: IpProtocol::Tcp, payload_len: tcp.buffer_len(), hop_limit: 64 };
    let (mut bytes, none) = (vec![0; ip.buffer_len() + tcp.buffer_len()], ChecksumCapabilities::ignored());
    ip.emit(&mut Ipv4Packet::new_unchecked(&mut bytes[..]), &none);
    tcp.emit(&mut TcpPacket::new_unchecked(&mut bytes[20..]), &IpAddress::Ipv4(LIAR), &IpAddress::Ipv4(ME), &none);
    bytes
}

fn lies(seed: u64) -> (u64, u64) {
    let (mut random, mut card) = (Random(seed), Card::default());
    let mut iface = Interface::new(Config::new(HardwareAddress::Ip), &mut card, Instant::ZERO);
    iface.update_ip_addrs(|addresses| addresses.push(IpCidr::new(ME.into(), 24)).unwrap());
    let mut sockets = SocketSet::new(vec![SocketStorage::EMPTY].leak());
    let buffer = || tcp::SocketBuffer::new(vec![0; 256 * 1024].leak());
    let mut socket = tcp::Socket::new(buffer(), buffer());
    let control = [tcp::CongestionControl::Cubic, tcp::CongestionControl::Reno][seed as usize % 2];
    socket.set_congestion_control(control);
    let handle = sockets.add(socket);
    sockets.get_mut::<tcp::Socket>(handle).connect(iface.context(), (LIAR, PORTS.1), PORTS.0).unwrap();
    iface.poll(Instant::ZERO, &mut card, &mut sockets);
    let first = {
        let syn = card.sent.pop().unwrap();
        TcpPacket::new_unchecked(&syn[20..]).seq_number().0 as u32 + 1
    };
    card.received.push_back(packet(TcpControl::Syn, START, first, u16::MAX, [None; 3]));
    // Distances from the first byte: written by the program, acknowledged, and the last one that has left.
    let (mut written, mut acknowledged, mut last, mut now, mut data) = (0u64, 0u64, 0u64, 0i64, 0u64);
    for _ in 0..30_000 {
        now += [0, 200, 3_000, 400_000][random.below(4) as usize];
        iface.poll(Instant::from_micros(now), &mut card, &mut sockets);
        for bytes in card.sent.drain(..) {
            let tcp = TcpPacket::new_checked(&bytes[20..]).unwrap();
            if tcp.payload().is_empty() {
                continue;
            }
            // Of the 32 low bits, near what is acknowledged.
            let low = (tcp.seq_number().0 as u32).wrapping_sub(first).wrapping_sub(acknowledged as u32) as i32;
            let place = acknowledged as i64 + i64::from(low);
            assert!(place >= 0, "sent again after it was acknowledged");
            let (place, end) = (place as u64, place as u64 + tcp.payload().len() as u64);
            assert!(end <= written && place >= acknowledged, "bytes {place} to {end}, of {acknowledged} to {written}");
            assert!(tcp.payload().iter().zip(place..).all(|(&b, i)| b == byte(i)), "wrong bytes at {place}");
            last = last.max(end);
            data += 1;
        }
        let socket = sockets.get_mut::<tcp::Socket>(handle);
        assert!(socket.may_send(), "the connection is over");
        while socket.can_send() {
            written += socket.send(|free| {
                free.iter_mut().zip(written..).for_each(|(place, i)| *place = byte(i));
                (free.len(), free.len() as u64)
            }).unwrap();
        }
        let number = |place: u64| first.wrapping_add(place as u32);
        // A piece among what is on its way, or anywhere.
        let place = |random: &mut Random, acknowledged: u64| match random.below(10) {
            0 => random.below(1 << 32) as u32,
            1 => number(acknowledged).wrapping_add(random.below(5) as u32).wrapping_sub(2),
            2 => number(last).wrapping_add(random.below(5) as u32).wrapping_sub(2),
            _ => number(acknowledged + random.below(last - acknowledged + 1)),
        };
        for _ in 0..random.below(6) {
            let sack = std::array::from_fn(|_| {
                let ends = [place(&mut random, acknowledged), place(&mut random, acknowledged)];
                (random.below(4) != 0).then_some(if random.below(8) == 0 { (ends[0], ends[1]) } else { (ends[0].min(ends[1]), ends[0].max(ends[1])) })
            });
            // Only what has left can be acknowledged: the others are refused before.
            let ack = match random.below(12) {
                0 => acknowledged.saturating_sub(random.below(5000)),
                1 => {
                    acknowledged += random.below(last - acknowledged + 1);
                    acknowledged
                }
                2 => {
                    acknowledged += (last - acknowledged).min(1460);
                    acknowledged
                }
                _ => acknowledged,
            };
            let window = [0, 1, 100, u16::MAX][(random.below(20) as usize).min(3)];
            card.received.push_back(packet(TcpControl::None, START + 1, number(ack), window, sack));
        }
    }
    // Once it tells the truth, everything goes on.
    for _ in 0..200 {
        now += 100_000;
        card.received.push_back(packet(TcpControl::None, START + 1, first.wrapping_add(last as u32), u16::MAX, [None; 3]));
        iface.poll(Instant::from_micros(now), &mut card, &mut sockets);
        for bytes in card.sent.drain(..) {
            let tcp = TcpPacket::new_checked(&bytes[20..]).unwrap();
            let low = (tcp.seq_number().0 as u32).wrapping_sub(first).wrapping_sub(last as u32) as i32;
            last = last.max((last as i64 + i64::from(low)) as u64 + tcp.payload().len() as u64);
        }
    }
    assert_eq!(last, written, "the end never left");
    (data, last)
}

#[test]
fn a_remote_that_lies_about_what_it_has() {
    for seed in 1..=12 {
        let (packets, bytes) = lies(seed * 7919);
        println!("{packets} packets, {bytes} bytes");
        assert!(packets > 1000);
    }
}
