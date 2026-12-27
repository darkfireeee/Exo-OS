//! Kinds and states of sockets.

use exo_syscall_abi as syscall;
use exo_syscall_abi::Ip;


pub const MAX_SOCKETS: usize = 64;
pub(super) const HANDLE_TAG: u32 = 0x4000_0000;
pub(super) const HANDLE_TAG_MASK: u32 = 0xf000_0000;
pub(super) const HANDLE_GENERATION_MASK: u32 = 0x0fff;
pub(super) const HANDLE_INDEX_MASK: u32 = 0xffff;
const AF_INET: u32 = 2;
const AF_INET6: u32 = 10;
const IPPROTO_ICMPV6: u32 = 58;
const SOCK_STREAM: u32 = 1;
const SOCK_DGRAM: u32 = 2;
const SOCK_RAW: u32 = 3;
const SOCK_TYPE_MASK: u32 = 0x0f;

/// FIX-11: Strict kernel-attested authorization for `SOCK_RAW`.
/// Removes both the hardcoded static PID list and the insecure `|| sender_pid >= 18` bypass.
/// - `InitServer` / `NetworkServer` may open `SOCK_RAW` (protocol 0 or ICMP=1).
/// - `ExoCompositor` / `Exosh` may open ICMP-only (`protocol == 1`) for built-in ping diagnostics.
/// - Any unprivileged Ring 3 process (`SVC_UNKNOWN`) is strictly denied with `EPERM`.
#[inline]
pub const fn service_allows_raw_socket(sender_pid: u32, service_class: u8, protocol: u32) -> bool {
    if sender_pid == 1
        || service_class == syscall::SVC_INIT_SERVER
        || service_class == syscall::SVC_NETWORK_SERVER
    {
        return matches!(protocol, 0 | 1 | IPPROTO_ICMPV6);
    }
    if matches!(protocol, 1 | IPPROTO_ICMPV6)
        && (service_class == syscall::SVC_EXO_COMPOSITOR || service_class == syscall::SVC_EXOSH)
    {
        return true;
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketKind {
    Tcp,
    Udp,
    Raw,
}

impl SocketKind {
    pub fn from_domain_type_for_service(
        domain: u32,
        ty: u32,
        protocol: u32,
        sender_pid: u32,
        service_class: u8,
    ) -> Result<Self, i64> {
        let icmp = match domain {
            AF_INET => 1,
            AF_INET6 => IPPROTO_ICMPV6,
            _ => return Err(syscall::EAFNOSUPPORT),
        };
        match ty & SOCK_TYPE_MASK {
            SOCK_STREAM => Ok(Self::Tcp),
            SOCK_DGRAM => Ok(Self::Udp),
            SOCK_RAW if protocol == 0 || protocol == icmp => {
                if service_allows_raw_socket(sender_pid, service_class, protocol) {
                    Ok(Self::Raw)
                } else {
                    Err(syscall::EPERM)
                }
            }
            SOCK_RAW => Err(syscall::EOPNOTSUPP),
            _ => Err(syscall::EINVAL),
        }
    }

    pub fn from_domain_type_privileged(
        domain: u32,
        ty: u32,
        protocol: u32,
        sender_pid: u32,
    ) -> Result<Self, i64> {
        let class = if sender_pid == 1 {
            syscall::SVC_INIT_SERVER
        } else {
            syscall::SVC_UNKNOWN
        };
        Self::from_domain_type_for_service(domain, ty, protocol, sender_pid, class)
    }

    /// For the domains that this function has accepted.
    pub const fn is_v6(domain: u32) -> bool {
        domain == AF_INET6
    }

    pub fn from_domain_type(domain: u32, ty: u32, protocol: u32) -> Result<Self, i64> {
        Self::from_domain_type_privileged(domain, ty, protocol, 1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SocketState {
    Closed,
    Open,
    Bound,
    Listening,
    Connecting,
    Connected,
    Shutdown,
}

/// Tells `exo_shield` that a program did not get what it wanted at an address: one that tries them all is confined.
pub fn report_no_answer(pid: u32, addr: Ip, port: u16) {
    let bytes = addr.0;
    let half = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| bytes[at + i]));
    let place = half(0).rotate_left(29) ^ half(8).rotate_left(7) ^ u64::from(port).wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    syscall::report_to_shield(pid, place);
}

/// Whether a socket of this kind has anything to do with an address.
pub(super) const fn speaks(is_v6: bool, only_v6: bool, ip: Ip) -> bool {
    if ip.is_v4() { !is_v6 || !only_v6 } else { is_v6 }
}
