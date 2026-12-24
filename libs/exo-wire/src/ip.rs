//! An address of the network, of either kind.

use core::fmt;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// 16 bytes, in the order of the network. IPv4 is written `::ffff:a.b.c.d`, as a program with an IPv6 socket
/// sees it: everything between a program and the network then handles one kind of address.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Ip(pub [u8; 16]);

impl Ip {
    /// No address, or any address of either kind.
    pub const ANY: Self = Self([0; 16]);
    pub const ANY_V4: Self = Self::v4(0);
    pub const LOOPBACK_V4: Self = Self::v4(0x7F00_0001);
    pub const LOOPBACK_V6: Self = Self([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);

    pub const fn v4(address: u32) -> Self {
        let [a, b, c, d] = address.to_be_bytes();
        Self([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, a, b, c, d])
    }

    pub const fn as_v4(self) -> Option<u32> {
        match self.0 {
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, a, b, c, d] => Some(u32::from_be_bytes([a, b, c, d])),
            _ => None,
        }
    }

    pub const fn is_v4(self) -> bool {
        self.as_v4().is_some()
    }

    /// `0.0.0.0` or `::`.
    pub const fn is_any(self) -> bool {
        let number = u128::from_be_bytes(self.0);
        number == 0 || matches!(self.as_v4(), Some(0))
    }

    /// `127.0.0.0/8` or `::1`.
    pub const fn is_loopback(self) -> bool {
        match self.as_v4() {
            Some(address) => address >> 24 == 127,
            None => u128::from_be_bytes(self.0) == 1,
        }
    }

    /// `fe80::/10`: only means something on one link.
    pub const fn is_link_local(self) -> bool {
        self.0[0] == 0xFE && self.0[1] & 0xC0 == 0x80
    }

    /// `224.0.0.0/4` or `ff00::/8`.
    pub const fn is_multicast(self) -> bool {
        match self.as_v4() {
            Some(address) => address >> 28 == 14,
            None => self.0[0] == 0xFF,
        }
    }
}

impl From<IpAddr> for Ip {
    fn from(address: IpAddr) -> Self {
        match address {
            IpAddr::V4(address) => Self::v4(address.to_bits()),
            IpAddr::V6(address) => Self(address.octets()),
        }
    }
}

impl From<Ip> for IpAddr {
    fn from(address: Ip) -> Self {
        match address.as_v4() {
            Some(v4) => Ipv4Addr::from_bits(v4).into(),
            None => Ipv6Addr::from_octets(address.0).into(),
        }
    }
}

impl fmt::Display for Ip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        IpAddr::from(*self).fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::string::ToString;

    #[test]
    fn both_kinds() {
        for (text, any, loopback, link_local, multicast) in [
            ("0.0.0.0", true, false, false, false),
            ("::", true, false, false, false),
            ("127.4.5.6", false, true, false, false),
            ("::1", false, true, false, false),
            ("::2", false, false, false, false),
            ("192.0.2.1", false, false, false, false),
            ("239.1.2.3", false, false, false, true),
            ("fe80::1", false, false, true, false),
            ("febf::1", false, false, true, false),
            ("fec0::1", false, false, false, false),
            ("ff02::1", false, false, false, true),
            ("2001:db8::7", false, false, false, false),
        ] {
            let address: IpAddr = text.parse().unwrap();
            let ip = Ip::from(address);
            assert_eq!((ip.is_any(), ip.is_loopback(), ip.is_link_local(), ip.is_multicast()), (any, loopback, link_local, multicast), "{text}");
            assert_eq!((ip.to_string().as_str(), IpAddr::from(ip), ip.is_v4()), (text, address, address.is_ipv4()));
        }
        assert_eq!(Ip::from("::ffff:10.0.2.2".parse::<IpAddr>().unwrap()), Ip::v4(0x0A00_0202));
    }
}
