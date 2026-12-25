//! What the TCP library does when a peer uses all the window that it was given, to the last byte.

use smoltcp::iface::{Config, Interface, SocketSet, SocketStorage};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{
    HardwareAddress, IpAddress, IpCidr, IpProtocol, Ipv4Address, Ipv4Packet, Ipv4Repr, TcpControl, TcpPacket, TcpRepr,
    TcpSeqNumber,
};
use std::collections::VecDeque;

const PEER: Ipv4Address = Ipv4Address::new(10, 0, 0, 2);
const US: Ipv4Address = Ipv4Address::new(10, 0, 0, 1);
/// As `TCP_RX_BUFFER` in `smoltcp_iface`: larger than 64 KiB, the window is then counted in units of 8 bytes.
const BUFFER: usize = 256 * 1024;

#[derive(Default)]
struct Wire {
    to_us: VecDeque<Vec<u8>>,
    from_us: VecDeque<Vec<u8>>,
}

struct Rx(Vec<u8>);
impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);
impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.push_back(frame);
        result
    }
}

impl Device for Wire {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        self.to_us.pop_front().map(|frame| (Rx(frame), Tx(&mut self.from_us)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.from_us))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ip;
        capabilities.max_transmission_unit = 1500;
        capabilities
    }
}

struct Peer {
    wire: Wire,
    iface: Interface,
    sockets: SocketSet<'static>,
    handle: smoltcp::iface::SocketHandle,
    /// Last acknowledgement and window that we sent: the peer may send up to `ack + window`.
    ack: TcpSeqNumber,
    window: usize,
    shift: u8,
    our_seq: TcpSeqNumber,
    now: i64,
}

impl Peer {
    fn connected() -> Self {
        let mut wire = Wire::default();
        let mut iface = Interface::new(Config::new(HardwareAddress::Ip), &mut wire, Instant::ZERO);
        iface.update_ip_addrs(|addrs| addrs.push(IpCidr::new(IpAddress::Ipv4(US), 24)).unwrap());
        let mut socket =
            tcp::Socket::new(tcp::SocketBuffer::new(vec![0; BUFFER].leak()), tcp::SocketBuffer::new(vec![0; 4096].leak()));
        socket.listen(80).unwrap();
        let mut sockets = SocketSet::new(vec![SocketStorage::EMPTY].leak());
        let handle = sockets.add(socket);
        let start = TcpSeqNumber(1000);
        let mut peer = Peer { wire, iface, sockets, handle, ack: start, window: 0, shift: 0, our_seq: start, now: 0 };
        peer.send(start, TcpControl::Syn, None, &[]);
        peer.send(start + 1, TcpControl::None, Some(peer.our_seq + 1), &[]);
        assert_eq!(peer.sockets.get::<tcp::Socket>(handle).state(), tcp::State::Established);
        peer
    }

    /// Sends a segment, then notes what we answer.
    fn send(&mut self, seq: TcpSeqNumber, control: TcpControl, ack: Option<TcpSeqNumber>, payload: &[u8]) {
        let tcp = TcpRepr {
            src_port: 5000,
            dst_port: 80,
            control,
            seq_number: seq,
            ack_number: ack,
            window_len: 65535,
            window_scale: (control == TcpControl::Syn).then_some(0),
            max_seg_size: (control == TcpControl::Syn).then_some(1460),
            sack_permitted: false,
            sack_ranges: [None; 3],
            timestamp: None,
            payload,
        };
        let ip = Ipv4Repr {
            src_addr: PEER,
            dst_addr: US,
            next_header: IpProtocol::Tcp,
            payload_len: tcp.buffer_len(),
            hop_limit: 64,
        };
        let mut frame = vec![0; ip.buffer_len() + tcp.buffer_len()];
        let checksums = ChecksumCapabilities::default();
        ip.emit(&mut Ipv4Packet::new_unchecked(&mut frame), &checksums);
        let mut segment = TcpPacket::new_unchecked(&mut frame[ip.buffer_len()..]);
        tcp.emit(&mut segment, &IpAddress::Ipv4(PEER), &IpAddress::Ipv4(US), &checksums);
        self.wire.to_us.push_back(frame);
        self.poll(1);
    }

    fn poll(&mut self, ms: i64) {
        self.now += ms;
        self.iface.poll(Instant::from_millis(self.now), &mut self.wire, &mut self.sockets);
        while let Some(frame) = self.wire.from_us.pop_front() {
            let ip = Ipv4Packet::new_checked(&frame[..]).unwrap();
            let segment = TcpPacket::new_checked(ip.payload()).unwrap();
            if segment.syn() {
                self.our_seq = segment.seq_number();
                self.shift = 3;
            }
            self.ack = segment.ack_number();
            self.window = usize::from(segment.window_len()) << if segment.syn() { 0 } else { self.shift };
        }
    }
}

/// The last bytes of the window arrive first. The segments before them make the window smaller by less
/// than its unit: its end moves back by a few bytes, under what has already been received.
#[test]
fn the_window_filled_to_the_last_byte_with_a_hole() {
    for (first, tail) in [(1, 7), (3, 1), (1460, 7), (1461, 1460), (7, 8), (8, 8)] {
        let mut peer = Peer::connected();
        let ack = Some(peer.our_seq + 1);
        let start = peer.ack;
        // What the window is once we know its unit.
        peer.poll(200);
        peer.send(start, TcpControl::None, ack, &[0; 8]);
        peer.poll(200);
        let mut seq = start + 8;
        let end = peer.ack + peer.window;
        assert!(peer.window > 200_000, "{}", peer.window);
        peer.send(end - tail, TcpControl::None, ack, &vec![3; tail]);
        peer.send(seq, TcpControl::None, ack, &vec![1; first]);
        peer.poll(200);
        seq += first;
        while seq < end - tail {
            let size = (end - tail - seq).min(1460);
            peer.send(seq, TcpControl::None, ack, &vec![2; size]);
            seq += size;
        }
        peer.poll(200);
        // Everything can be read, then the connection goes on.
        let socket = peer.sockets.get_mut::<tcp::Socket>(peer.handle);
        let mut received = vec![0; BUFFER];
        let count = socket.recv_slice(&mut received).unwrap();
        assert!(count >= end - start - tail, "{first} {tail}: {count}");
        peer.poll(200);
        let next = peer.ack;
        peer.send(next, TcpControl::Psh, ack, b"next");
        peer.poll(200);
        let socket = peer.sockets.get_mut::<tcp::Socket>(peer.handle);
        assert_eq!(socket.recv_slice(&mut received).unwrap(), 4, "{first} {tail}");
    }
}

/// The same without a hole: the peer uses all that the first window allowed. The library in use before
/// took these bytes, then stopped the whole network on a subtraction (`network_server: panic`).
#[test]
fn the_window_filled_in_order_to_its_first_end() {
    for first in [1, 7, 8, 1460, 1461] {
        let mut peer = Peer::connected();
        let ack = Some(peer.our_seq + 1);
        peer.poll(200);
        let mut seq = peer.ack;
        peer.send(seq, TcpControl::None, ack, &[0; 8]);
        peer.poll(200);
        seq += 8;
        let end = peer.ack + peer.window;
        let start = seq;
        peer.send(seq, TcpControl::None, ack, &vec![1; first]);
        peer.poll(200);
        seq += first;
        while seq < end {
            let size = (end - seq).min(1460);
            peer.send(seq, TcpControl::None, ack, &vec![2; size]);
            seq += size;
        }
        peer.poll(200);
        let socket = peer.sockets.get_mut::<tcp::Socket>(peer.handle);
        let mut received = vec![0; BUFFER];
        let count = socket.recv_slice(&mut received).unwrap();
        assert!(count + 8 >= end - start, "{first}: {count}");
        // What has not been taken is asked for again: no byte is lost, none comes twice.
        peer.poll(200);
        let missing = end - peer.ack;
        assert_eq!(count + missing, 8 + (end - start), "{first}");
        peer.send(peer.ack, TcpControl::Psh, ack, &vec![9; missing + 4]);
        peer.poll(200);
        let socket = peer.sockets.get_mut::<tcp::Socket>(peer.handle);
        assert_eq!(socket.recv_slice(&mut received).unwrap(), missing + 4, "{first}");
    }
}
