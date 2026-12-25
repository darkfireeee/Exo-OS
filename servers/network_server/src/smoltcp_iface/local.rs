//! Datagrams from one program of this machine to another.
//!
//! A socket of nobody in particular (`0.0.0.0`, `::`) hears the cable and the other programs at once. It is
//! one place of a set of the outside: what is said inside the machine is given straight to it, and never waits
//! in a queue whose next packet may be for the cable.

use super::domains::{domain_for, socket_set_for};
use crate::loopback_dev::{Given, LoopbackIpDevice};
use super::storage::{ip_addr, smoltcp_now_ms, UDP_BUFFER_SIZE};
use super::SmoltcpIface;
use crate::dhcp::DHCP_CLIENT_PORT;
use crate::socket_table::{SocketKind, SocketSnapshot};
use core::cell::UnsafeCell;
use exo_syscall_abi as syscall;
use exo_syscall_abi::Ip;
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{Icmpv4Packet, Icmpv6Packet, IpProtocol, IpRepr, UdpPacket, UdpRepr};

/// Of IPv6, the longest one, and of UDP.
const HEADERS: usize = 40 + 8;
const HOPS: u8 = 64;

struct Packet(UnsafeCell<[u8; HEADERS + UDP_BUFFER_SIZE]>);

// SAFETY: only borrowed under NETWORK_SERVICE.
unsafe impl Sync for Packet {}

static PACKET: Packet = Packet(UnsafeCell::new([0; HEADERS + UDP_BUFFER_SIZE]));

/// Writes the packet in `out` and returns its size.
fn write(snapshot: &SocketSnapshot, data: &[u8], out: &mut [u8]) -> Result<usize, i64> {
    let to = snapshot.remote_addr;
    let from = match snapshot.local_addr {
        ip if !ip.is_any() => ip,
        _ if to.is_v4() => Ip::LOOPBACK_V4,
        _ => Ip::LOOPBACK_V6,
    };
    if from.is_v4() != to.is_v4() {
        return Err(syscall::EINVAL);
    }
    let (source, target) = (ip_addr(from), ip_addr(to));
    let (protocol, size) = match (snapshot.kind, to.is_v4()) {
        (SocketKind::Udp, _) => (IpProtocol::Udp, 8 + data.len()),
        (_, true) => (IpProtocol::Icmp, data.len()),
        (_, false) => (IpProtocol::Icmpv6, data.len()),
    };
    let header = IpRepr::new(source, target, protocol, size, HOPS);
    let start = header.header_len();
    // What the sockets of ICMP have room for.
    const LARGEST_ECHO: usize = 2048;
    let largest = if protocol == IpProtocol::Udp { out.len() } else { LARGEST_ECHO };
    let whole = out.get_mut(..start + size).filter(|whole| whole.len() <= largest && data.len() <= UDP_BUFFER_SIZE);
    let whole = whole.ok_or(syscall::EMSGSIZE)?;
    let checksums = ChecksumCapabilities::default();
    header.emit(&mut *whole, &checksums);
    let body = &mut whole[start..];
    match protocol {
        IpProtocol::Udp => {
            let ports = UdpRepr { src_port: snapshot.local_port, dst_port: snapshot.remote_port };
            let write = |place: &mut [u8]| place.copy_from_slice(data);
            ports.emit(&mut UdpPacket::new_unchecked(body), &source, &target, data.len(), write, &checksums);
        }
        IpProtocol::Icmp => {
            body.copy_from_slice(data);
            Icmpv4Packet::new_unchecked(body).fill_checksum();
        }
        _ => {
            body.copy_from_slice(data);
            let (smoltcp::wire::IpAddress::Ipv6(source), smoltcp::wire::IpAddress::Ipv6(target)) = (source, target) else {
                return Err(syscall::EINVAL);
            };
            Icmpv6Packet::new_unchecked(body).fill_checksum(&source, &target);
        }
    }
    Ok(start + size)
}

impl SmoltcpIface {
    /// Gives a datagram to the program that waits for it, if there is one and it has room: UDP says no more.
    pub(super) fn send_inside(&mut self, snapshot: &SocketSnapshot, data: &[u8]) -> Result<usize, i64> {
        let now = smoltcp_now_ms(self.egress_ticks.max(self.ingress_ticks));
        self.ensure_lo_iface(now);
        // SAFETY: serialized under NETWORK_SERVICE, and nothing below comes back here.
        let packet = unsafe { &mut *PACKET.0.get() };
        let size = write(snapshot, data, packet)?;
        // This port is ours. No program of this machine gives us our address.
        let is_for_us = snapshot.kind == SocketKind::Udp && snapshot.remote_port == DHCP_CLIENT_PORT;
        if let Some(iface) = self.lo_iface.as_mut().filter(|_| !is_for_us) {
            let mut device = LoopbackIpDevice::giving(Given(&packet[..size]));
            iface.poll_ingress_single(now, &mut device, &mut socket_set_for(domain_for(&packet[..size], true)));
        }
        Ok(data.len())
    }
}
