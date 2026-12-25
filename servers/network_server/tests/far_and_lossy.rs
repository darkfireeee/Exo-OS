//! TCP between two computers far from each other, on a link that loses packets. The time is that of the link, not that
//! of this machine: the results are always the same.

use smoltcp::iface::{Config, Interface, SocketSet, SocketStorage};
use smoltcp::phy::{Checksum, ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr};
use std::collections::VecDeque;

const MIB: usize = 1 << 20;
const PORT: u16 = 80;

struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_mul(0xD1B5_4A32_D192_ED03).wrapping_add(0x9E37_79B9).rotate_left(23);
        (self.0 >> 20) % end
    }
}

/// One way of the link.
struct Way {
    /// When each packet arrives, in microseconds.
    packets: VecDeque<(i64, Vec<u8>)>,
    delay: i64,
    /// Lost for a million, late enough for others to pass, and sent twice.
    loss: u64,
    late: u64,
    twice: u64,
    /// Bytes for a second, and those that can wait in front of it. Whatever comes on top is lost.
    rate: i64,
    room: i64,
    free_at: i64,
    random: Random,
    sent: usize,
}

impl Way {
    fn new(link: &Link, seed: u64) -> Self {
        let &Link { rtt_ms, loss, late, twice, rate, room } = link;
        Self { packets: VecDeque::new(), delay: rtt_ms * 500, loss, late, twice, rate, room, free_at: 0, random: Random(seed), sent: 0 }
    }

    fn send(&mut self, now: i64, packet: Vec<u8>) {
        self.sent += packet.len();
        let waiting = (self.free_at - now).max(0) * self.rate / 1_000_000;
        if self.random.below(1_000_000) < self.loss || waiting + packet.len() as i64 > self.room {
            return;
        }
        self.free_at = self.free_at.max(now) + (packet.len() as i64 * 1_000_000 / self.rate).max(1);
        let is_late = self.random.below(1_000_000) < self.late;
        let at = self.free_at + self.delay + if is_late { 1 + self.random.below(3000) as i64 } else { 0 };
        for _ in 0..1 + u8::from(self.random.below(1_000_000) < self.twice) {
            let place = self.packets.partition_point(|(other, _)| *other <= at);
            self.packets.insert(place, (at, packet.clone()));
        }
    }
}

#[derive(Clone, Copy)]
struct Link {
    rtt_ms: i64,
    loss: u64,
    late: u64,
    twice: u64,
    rate: i64,
    room: i64,
}

/// What a computer sees of it.
struct Card<'a> {
    from: &'a mut Way,
    to: &'a mut Way,
    now: i64,
}

struct Received(Vec<u8>);
struct Sending<'a>(&'a mut Way, i64);

impl RxToken for Received {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Sending<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let result = f(&mut packet);
        self.0.send(self.1, packet);
        result
    }
}

impl Device for Card<'_> {
    type RxToken<'a> = Received where Self: 'a;
    type TxToken<'a> = Sending<'a> where Self: 'a;

    fn receive(&mut self, _: Instant) -> Option<(Received, Sending<'_>)> {
        self.from.packets.front().filter(|(at, _)| *at <= self.now)?;
        let (_, packet) = self.from.packets.pop_front()?;
        Some((Received(packet), Sending(self.to, self.now)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Sending<'_>> {
        Some(Sending(self.to, self.now))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ip;
        capabilities.max_transmission_unit = 1500;
        // Every byte is compared: nothing is lost by not doing it twice.
        capabilities.checksum = ChecksumCapabilities::ignored();
        capabilities.checksum.ipv4 = Checksum::None;
        capabilities
    }
}

struct Computer {
    iface: Interface,
    sockets: SocketSet<'static>,
}

fn computer(number: u8, socket: tcp::Socket<'static>, link: &Link) -> Computer {
    let (mut from, mut to) = (Way::new(link, 1), Way::new(link, 1));
    let mut card = Card { from: &mut from, to: &mut to, now: 0 };
    let mut iface = Interface::new(Config::new(HardwareAddress::Ip), &mut card, Instant::ZERO);
    iface.update_ip_addrs(|addresses| addresses.push(IpCidr::new(IpAddress::v4(10, 0, 0, number), 24)).unwrap());
    let mut sockets = SocketSet::new(vec![SocketStorage::EMPTY].leak());
    sockets.add(socket);
    Computer { iface, sockets }
}

/// As `network_server` makes them.
fn socket() -> tcp::Socket<'static> {
    let mut socket = tcp::Socket::new(tcp::SocketBuffer::new(vec![0; 4 * MIB].leak()), tcp::SocketBuffer::new(vec![0; 2 * MIB].leak()));
    socket.set_congestion_control(tcp::CongestionControl::Cubic);
    socket.set_ack_delay(Some(Duration::from_millis(10)));
    socket
}

fn byte(i: usize) -> u8 {
    (i as u32).wrapping_mul(0x9E37_79B1).to_be_bytes()[0]
}

struct Outcome {
    /// MiB for a second.
    speed: f64,
    /// Bytes that went on the link for each byte to send.
    cost: f64,
}

/// Sends `size` bytes from one computer to the other, and the end. Every byte is checked.
fn transfer(link: &Link, size: usize, seed: u64) -> Outcome {
    let [mut there, mut back] = [seed, seed + 77].map(|seed| Way::new(link, seed));
    let (mut from, mut to) = (computer(1, socket(), link), computer(2, socket(), link));
    let handle = from.sockets.iter().next().unwrap().0;
    to.sockets.get_mut::<tcp::Socket>(handle).listen(PORT).unwrap();
    from.sockets.get_mut::<tcp::Socket>(handle).connect(from.iface.context(), (IpAddress::v4(10, 0, 0, 2), PORT), 4000).unwrap();
    let (mut given, mut taken, mut now) = (0, 0, 0i64);
    let mut done = 0;
    while to.sockets.get::<tcp::Socket>(handle).state() != tcp::State::CloseWait {
        let time = Instant::from_micros(now);
        for _ in 0..2 {
            from.iface.poll(time, &mut Card { from: &mut back, to: &mut there, now }, &mut from.sockets);
            to.iface.poll(time, &mut Card { from: &mut there, to: &mut back, now }, &mut to.sockets);
            let sender = from.sockets.get_mut::<tcp::Socket>(handle);
            while given < size && sender.can_send() {
                given += sender.send(|free| {
                    let count = free.len().min(size - given);
                    free[..count].iter_mut().enumerate().for_each(|(i, place)| *place = byte(given + i));
                    (count, count)
                }).unwrap();
            }
            if given == size {
                sender.close();
            }
            let receiver = to.sockets.get_mut::<tcp::Socket>(handle);
            while receiver.can_recv() {
                taken += receiver.recv(|bytes| {
                    assert!(bytes.iter().enumerate().all(|(i, &b)| b == byte(taken + i)), "wrong bytes after {taken}");
                    (bytes.len(), bytes.len())
                }).unwrap();
            }
        }
        if taken == size && done == 0 {
            done = now;
        }
        let next = [
            there.packets.front().map(|packet| packet.0),
            back.packets.front().map(|packet| packet.0),
            from.iface.poll_at(time, &from.sockets).map(|at| at.total_micros()),
            to.iface.poll_at(time, &to.sockets).map(|at| at.total_micros()),
        ];
        // At least 50 us: a server that works does not look at the link all the time.
        now = next.into_iter().flatten().min().unwrap_or(now + 1000).max(now + 50);
        assert!(now < 600_000_000, "still {taken} of {size} after ten minutes");
    }
    assert_eq!(taken, size);
    assert!(now - done < 2_000_000, "the end took {} ms", (now - done) / 1000);
    Outcome { speed: size as f64 / MIB as f64 / (done as f64 / 1e6), cost: there.sent as f64 / size as f64 }
}

/// The mean of several transfers.
fn mean(name: &str, link: &Link, size: usize) -> Outcome {
    let all: Vec<_> = (1..=8).map(|seed| transfer(link, size, seed * 1_000_003)).collect();
    let mean = |of: fn(&Outcome) -> f64| all.iter().map(of).sum::<f64>() / all.len() as f64;
    let speeds: Vec<_> = all.iter().map(|outcome| format!("{:.1}", outcome.speed)).collect();
    println!("{name}: {} MiB/s, {:.2} bytes for one", speeds.join(" "), mean(|outcome| outcome.cost));
    Outcome { speed: mean(|outcome| outcome.speed), cost: mean(|outcome| outcome.cost) }
}

const GOOD: Link = Link { rtt_ms: 20, loss: 0, late: 0, twice: 0, rate: 60 * MIB as i64, room: 8 * MIB as i64 };

#[test]
fn without_a_loss() {
    let mean = mean("20 ms", &GOOD, 32 * MIB);
    assert!(mean.speed > 35.0 && mean.cost < 1.04);
}

/// `smoltcp` alone gives 2.2, and 0.3 for the next one. The rule for all (segment / round trip x 1.22 / square root of
/// the loss) allows 2.7 and 0.85, and CUBIC a little more.
#[test]
fn one_packet_lost_in_a_thousand() {
    let mean = mean("20 ms, 0.1 % lost", &Link { loss: 1000, ..GOOD }, 16 * MIB);
    assert!(mean.speed > 3.0 && mean.cost < 1.05);
}

#[test]
fn one_packet_lost_in_a_hundred() {
    let mean = mean("20 ms, 1 % lost", &Link { loss: 10_000, ..GOOD }, 4 * MIB);
    assert!(mean.speed > 0.65 && mean.cost < 1.08);
}

/// A router in front of a slower link, that can only keep what is on its way in a round trip: TCP finds its speed by
/// losing packets, many at once the first time. `smoltcp` alone gives 6.4.
#[test]
fn a_router_that_is_full() {
    let link = Link { rtt_ms: 40, rate: 12 * MIB as i64, room: MIB as i64 / 2, ..GOOD };
    let mean = mean("40 ms, a full router", &link, 32 * MIB);
    assert!(mean.speed > 8.5 && mean.cost < 1.12);
}

/// Neither a loss nor a duplicate, but packets that others overtake: hardly anything is sent again.
#[test]
fn packets_that_come_late_or_twice() {
    let link = Link { late: 2000, twice: 10_000, ..GOOD };
    let mean = mean("20 ms, late or twice", &link, 16 * MIB);
    assert!(mean.speed > 2.0 && mean.cost < 1.05);
}

/// Everything at once, both ways, and a connection that has to live.
#[test]
fn a_very_bad_link() {
    let link = Link { rtt_ms: 60, loss: 100_000, late: 50_000, twice: 50_000, rate: MIB as i64, room: MIB as i64 / 16 };
    let mean = mean("60 ms, 10 % lost", &link, MIB / 4);
    assert!(mean.speed > 0.01 && mean.cost < 1.6);
}
