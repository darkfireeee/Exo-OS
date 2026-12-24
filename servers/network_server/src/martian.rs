//! Packets that no cable can bring.
//!
//! What comes from this machine itself is trusted more than the rest: `127.0.0.1` and `::1` need no pact,
//! and programs give them rights. Somebody on the link can write any address on a packet, so those that
//! only have a meaning inside a machine are refused at the door (RFC 1122, RFC 4291, RFC 5156).

use exo_syscall_abi::Ip;

/// Whether a frame says that it comes from, or goes to, the inside of a machine.
pub fn is_martian(frame: &[u8]) -> bool {
    let Some((from, to)) = ends(frame) else { return false };
    let is_v6 = frame[12] == 0x86;
    // An IPv4 address inside an IPv6 packet would be taken for one that came by IPv4.
    let is_wrong = |ip: Ip| ip.is_loopback() || is_v6 && ip.is_v4();
    is_wrong(from) || is_wrong(to) || from.is_multicast()
}

fn ends(frame: &[u8]) -> Option<(Ip, Ip)> {
    let packet = frame.get(14..)?;
    let v4 = |at: usize| Some(Ip::v4(u32::from_be_bytes(*packet.get(at..)?.first_chunk()?)));
    let v6 = |at: usize| Some(Ip(*packet.get(at..)?.first_chunk()?));
    match frame[12..14] {
        [0x08, 0x00] => Some((v4(12)?, v4(16)?)),
        [0x86, 0xDD] => Some((v6(8)?, v6(24)?)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::net::IpAddr;
    use std::vec::Vec;

    fn frame(from: &str, to: &str) -> Vec<u8> {
        let mut frame = std::vec![2, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 2];
        match (from.parse().unwrap(), to.parse().unwrap()) {
            (IpAddr::V4(from), IpAddr::V4(to)) => {
                frame.extend_from_slice(&[8, 0, 0x45, 0, 0, 20, 0, 0, 0, 0, 64, 17, 0, 0]);
                frame.extend(from.octets().into_iter().chain(to.octets()));
            }
            (IpAddr::V6(from), IpAddr::V6(to)) => {
                frame.extend_from_slice(&[0x86, 0xDD, 0x60, 0, 0, 0, 0, 0, 59, 64]);
                frame.extend(from.octets().into_iter().chain(to.octets()));
            }
            _ => unreachable!(),
        }
        frame
    }

    #[test]
    fn nobody_outside_is_this_machine() {
        for (from, to) in [
            ("127.0.0.1", "10.0.2.15"), ("127.9.9.9", "10.0.2.15"), ("10.0.2.2", "127.0.0.1"), ("224.0.0.1", "10.0.2.15"),
            ("::1", "2001:db8::2"), ("2001:db8::1", "::1"), ("::ffff:127.0.0.1", "2001:db8::2"), ("::ffff:10.0.2.2", "2001:db8::2"),
            ("2001:db8::1", "::ffff:10.0.2.15"), ("ff02::1", "2001:db8::2"),
        ] {
            assert!(is_martian(&frame(from, to)), "{from} {to}");
        }
        for (from, to) in [
            ("10.0.2.2", "10.0.2.15"), ("0.0.0.0", "255.255.255.255"), ("10.0.2.2", "224.0.0.251"), ("128.0.0.1", "126.255.255.255"),
            ("::", "ff02::1:ff00:1"), ("fe80::1", "ff02::1"), ("2001:db8::1", "2001:db8::2"), ("::2", "2001:db8::2"),
        ] {
            assert!(!is_martian(&frame(from, to)), "{from} {to}");
        }
    }

    #[test]
    fn a_short_frame_is_left_to_the_stack() {
        for whole in [frame("127.0.0.1", "127.0.0.1"), frame("::1", "::1")] {
            for size in 0..whole.len() {
                assert!(!is_martian(&whole[..size]), "{size}");
            }
        }
        assert!(!is_martian(&[0; 60]));
    }
}
