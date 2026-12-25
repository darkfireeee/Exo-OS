//! The addresses and the routes of the network card, of both kinds.

use super::domains::{ext_socket_set, SocketDomain};
use super::storage::{ip_addr, ipv4_from_u32, make_ndp_socket, random_u64, smoltcp_now_ms};
use super::SmoltcpIface;
use crate::ndp::{Autoconf, Secret, MAX_PACKET};
use exo_syscall_abi as syscall;
use exo_syscall_abi::{Ip, REACHES_V4, REACHES_V6};
use smoltcp::socket::raw;
use smoltcp::wire::{IpAddress, IpCidr, Ipv6Address};

/// Kept from one start to the next: the addresses stay the same on the same network.
const SECRET_PATH: &[u8] = b"/var/lib/network/ipv6.secret\0";
/// Not a socket of a program.
const NDP_HANDLE: u32 = 0xFFFF_FFFD;

/// The number that the addresses are made from. Another one each time if it cannot be kept.
fn secret() -> Secret {
    const O_CREAT: u64 = 0o100;
    let mut secret = [0u8; 32];
    let path = SECRET_PATH.as_ptr() as u64;
    // SAFETY: the path ends with a zero, and `secret` has the size that is given.
    unsafe {
        let file = syscall::syscall3(syscall::SYS_OPEN, path, 0, 0);
        if file >= 0 {
            let size = syscall::syscall3(syscall::SYS_READ, file as u64, secret.as_mut_ptr() as u64, 32);
            syscall::syscall1(syscall::SYS_CLOSE, file as u64);
            if size == 32 {
                return secret;
            }
        }
        for part in secret.chunks_exact_mut(8) {
            part.copy_from_slice(&random_u64().to_le_bytes());
        }
        for directory in [b"/var\0".as_slice(), b"/var/lib\0", b"/var/lib/network\0"] {
            syscall::syscall2(syscall::SYS_MKDIR, directory.as_ptr() as u64, 0o755);
        }
        let file = syscall::syscall3(syscall::SYS_OPEN, path, O_CREAT | 1, 0o600);
        if file >= 0 {
            syscall::syscall3(syscall::SYS_WRITE, file as u64, secret.as_ptr() as u64, 32);
            syscall::syscall1(syscall::SYS_CLOSE, file as u64);
        }
    }
    secret
}

impl SmoltcpIface {
    /// Once the number of the card is known, or another card is there.
    pub(super) fn restart_ipv6(&mut self) {
        if self.iface.is_none() || self.mac == [0; 6] {
            return;
        }
        if self.ndp_slot.is_none() {
            let Some(slot) = self.take_free_slot() else { return };
            self.socket_handles[slot] = Some(ext_socket_set().add(make_ndp_socket()));
            self.socket_domains[slot] = SocketDomain::External;
            self.socket_exo_handles[slot] = NDP_HANDLE;
            self.ndp_slot = Some(slot);
        }
        self.ipv6 = Some(Autoconf::new(self.mac, secret()));
        self.apply_addresses();
    }

    fn now_ms(&self) -> u64 {
        smoltcp_now_ms(self.egress_ticks).total_millis().max(0) as u64
    }

    /// Listens to the routers and answers them. Returns whether the addresses have changed.
    pub fn poll_ipv6(&mut self) -> bool {
        let now = self.now_ms();
        let (Some(ipv6), Some(handle)) = (&mut self.ipv6, self.ndp_slot.and_then(|slot| self.socket_handles[slot])) else {
            return false;
        };
        let mut sockets = ext_socket_set();
        let socket = sockets.get_mut::<raw::Socket>(handle);
        while let Ok(packet) = socket.recv() {
            ipv6.receive(packet, now);
        }
        let mut out = [0; MAX_PACKET];
        while socket.can_send() {
            let Some(size) = ipv6.poll(now, &mut out) else { break };
            // There is room: it was checked.
            let _ = socket.send_slice(&out[..size]);
        }
        let has_changed = ipv6.take_change();
        if has_changed {
            self.apply_addresses();
        }
        has_changed
    }

    /// Without a server that gives one, the IPv4 address is only a guess: IPv6 is better if it works.
    pub fn drop_ipv4_guess(&mut self) -> bool {
        let is_useless = self.has_ipv4 && self.ipv6.as_ref().is_some_and(Autoconf::is_connected);
        if is_useless {
            self.has_ipv4 = false;
            self.apply_addresses();
        }
        is_useless
    }

    pub(super) fn apply_addresses(&mut self) {
        let now = self.now_ms();
        let v4 = self.has_ipv4.then(|| (Ip::v4(self.ip), self.prefix_len));
        let v6 = self.ipv6.iter().flat_map(|ipv6| ipv6.addresses(now));
        let router = self.ipv6.as_ref().and_then(Autoconf::router);
        let Some(iface) = self.iface.as_mut() else { return };
        let mut old = groups_of(iface.ip_addrs());
        iface.update_ip_addrs(|addrs| {
            addrs.clear();
            for (ip, size) in v4.into_iter().chain(v6) {
                // There are as many places as addresses.
                let _ = addrs.push(IpCidr::new(ip_addr(ip), size));
            }
        });
        let new = groups_of(iface.ip_addrs());
        // Switches only send to those who ask for it what is said to a group.
        for group in &mut old {
            if group.is_some_and(|group| !new.contains(&Some(group))) {
                let _ = group.take().map(|group| iface.leave_multicast_group(group));
            }
        }
        for group in new.into_iter().flatten().filter(|group| !old.contains(&Some(*group))) {
            let _ = iface.join_multicast_group(group);
        }
        let routes = iface.routes_mut();
        routes.remove_default_ipv4_route();
        routes.remove_default_ipv6_route();
        if self.has_ipv4 && self.gateway != 0 {
            let _ = routes.add_default_ipv4_route(ipv4_from_u32(self.gateway));
        }
        if let Some(router) = router {
            let _ = routes.add_default_ipv6_route(Ipv6Address::from_octets(router.0));
        }
    }

    pub fn ipv6(&self) -> Option<&Autoconf> {
        self.ipv6.as_ref()
    }

    /// The kinds of addresses that can be spoken to: `REACHES_V4`, `REACHES_V6`.
    pub fn reaches(&self) -> u32 {
        let v6 = self.ipv6.as_ref().is_some_and(Autoconf::is_connected);
        u32::from(self.has_ipv4) * REACHES_V4 + u32::from(v6) * REACHES_V6
    }

    /// Whether anything can be sent there.
    pub fn reaches_ipv6(&self, to: Ip) -> bool {
        let Some(ipv6) = &self.ipv6 else { return false };
        let mut own = ipv6.addresses(self.now_ms());
        if to.is_link_local() || to.is_multicast() {
            return own.next().is_some();
        }
        let near = |(ip, size): (Ip, u8)| size == 64 && ip.0[..8] == to.0[..8];
        ipv6.is_connected() || own.any(near)
    }

    /// The address that this machine speaks from.
    pub fn source_for(&self, to: Ip) -> Ip {
        if to.is_v4() {
            return Ip::v4(self.ip);
        }
        self.ipv6.as_ref().and_then(|ipv6| ipv6.source_for(to, self.now_ms())).unwrap_or(Ip::ANY)
    }
}

/// The groups in which the neighbours look for these addresses.
fn groups_of(addrs: &[IpCidr]) -> [Option<Ipv6Address>; 8] {
    let mut groups = [None; 8];
    for (place, cidr) in groups.iter_mut().zip(addrs) {
        if let IpAddress::Ipv6(address) = cidr.address() {
            let mut group = Ipv6Address::new(0xFF02, 0, 0, 0, 0, 1, 0xFF00, 0).octets();
            group[13..].copy_from_slice(&address.octets()[13..]);
            *place = Some(Ipv6Address::from_octets(group));
        }
    }
    groups
}
