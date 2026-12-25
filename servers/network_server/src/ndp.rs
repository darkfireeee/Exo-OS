//! IPv6 without anybody's help: addresses, router and name servers from the advertisements of the
//! routers (RFC 4861, 4862, 7217, 8106).
//!
//! Every byte comes from the local network, where anybody can speak: an advertisement can lie, but
//! neither stop the server, nor take away an address that is in use (two-hour rule of RFC 4862).

use exo_syscall_abi::Ip;

const ROUTER_SOLICITATION: u8 = 133;
const ROUTER_ADVERTISEMENT: u8 = 134;
const NEIGHBOR_SOLICITATION: u8 = 135;
const NEIGHBOR_ADVERTISEMENT: u8 = 136;
const ICMPV6: u8 = 58;
const IPV6_HEADER: usize = 40;

const ALL_ROUTERS: Ip = Ip([0xFF, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
const LINK: [u8; 8] = [0xFE, 0x80, 0, 0, 0, 0, 0, 0];

/// Of each kind: prefixes, routers, name servers.
const PLACES: usize = 4;
/// How long nobody has to answer that the address is taken.
const PROBE_MS: u64 = 1000;
const MAX_CHANGES: u8 = 3;
const FIRST_WAIT_MS: u64 = 4000;
const LAST_WAIT_MS: u64 = 3_600_000;
const TWO_HOURS_MS: u64 = 7_200_000;
/// Longest packet that this module sends.
pub const MAX_PACKET: usize = IPV6_HEADER + 32;

/// Gives the numbers of the addresses: the same each time for the same network, and nobody can tell the
/// machine from them, nor follow it from one network to another.
pub type Secret = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// To be probed.
    New,
    Probed {
        until: u64,
    },
    Good,
    /// Taken, whatever the number.
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Address {
    prefix: [u8; 8],
    ip: Ip,
    changes: u8,
    state: State,
}

#[derive(Clone, Copy, Debug)]
struct Prefix {
    address: Address,
    is_on_link: bool,
    valid_until: u64,
    preferred_until: u64,
}

#[derive(Clone, Copy, Debug)]
struct Known {
    ip: Ip,
    until: u64,
}

pub struct Autoconf {
    secret: Secret,
    mac: [u8; 6],
    link: Address,
    prefixes: [Option<Prefix>; PLACES],
    routers: [Option<Known>; PLACES],
    name_servers: [Option<Known>; PLACES],
    ask_at: u64,
    wait: u64,
    has_changed: bool,
}

/// When something ends that is good for this many seconds. All the bits mean forever.
fn after(now: u64, seconds: u32) -> u64 {
    if seconds == u32::MAX { u64::MAX } else { now.saturating_add(u64::from(seconds) * 1000) }
}

fn sum(bytes: &[u8]) -> u32 {
    let words = bytes.chunks(2).map(|pair| u32::from(u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)])));
    words.sum()
}

/// Of an ICMPv6 message: 0 if the one that it holds is right.
fn checksum(from: Ip, to: Ip, message: &[u8]) -> u16 {
    let mut total = sum(&from.0) + sum(&to.0) + message.len() as u32 + u32::from(ICMPV6) + sum(message);
    while total >> 16 != 0 {
        total = (total & 0xFFFF) + (total >> 16);
    }
    !(total as u16)
}

/// An ICMPv6 message that no router has forwarded: where it comes from, where it goes, and itself.
fn read_packet(packet: &[u8]) -> Option<(Ip, Ip, &[u8])> {
    let (header, rest) = packet.split_first_chunk::<IPV6_HEADER>()?;
    let size = usize::from(u16::from_be_bytes([header[4], header[5]]));
    if header[0] >> 4 != 6 || header[6] != ICMPV6 || header[7] != 255 {
        return None;
    }
    let message = rest.get(..size)?;
    let (from, to) = (Ip(*header[8..].first_chunk()?), Ip(*header[24..].first_chunk()?));
    (message.len() >= 8 && message[1] == 0 && checksum(from, to, message) == 0).then_some((from, to, message))
}

fn write_packet(out: &mut [u8; MAX_PACKET], from: Ip, to: Ip, message: &[u8]) -> usize {
    let size = IPV6_HEADER + message.len();
    out[..8].copy_from_slice(&[0x60, 0, 0, 0, 0, message.len() as u8, ICMPV6, 255]);
    out[8..24].copy_from_slice(&from.0);
    out[24..40].copy_from_slice(&to.0);
    out[IPV6_HEADER..size].copy_from_slice(message);
    let sum = checksum(from, to, message);
    out[IPV6_HEADER + 2..IPV6_HEADER + 4].copy_from_slice(&sum.to_be_bytes());
    size
}

/// The options of a message, each with its type, its length and all. `None` if one is cut: then
/// nothing of the message is good.
fn options(mut rest: &[u8]) -> Option<impl Iterator<Item = &[u8]> + Clone> {
    let all = rest;
    while !rest.is_empty() {
        let size = usize::from(*rest.get(1)?) * 8;
        if size == 0 {
            return None;
        }
        rest = rest.get(size..)?;
    }
    let mut left = all;
    Some(core::iter::from_fn(move || {
        let (option, rest) = left.split_at_checked(usize::from(*left.get(1)?) * 8)?;
        left = rest;
        Some(option)
    }))
}

/// Whether hosts can take addresses in this /64 from a router: neither local to something, nor a group,
/// nor IPv4 in disguise.
fn is_global(prefix: &[u8; 8]) -> bool {
    !matches!(prefix[0], 0 | 0xFF) && !(prefix[0] == 0xFE && prefix[1] & 0xC0 == 0x80)
}

fn number(bytes: &[u8]) -> u32 {
    bytes.first_chunk().map_or(0, |bytes| u32::from_be_bytes(*bytes))
}

impl Autoconf {
    pub fn new(mac: [u8; 6], secret: Secret) -> Self {
        let nothing = Address { prefix: LINK, ip: Ip::ANY, changes: 0, state: State::New };
        let mut autoconf = Self {
            secret,
            mac,
            link: nothing,
            prefixes: [None; PLACES],
            routers: [None; PLACES],
            name_servers: [None; PLACES],
            ask_at: 0,
            wait: FIRST_WAIT_MS,
            has_changed: false,
        };
        autoconf.link = autoconf.address(LINK, 0);
        autoconf
    }

    /// RFC 7217: a number that depends on the network, and that only this machine can find again.
    fn address(&self, prefix: [u8; 8], changes: u8) -> Address {
        let mut hasher = blake3::Hasher::new_keyed(&self.secret);
        hasher.update(&prefix).update(&self.mac).update(&[changes]);
        let mut ip = Ip([0; 16]);
        ip.0[..8].copy_from_slice(&prefix);
        ip.0[8..].copy_from_slice(&hasher.finalize().as_bytes()[..8]);
        if ip.0[8..] == [0; 8] {
            // This one means "any router".
            ip.0[15] = 1;
        }
        Address { prefix, ip, changes, state: State::New }
    }

    fn addresses_mut(&mut self) -> impl Iterator<Item = &mut Address> {
        core::iter::once(&mut self.link).chain(self.prefixes.iter_mut().flatten().map(|prefix| &mut prefix.address))
    }

    // ── What has been found ──────────────────────────────────────────────────

    /// True once after each change of what follows.
    pub fn take_change(&mut self) -> bool {
        core::mem::take(&mut self.has_changed)
    }

    /// The addresses that can be used, with the size of their network. The best ones first.
    pub fn addresses(&self, now: u64) -> impl Iterator<Item = (Ip, u8)> + '_ {
        let is_good = |address: &Address| address.state == State::Good;
        let of_age = move |is_old: bool| {
            let prefixes = self.prefixes.iter().flatten().filter(move |prefix| (prefix.preferred_until <= now) == is_old);
            prefixes.filter(move |prefix| is_good(&prefix.address))
        };
        let global = of_age(false).chain(of_age(true)).map(|prefix| (prefix.address.ip, if prefix.is_on_link { 64 } else { 128 }));
        global.chain(Some((self.link.ip, 64)).filter(|_| self.link.state == State::Good))
    }

    /// The address to speak from (RFC 6724). For the link, that of the link. Otherwise one whose network is
    /// not being given up, if there is one, and the nearest to the other side.
    pub fn source_for(&self, to: Ip, now: u64) -> Option<Ip> {
        const LINK_SCOPE: u8 = 2;
        if to.is_link_local() || to.is_multicast() && to.0[1] & 0xF <= LINK_SCOPE {
            return (self.link.state == State::Good).then_some(self.link.ip);
        }
        let number = |ip: Ip| u128::from_be_bytes(ip.0);
        let good = self.prefixes.iter().flatten().filter(|prefix| prefix.address.state == State::Good);
        let best = good.max_by_key(|prefix| {
            (prefix.preferred_until > now, (number(prefix.address.ip) ^ number(to)).leading_zeros())
        });
        best.map(|prefix| prefix.address.ip)
    }

    /// Where everything goes that is not on this link.
    pub fn router(&self) -> Option<Ip> {
        self.routers.iter().flatten().next().map(|router| router.ip)
    }

    pub fn name_servers(&self) -> impl Iterator<Item = Ip> + '_ {
        self.name_servers.iter().flatten().map(|server| server.ip)
    }

    /// Whether the rest of the world can be reached.
    pub fn is_connected(&self) -> bool {
        self.router().is_some() && self.prefixes.iter().flatten().any(|prefix| prefix.address.state == State::Good)
    }

    // ── Time ─────────────────────────────────────────────────────────────────

    /// To be called often, until it returns `None`: the size of the next packet to send.
    pub fn poll(&mut self, now: u64, out: &mut [u8; MAX_PACKET]) -> Option<usize> {
        self.forget(now);
        let mut has_changed = false;
        let mut probe = None;
        for address in self.addresses_mut() {
            match address.state {
                State::New if probe.is_none() => {
                    address.state = State::Probed { until: now + PROBE_MS };
                    probe = Some(address.ip);
                }
                State::Probed { until } if now >= until => {
                    address.state = State::Good;
                    has_changed = true;
                }
                _ => {}
            }
        }
        self.has_changed |= has_changed;
        if let Some(ip) = probe {
            // "Who has this address?", from nobody. Whoever has it answers to all.
            let mut group = Ip([0xFF, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xFF, 0, 0, 0]);
            group.0[13..].copy_from_slice(&ip.0[13..]);
            let mut message = [0; 24];
            message[0] = NEIGHBOR_SOLICITATION;
            message[8..].copy_from_slice(&ip.0);
            return Some(write_packet(out, Ip::ANY, group, &message));
        }
        if self.link.state != State::Good || self.router().is_some() || now < self.ask_at {
            return None;
        }
        self.ask_at = now + self.wait;
        self.wait = (self.wait * 2).min(LAST_WAIT_MS);
        let mut message = [0; 16];
        message[0] = ROUTER_SOLICITATION;
        message[8..10].copy_from_slice(&[1, 1]);
        message[10..].copy_from_slice(&self.mac);
        Some(write_packet(out, self.link.ip, ALL_ROUTERS, &message))
    }

    /// Removes what was only good for a time.
    fn forget(&mut self, now: u64) {
        let mut has_changed = false;
        for place in &mut self.prefixes {
            has_changed |= place.take_if(|prefix| prefix.valid_until <= now).is_some();
        }
        for place in self.routers.iter_mut().chain(&mut self.name_servers) {
            has_changed |= place.take_if(|known| known.until <= now).is_some();
        }
        self.has_changed |= has_changed;
    }

    // ── Packets ──────────────────────────────────────────────────────────────

    /// An IPv6 packet from the link, with its header.
    pub fn receive(&mut self, packet: &[u8], now: u64) {
        let Some((from, _, message)) = read_packet(packet) else { return };
        match message[0] {
            ROUTER_ADVERTISEMENT if from.is_link_local() => self.advertised(from, message, now),
            NEIGHBOR_ADVERTISEMENT => {
                let target = message.get(8..24).and_then(|bytes| bytes.try_into().ok()).map(Ip);
                self.taken(target);
            }
            _ => {}
        }
    }

    /// Somebody has the address that was asked for: another number, or none after a few.
    fn taken(&mut self, ip: Option<Ip>) {
        let is_ours = |address: &&mut Address| matches!(address.state, State::Probed { .. }) && Some(address.ip) == ip;
        let Some(address) = self.addresses_mut().find(is_ours).map(|address| *address) else { return };
        let mut next = self.address(address.prefix, address.changes + 1);
        if next.changes > MAX_CHANGES {
            next = Address { state: State::Lost, ..address };
        }
        if let Some(place) = self.addresses_mut().find(|place| place.ip == address.ip) {
            *place = next;
        }
    }

    fn advertised(&mut self, router: Ip, message: &[u8], now: u64) {
        let Some(options) = message.get(16..).and_then(options) else { return };
        let lifetime = u32::from(u16::from_be_bytes([message[6], message[7]]));
        let mut has_changed = remember(&mut self.routers, router, lifetime, now);
        for option in options {
            match (option[0], option.len()) {
                (3, 32) => has_changed |= self.prefix(option, now),
                // Several servers, with one lifetime for all.
                (25, 24..) => {
                    for server in option[8..].chunks_exact(16) {
                        let ip = Ip(server.try_into().unwrap_or_default());
                        if !ip.is_any() && !ip.is_loopback() && !ip.is_multicast() && !ip.is_v4() {
                            has_changed |= remember(&mut self.name_servers, ip, number(&option[4..]), now);
                        }
                    }
                }
                _ => {}
            }
        }
        if self.router().is_some() {
            self.wait = FIRST_WAIT_MS;
            self.ask_at = 0;
        }
        self.has_changed |= has_changed;
    }

    /// Whether something else than a time has changed.
    fn prefix(&mut self, option: &[u8], now: u64) -> bool {
        const ON_LINK: u8 = 0x80;
        const FOR_HOSTS: u8 = 0x40;
        let (flags, valid, preferred) = (option[3], number(&option[4..]), number(&option[8..]));
        let Some(&prefix) = option[16..].first_chunk::<8>() else { return false };
        if option[2] != 64 || flags & FOR_HOSTS == 0 || preferred > valid || !is_global(&prefix) {
            return false;
        }
        let (valid_until, preferred_until, is_on_link) = (after(now, valid), after(now, preferred), flags & ON_LINK != 0);
        if let Some(known) = self.prefixes.iter_mut().flatten().find(|known| known.address.prefix == prefix) {
            let left = known.valid_until.saturating_sub(now);
            if valid_until > now + TWO_HOURS_MS || valid_until > known.valid_until {
                known.valid_until = valid_until;
            } else if left > TWO_HOURS_MS {
                known.valid_until = now + TWO_HOURS_MS;
            }
            let has_changed = known.is_on_link != is_on_link || (known.preferred_until > now) != (preferred_until > now);
            (known.preferred_until, known.is_on_link) = (preferred_until, is_on_link);
            return has_changed;
        }
        if valid == 0 {
            return false;
        }
        let address = self.address(prefix, 0);
        if let Some(place) = self.prefixes.iter_mut().find(|place| place.is_none()) {
            *place = Some(Prefix { address, is_on_link, valid_until, preferred_until });
        }
        // Nothing to use before its address has been probed.
        false
    }
}

/// Keeps `ip` for `lifetime` seconds, 0 to forget it. The first ones stay: a neighbour that announces
/// others all the time takes nothing away. Returns whether the list has changed.
fn remember(places: &mut [Option<Known>; PLACES], ip: Ip, lifetime: u32, now: u64) -> bool {
    let until = after(now, lifetime);
    if let Some(place) = places.iter_mut().find(|place| place.is_some_and(|known| known.ip == ip)) {
        *place = (lifetime != 0).then_some(Known { ip, until });
        return lifetime == 0;
    }
    let free = places.iter_mut().find(|place| place.is_none()).filter(|_| lifetime != 0);
    free.map(|place| *place = Some(Known { ip, until })).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    const ROUTER: Ip = Ip([0xFE, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    const ALL: Ip = Ip([0xFF, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    const NET: [u8; 8] = [0x20, 1, 0xD, 0xB8, 0, 0, 0, 7];

    fn packet(from: Ip, message: &[u8]) -> Vec<u8> {
        let mut packet = std::vec![0x60, 0, 0, 0, (message.len() >> 8) as u8, message.len() as u8, ICMPV6, 255];
        packet.extend_from_slice(&from.0);
        packet.extend_from_slice(&ALL.0);
        packet.extend_from_slice(message);
        let sum = checksum(from, ALL, message);
        packet[42..44].copy_from_slice(&sum.to_be_bytes());
        packet
    }

    fn prefix(net: [u8; 8], valid: u32, preferred: u32) -> Vec<u8> {
        let mut option = std::vec![3, 4, 64, 0xC0];
        option.extend_from_slice(&valid.to_be_bytes());
        option.extend_from_slice(&preferred.to_be_bytes());
        option.extend_from_slice(&[0; 4]);
        option.extend_from_slice(&net);
        option.extend_from_slice(&[0; 8]);
        option
    }

    fn advert(from: Ip, lifetime: u16, options: &[Vec<u8>]) -> Vec<u8> {
        let mut message = std::vec![ROUTER_ADVERTISEMENT, 0, 0, 0, 64, 0];
        message.extend_from_slice(&lifetime.to_be_bytes());
        message.extend_from_slice(&[0; 8]);
        options.iter().for_each(|option| message.extend_from_slice(option));
        packet(from, &message)
    }

    /// Runs until `now`, and returns the types of the messages sent.
    fn run(conf: &mut Autoconf, from: u64, to: u64) -> Vec<u8> {
        let (mut out, mut sent) = ([0; MAX_PACKET], Vec::new());
        for now in (from..=to).step_by(20) {
            while let Some(size) = conf.poll(now, &mut out) {
                let (_, _, message) = read_packet(&out[..size]).expect("a good packet");
                sent.push(message[0]);
            }
        }
        sent
    }

    fn list(conf: &Autoconf, now: u64) -> Vec<(Ip, u8)> {
        conf.addresses(now).collect()
    }

    fn new() -> Autoconf {
        Autoconf::new([2, 0, 0, 0, 0, 1], [7; 32])
    }

    #[test]
    fn from_nothing_to_the_internet() {
        let mut conf = new();
        assert!(list(&conf, 0).is_empty());
        // One probe for the local address, then questions that become rare.
        assert_eq!(run(&mut conf, 0, 980), [NEIGHBOR_SOLICITATION]);
        assert!(list(&conf, 980).is_empty() && !conf.take_change());
        assert_eq!(run(&mut conf, 1000, 30_000), [ROUTER_SOLICITATION; 4]);
        assert!(conf.take_change() && !conf.take_change());
        let link = list(&conf, 30_000);
        assert!(link.len() == 1 && link[0].0.is_link_local() && !conf.is_connected());

        let dns = [std::vec![25, 3, 0, 0, 0, 0, 2, 88], (0..16).map(|i| i + 0x20).collect()].concat();
        conf.receive(&advert(ROUTER, 1800, &[prefix(NET, 86_400, 14_400), dns.clone()]), 30_000);
        assert!(conf.take_change() && !conf.is_connected());
        assert_eq!((conf.router(), conf.name_servers().count()), (Some(ROUTER), 1));
        assert_eq!(run(&mut conf, 30_000, 31_000), [NEIGHBOR_SOLICITATION]);
        assert!(conf.take_change() && conf.is_connected());
        let all = list(&conf, 31_000);
        assert!(all.len() == 2 && all[0].0.0[..8] == NET && all[0].1 == 64 && all[1] == link[0]);
        // The number of the card is nowhere, and the number changes with the network.
        assert_ne!(all[0].0.0[8..], all[1].0.0[8..]);
        assert!(!all[0].0.0[8..].starts_with(&[0, 0, 0, 0xFF, 0xFE]));
        // The same again changes nothing, and nothing more is asked.
        conf.receive(&advert(ROUTER, 1800, &[prefix(NET, 86_400, 14_400), dns]), 40_000);
        assert!(!conf.take_change() && run(&mut conf, 40_000, 1_000_000).is_empty());
        // The router says that it leaves.
        conf.receive(&advert(ROUTER, 0, &[]), 1_000_000);
        assert!(conf.take_change() && conf.router().is_none() && !conf.is_connected());
        assert_eq!(run(&mut conf, 1_000_000, 1_000_000), [ROUTER_SOLICITATION]);
        // The same network later gives the same address, another machine another one.
        let mut again = new();
        again.receive(&advert(ROUTER, 1800, &[prefix(NET, 86_400, 14_400)]), 0);
        run(&mut again, 0, 2000);
        assert_eq!(list(&again, 2000)[0], all[0]);
        let mut other = Autoconf::new([2, 0, 0, 0, 0, 1], [8; 32]);
        other.receive(&advert(ROUTER, 1800, &[prefix(NET, 86_400, 14_400)]), 0);
        run(&mut other, 0, 2000);
        assert_ne!(list(&other, 2000)[0], all[0]);
    }

    #[test]
    fn everything_ends_when_nobody_renews_it() {
        let mut conf = new();
        conf.receive(&advert(ROUTER, 10, &[prefix(NET, 100, 50)]), 0);
        run(&mut conf, 0, 2000);
        assert!(conf.is_connected());
        run(&mut conf, 2000, 11_000);
        assert!(conf.router().is_none() && conf.take_change());
        // Old: still there, after the others.
        conf.receive(&advert(ROUTER, 1000, &[prefix([0x20, 1, 0xD, 0xB8, 0, 0, 0, 8], 1000, 1000)]), 12_000);
        run(&mut conf, 12_000, 60_000);
        let nets: Vec<u8> = list(&conf, 60_000).iter().map(|(ip, _)| ip.0[7]).collect();
        assert_eq!(nets, [8, 7, 0]);
        run(&mut conf, 60_000, 101_000);
        assert_eq!(list(&conf, 101_000).len(), 2);
    }

    /// Whoever answers to our probes can only keep us from having an address, not make us loop.
    #[test]
    fn an_address_that_is_taken() {
        let mut conf = new();
        let (mut out, mut tried) = ([0; MAX_PACKET], Vec::new());
        for now in (0..20_000).step_by(20) {
            while let Some(size) = conf.poll(now, &mut out) {
                let (_, _, message) = read_packet(&out[..size]).unwrap();
                tried.push(Ip(message[8..24].try_into().unwrap()));
                let mut answer = std::vec![NEIGHBOR_ADVERTISEMENT, 0, 0, 0, 0x20, 0, 0, 0];
                answer.extend_from_slice(&message[8..24]);
                conf.receive(&packet(ROUTER, &answer), now);
            }
        }
        tried.dedup();
        assert_eq!(tried.len(), usize::from(MAX_CHANGES) + 1);
        assert!(list(&conf, 20_000).is_empty());
        // Once an address is ours, nobody can take it back.
        let mut conf = new();
        run(&mut conf, 0, 2000);
        let link = list(&conf, 2000);
        let mut answer = std::vec![NEIGHBOR_ADVERTISEMENT, 0, 0, 0, 0x20, 0, 0, 0];
        answer.extend_from_slice(&link[0].0.0);
        conf.receive(&packet(ROUTER, &answer), 2000);
        assert_eq!(list(&conf, 2000), link);
    }

    #[test]
    fn an_advertisement_cannot_take_an_address_away() {
        let mut conf = new();
        conf.receive(&advert(ROUTER, 1800, &[prefix(NET, 86_400, 14_400)]), 0);
        run(&mut conf, 0, 2000);
        conf.receive(&advert(ROUTER, 1800, &[prefix(NET, 1, 0)]), 2000);
        run(&mut conf, 2000, 2000 + TWO_HOURS_MS - 100);
        assert_eq!(list(&conf, TWO_HOURS_MS).len(), 2);
        // It cannot make it shorter again and again either.
        conf.receive(&advert(ROUTER, 1800, &[prefix(NET, 1, 0)]), TWO_HOURS_MS);
        assert_eq!(list(&conf, TWO_HOURS_MS).len(), 2);
        run(&mut conf, TWO_HOURS_MS, TWO_HOURS_MS + 2100);
        assert_eq!(list(&conf, TWO_HOURS_MS + 2100).len(), 1);
    }

    /// Prefixes that smoltcp stops on, or that would send the packets of others here.
    #[test]
    fn who_speaks() {
        const OLD: [u8; 8] = [0x20, 1, 0xD, 0xB8, 0, 0, 0, 6];
        let there = |net: [u8; 8]| Ip(core::array::from_fn(|at| if at < 8 { net[at] } else { 9 }));
        let mut conf = new();
        assert_eq!(conf.source_for(there(NET), 0), None);
        run(&mut conf, 0, 2000);
        conf.receive(&advert(ROUTER, 1800, &[prefix(NET, 7200, 3600), prefix(OLD, 7200, 3600)]), 2000);
        run(&mut conf, 2000, 4000);
        let net_of = |conf: &Autoconf, to: Ip| <[u8; 8]>::try_from(&conf.source_for(to, 4000).unwrap().0[..8]).unwrap();
        assert_eq!((net_of(&conf, there(NET)), net_of(&conf, there(OLD))), (NET, OLD));
        assert_eq!((net_of(&conf, ROUTER), net_of(&conf, ALL)), (LINK, LINK));
        // The network is given up: no new conversation from there, even with a neighbour.
        conf.receive(&advert(ROUTER, 1800, &[prefix(OLD, 7200, 0)]), 4000);
        assert_eq!((net_of(&conf, there(NET)), net_of(&conf, there(OLD))), (NET, NET));
        // Unless there is nothing else.
        conf.receive(&advert(ROUTER, 1800, &[prefix(NET, 7200, 0)]), 4000);
        assert_eq!((net_of(&conf, there(NET)), net_of(&conf, there(OLD))), (NET, OLD));
    }

    #[test]
    fn prefixes_that_are_refused() {
        for bad in [[0; 8], [0xFF, 2, 0, 0, 0, 0, 0, 0], LINK, [0, 0, 0, 0, 0, 0, 0, 1], [0xFE, 0xBF, 0, 0, 0, 0, 0, 0]] {
            let mut conf = new();
            conf.receive(&advert(ROUTER, 1800, &[prefix(bad, 86_400, 14_400)]), 0);
            run(&mut conf, 0, 3000);
            assert_eq!(list(&conf, 3000).len(), 1, "{bad:?}");
        }
        for (at, value) in [(2, 63), (2, 128), (3, 0x80), (8, 0xFF)] {
            let (mut conf, mut option) = (new(), prefix(NET, 86_400, 14_400));
            option[at] = value;
            conf.receive(&advert(ROUTER, 1800, &[option]), 0);
            run(&mut conf, 0, 3000);
            assert_eq!(list(&conf, 3000).len(), 1, "byte {at}");
        }
    }

    #[test]
    fn hostile_packets() {
        let good = advert(ROUTER, 1800, &[prefix(NET, 86_400, 14_400)]);
        let refused = |packet: &[u8], why: &str| {
            let mut conf = new();
            conf.receive(packet, 0);
            assert!(conf.router().is_none() && !conf.take_change(), "{why}");
        };
        for size in 0..good.len() {
            refused(&good[..size], "cut");
        }
        for at in 0..good.len() {
            // The version, the length and the rest count, not the class nor the flow.
            if !(0..4).contains(&at) {
                let mut other = good.clone();
                other[at] ^= 0x20;
                refused(&other, "changed");
            }
        }
        refused(&advert(Ip([0x20; 16]), 1800, &[]), "not from the link");
        refused(&advert(ROUTER, 1800, &[std::vec![1, 0, 0, 0, 0, 0, 0, 0]]), "an option of no length");
        refused(&advert(ROUTER, 1800, &[std::vec![1, 2, 0, 0, 0, 0, 0, 0]]), "an option longer than the rest");
        // Many routers and networks: the first ones stay.
        let mut conf = new();
        conf.receive(&good, 0);
        for i in 0..200u8 {
            let from = Ip([0xFE, 0x80, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, i]);
            conf.receive(&advert(from, 9000, &[prefix([0x20, 9, i, 0, 0, 0, 0, 0], 86_400, 86_400)]), 10);
        }
        run(&mut conf, 0, 10_000);
        assert_eq!((conf.router(), list(&conf, 10_000)[0].0.0[..8].to_vec()), (Some(ROUTER), NET.to_vec()));
        // Noise with a good checksum.
        let mut random = 0x9E37_79B9_7F4A_7C15u64;
        let mut byte = || {
            random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (random >> 56) as u8
        };
        let mut conf = new();
        for turn in 0..50_000u64 {
            let size = usize::from(byte()).max(4);
            let mut message: Vec<u8> = (0..size).map(|_| if byte() < 90 { byte() % 5 } else { byte() }).collect();
            message[..4].copy_from_slice(&[if byte() & 1 == 0 { 134 } else { 136 }, 0, 0, 0]);
            conf.receive(&packet(ROUTER, &message), turn * 50);
            run(&mut conf, turn * 50, turn * 50);
            for (ip, size) in conf.addresses(turn * 50) {
                assert!(!ip.is_any() && !ip.is_multicast() && !ip.is_loopback() && !ip.is_v4() && matches!(size, 64 | 128));
            }
        }
    }
}
