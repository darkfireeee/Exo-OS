//! Size of the pieces of TCP over IPv6.
//!
//! IPv6 routers never cut a packet: they drop those that are too large for the next link and say so,
//! when nothing on the way hides it. Every link carries 1280 bytes. Both sides are therefore told to
//! send no more, when a connection opens: this costs 4 % and works everywhere.

/// 1280 bytes, without the headers of IPv6 and TCP.
const LARGEST: u16 = 1220;

/// Changes the largest piece that a frame announces, if it opens a TCP connection over IPv6.
pub fn limit(frame: &mut [u8]) {
    const ETHERNET: usize = 14;
    const TCP: usize = ETHERNET + 40;
    const SYN: u8 = 2;
    if frame.len() < TCP + 20 || frame[12..14] != [0x86, 0xDD] || frame[ETHERNET + 6] != 6 || frame[TCP + 13] & SYN == 0 {
        return;
    }
    let end = (TCP + usize::from(frame[TCP + 12] >> 4) * 4).min(frame.len());
    let mut at = TCP + 20;
    while at + 4 <= end {
        match frame[at] {
            0 => return,
            1 => at += 1,
            2 if frame[at + 1] == 4 => {
                let old = u16::from_be_bytes([frame[at + 2], frame[at + 3]]);
                if old > LARGEST {
                    frame[at + 2..at + 4].copy_from_slice(&LARGEST.to_be_bytes());
                    // RFC 1624: the sum changes as much as the number does. On an odd byte, both are swapped.
                    let swap = |number: u16| if (at - TCP) % 2 == 0 { number } else { number.swap_bytes() };
                    let sum = u16::from_be_bytes([frame[TCP + 16], frame[TCP + 17]]);
                    let mut total = u32::from(!sum) + u32::from(!swap(old)) + u32::from(swap(LARGEST));
                    total = (total & 0xFFFF) + (total >> 16);
                    total = (total & 0xFFFF) + (total >> 16);
                    frame[TCP + 16..TCP + 18].copy_from_slice(&(!(total as u16)).to_be_bytes());
                }
                return;
            }
            _ => at += usize::from(frame[at + 1]).max(2),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use smoltcp::phy::ChecksumCapabilities;
    use smoltcp::wire::*;
    use std::vec::Vec;

    fn frame(options: &[u8], flags: u8) -> Vec<u8> {
        let mut frame = std::vec![2, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 2, 0x86, 0xDD, 0x60, 0, 0, 0, 0, 20 + options.len() as u8, 6, 64];
        frame.extend((0..32).map(|i| i * 7 + 32));
        frame.extend_from_slice(&[0x12, 0x34, 0, 80, 1, 2, 3, 4, 0, 0, 0, 0, ((20 + options.len()) as u8) << 2, flags, 0xFF, 0xFF, 0, 0, 0, 0]);
        frame.extend_from_slice(options);
        let (from, to) = addresses(&frame);
        TcpPacket::new_unchecked(&mut frame[54..]).fill_checksum(&from, &to);
        frame
    }

    fn addresses(frame: &[u8]) -> (IpAddress, IpAddress) {
        let at = |start: usize| IpAddress::Ipv6(Ipv6Address::from_octets(frame[start..start + 16].try_into().unwrap()));
        (at(22), at(38))
    }

    fn announced(frame: &[u8]) -> Option<u16> {
        let (from, to) = addresses(frame);
        let packet = TcpPacket::new_checked(&frame[54..]).unwrap();
        TcpRepr::parse(&packet, &from, &to, &ChecksumCapabilities::default()).expect("the checksum is right").max_seg_size
    }

    #[test]
    fn only_what_is_too_large_changes() {
        // Also after a filling, where the number starts on an odd byte.
        for options in [&[2, 4, 5, 160][..], &[1, 2, 4, 5, 160, 1, 1, 1], &[1, 1, 4, 2, 2, 4, 0x23, 0x01], &[3, 3, 7, 2, 4, 0xFF, 0xFF, 0]] {
            let mut changed = frame(options, 2);
            limit(&mut changed);
            assert_eq!(announced(&changed), Some(LARGEST), "{options:?}");
        }
        for (options, flags) in [(&[2, 4, 4, 0][..], 2), (&[2, 4, 5, 160], 16), (&[1, 1, 1, 1], 2), (&[0, 0, 2, 4, 5, 160, 0, 0], 2), (&[], 2)] {
            let (before, mut after) = (frame(options, flags), frame(options, flags));
            limit(&mut after);
            assert_eq!(before, after, "{options:?} {flags}");
        }
    }

    #[test]
    fn frames_that_are_cut_or_lie() {
        let good = frame(&[1, 2, 4, 5, 160, 1, 1, 1], 2);
        for size in 0..good.len() {
            limit(&mut good[..size].to_vec());
        }
        for at in 12..good.len() {
            for value in [0, 1, 2, 255] {
                let mut other = good.clone();
                other[at] = value;
                limit(&mut other);
            }
        }
    }
}
