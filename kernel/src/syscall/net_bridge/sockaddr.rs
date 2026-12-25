//! # syscall/net_bridge/sockaddr.rs — `sockaddr_in` and `sockaddr_in6` of the programs

use super::{AF_INET, AF_INET6};
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};
use exo_abi::errno::{EAFNOSUPPORT, EFAULT, EINVAL};
use exo_wire::Ip;

const V4_SIZE: usize = 16;
const V6_SIZE: usize = 28;
/// Without the scope, as the first programs did (RFC 2133).
const V6_LEAST: usize = 24;

/// The address of a program, for a socket of the kind that `is_v6` tells.
///
/// The flow and the scope of IPv6 are not used: there is one network card.
pub(super) fn read(at: u64, size: u64, is_v6: bool) -> Result<(Ip, u16), i64> {
    let mut raw = [0u8; V6_SIZE];
    let size = (size as usize).min(V6_SIZE);
    if at == 0 || size < V4_SIZE {
        return Err(EINVAL);
    }
    copy_from_user(raw.as_mut_ptr(), at as *const u8, size).map_err(|_| EFAULT)?;
    let port = u16::from_be_bytes([raw[2], raw[3]]);
    match u16::from_ne_bytes([raw[0], raw[1]]) {
        AF_INET => Ok((Ip::v4(u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]])), port)),
        AF_INET6 if !is_v6 => Err(EAFNOSUPPORT),
        AF_INET6 if size < V6_LEAST => Err(EINVAL),
        AF_INET6 => {
            let mut ip = Ip::ANY;
            ip.0.copy_from_slice(&raw[8..24]);
            Ok((ip, port))
        }
        _ => Err(EAFNOSUPPORT),
    }
}

/// As the kernel gives it to a program, and its size.
fn bytes(is_v6: bool, ip: Ip, port: u16) -> ([u8; V6_SIZE], usize) {
    let mut raw = [0u8; V6_SIZE];
    raw[2..4].copy_from_slice(&port.to_be_bytes());
    if is_v6 {
        raw[..2].copy_from_slice(&AF_INET6.to_ne_bytes());
        raw[8..24].copy_from_slice(&ip.0);
        (raw, V6_SIZE)
    } else {
        raw[..2].copy_from_slice(&AF_INET.to_ne_bytes());
        raw[4..8].copy_from_slice(&ip.as_v4().unwrap_or(0).to_be_bytes());
        (raw, V4_SIZE)
    }
}

/// Writes at most `room` bytes of an address, and returns the size of the whole.
pub(super) fn give(at: u64, room: u32, is_v6: bool, (ip, port): (Ip, u16)) -> Result<u32, i64> {
    let (raw, size) = bytes(is_v6, ip, port);
    let written = size.min(room as usize);
    if at != 0 && written != 0 {
        copy_to_user(at as *mut u8, raw.as_ptr(), written).map_err(|_| EFAULT)?;
    }
    Ok(size as u32)
}

/// The same, for the calls that give and take the size in the same place.
pub(super) fn give_with_size(at: u64, size_at: u64, is_v6: bool, end: (Ip, u16)) -> Result<(), i64> {
    if at == 0 {
        return Ok(());
    }
    if size_at == 0 {
        return Err(EFAULT);
    }
    let room = read_user_typed::<u32>(size_at).map_err(|_| EFAULT)?;
    if room > i32::MAX as u32 {
        return Err(EINVAL);
    }
    let size = give(at, room, is_v6, end)?;
    write_user_typed(size_at, size).map_err(|_| EFAULT)
}

#[cfg(test)]
mod tests {
    use super::*;

    const V6: Ip = Ip([0x20, 1, 0xD, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);

    fn read_bytes(raw: &[u8], is_v6: bool) -> Result<(Ip, u16), i64> {
        read(raw.as_ptr() as u64, raw.len() as u64, is_v6)
    }

    #[test]
    fn there_and_back() {
        for (is_v6, ip) in [(true, V6), (true, Ip::v4(0x7F00_0001)), (true, Ip::ANY), (false, Ip::v4(0x0A00_0202)), (false, Ip::ANY_V4)] {
            let (raw, size) = bytes(is_v6, ip, 0x1234);
            assert_eq!(read_bytes(&raw[..size], is_v6), Ok((ip, 0x1234)));
        }
        let (raw, _) = bytes(false, Ip::v4(1), 5);
        assert_eq!(read_bytes(&raw[..16], true), Ok((Ip::v4(1), 5)));
        let (raw, _) = bytes(true, V6, 5);
        assert_eq!(read_bytes(&raw, false), Err(EAFNOSUPPORT));
        assert_eq!((read_bytes(&raw[..23], true), read_bytes(&raw[..24], true)), (Err(EINVAL), Ok((V6, 5))));
        assert_eq!(read_bytes(&[1; 28], true), Err(EAFNOSUPPORT));
    }

    /// A program with room for IPv4 only must not have the end of an IPv6 address in its other variables.
    #[test]
    fn never_more_than_the_room() {
        for room in [0u32, 1, 15, 16, 27, 28, 200] {
            let (mut out, mut size) = ([0xAAu8; 40], room);
            give_with_size(out.as_mut_ptr() as u64, &raw mut size as u64, true, (V6, 7)).unwrap();
            assert_eq!(size, 28);
            assert!(out[(room as usize).min(28)..].iter().all(|&byte| byte == 0xAA), "{room}");
        }
        let (mut out, mut size) = ([0u8; 40], u32::MAX);
        assert_eq!(give_with_size(out.as_mut_ptr() as u64, &raw mut size as u64, true, (V6, 7)), Err(EINVAL));
    }
}
