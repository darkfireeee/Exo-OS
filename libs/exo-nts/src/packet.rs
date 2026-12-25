//! One question and its answer: NTPv4 packets with the extension fields of NTS (RFC 8915, section 5).

use alloc::vec::Vec;

use aes_siv::siv::Aes128Siv;
use aes_siv::KeyInit;

const HEADER: usize = 48;
const UNIQUE_ID: u16 = 0x0104;
const COOKIE: u16 = 0x0204;
const PLACEHOLDER: u16 = 0x0304;
const AUTHENTICATOR: u16 = 0x0404;
const NONCE: usize = 16;
/// Longest packet accepted: what one Ethernet frame carries.
pub const MAX_PACKET: usize = 1472;
/// Random bytes that a question needs.
pub const RANDOM: usize = 32 + 8 + NONCE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketError {
    /// Not an answer to this question: keep waiting for the right one.
    NotOurs,
    /// The server refuses, and says why in four letters. `NTSN`: it does not know the cookie.
    /// Not authenticated.
    Refused([u8; 4]),
    /// The server says itself that its clock is not right.
    NotSynchronized,
}

/// What an authentic answer says. The times are those of NTP: 32 bits of seconds, 32 of fraction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub received: u64,
    pub sent: u64,
    /// How wrong the server may be, compared with the reference of the world.
    pub root_error_ns: u64,
    pub cookies: Vec<Vec<u8>>,
}

pub struct Request {
    pub bytes: Vec<u8>,
    unique: [u8; 32],
    origin: [u8; 8],
}

fn field(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    let padded = body.len().next_multiple_of(4);
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&((padded + 4) as u16).to_be_bytes());
    out.extend_from_slice(body);
    out.resize(out.len() + padded - body.len(), 0);
}

/// First extension field of `bytes`: its kind, its body, and what follows.
fn split(bytes: &[u8]) -> Option<(u16, &[u8], &[u8])> {
    let (kind, rest) = bytes.split_first_chunk::<2>()?;
    let (length, rest) = rest.split_first_chunk::<2>()?;
    let length = usize::from(u16::from_be_bytes(*length));
    if !length.is_multiple_of(4) {
        return None;
    }
    let (body, rest) = rest.split_at_checked(length.checked_sub(4)?)?;
    Some((u16::from_be_bytes(*kind), body, rest))
}

impl Request {
    /// A question that uses up `cookie`, and asks for `more` others. It says nothing of the machine: no
    /// cookie is used twice, and the time sent is a random number.
    pub fn new(cookie: &[u8], more: usize, key: &[u8; 32], random: &[u8; RANDOM]) -> Self {
        let (mut unique, mut origin) = ([0; 32], [0; 8]);
        unique.copy_from_slice(&random[..32]);
        origin.copy_from_slice(&random[32..40]);
        let nonce = &random[40..];

        let mut bytes = Vec::with_capacity(MAX_PACKET);
        bytes.push(4 << 3 | 3); // version 4, client
        bytes.resize(HEADER - 8, 0);
        bytes.extend_from_slice(&origin);
        field(&mut bytes, UNIQUE_ID, &unique);
        field(&mut bytes, COOKIE, cookie);
        for _ in 0..more {
            field(&mut bytes, PLACEHOLDER, &cookie.iter().map(|_| 0).collect::<Vec<_>>());
        }
        let sealed = Aes128Siv::new(key.into()).encrypt([&bytes[..], nonce], &[]).unwrap_or_default();
        let mut body = Vec::with_capacity(4 + NONCE + sealed.len());
        body.extend_from_slice(&(NONCE as u16).to_be_bytes());
        body.extend_from_slice(&(sealed.len() as u16).to_be_bytes());
        body.extend_from_slice(nonce);
        body.extend_from_slice(&sealed);
        field(&mut bytes, AUTHENTICATOR, &body);
        Self { bytes, unique, origin }
    }

    /// Checks an answer. Everything used comes from the authenticated part, except a refusal.
    pub fn check(&self, packet: &[u8], key: &[u8; 32]) -> Result<Reply, PacketError> {
        const SERVER: u8 = 4;
        let ours = |ok: bool| if ok { Ok(()) } else { Err(PacketError::NotOurs) };
        ours(packet.len() >= HEADER && packet.len() <= MAX_PACKET)?;
        ours(packet[0] & 7 == SERVER && packet[0] >> 3 & 7 == 4 && packet[24..32] == self.origin)?;

        let (mut unique, mut sealed) = (false, None);
        let mut left = &packet[HEADER..];
        while !left.is_empty() {
            let (kind, body, rest) = split(left).ok_or(PacketError::NotOurs)?;
            match kind {
                UNIQUE_ID => unique = body == self.unique,
                // What comes after is not authenticated: not read.
                AUTHENTICATOR => {
                    sealed = Some((&packet[..packet.len() - left.len()], body));
                    break;
                }
                _ => {}
            }
            left = rest;
        }
        // Only who has seen the question can answer or refuse.
        ours(unique)?;
        let stratum = packet[1];
        if stratum == 0 {
            return Err(PacketError::Refused(packet[12..16].try_into().unwrap_or_default()));
        }
        let (clear, body) = sealed.ok_or(PacketError::NotOurs)?;
        let hidden = open(clear, body, key).ok_or(PacketError::NotOurs)?;

        let mut cookies = Vec::new();
        let mut left = &hidden[..];
        while !left.is_empty() {
            let (kind, body, rest) = split(left).ok_or(PacketError::NotOurs)?;
            if kind == COOKIE && !body.is_empty() && body.len() <= super::ke::MAX_COOKIE && cookies.len() < super::ke::MAX_COOKIES {
                cookies.push(body.to_vec());
            }
            left = rest;
        }
        let short = |at: usize| u64::from(u32::from_be_bytes(packet[at..at + 4].try_into().unwrap_or_default()));
        let long = |at: usize| short(at) << 32 | short(at + 4);
        let to_ns = |fixed: u64| (fixed * 1_000_000_000) >> 16;
        let reply = Reply {
            received: long(32),
            sent: long(40),
            root_error_ns: to_ns(short(4)) / 2 + to_ns(short(8)),
            cookies,
        };
        const NOT_SYNCHRONIZED: u8 = 3;
        if packet[0] >> 6 == NOT_SYNCHRONIZED || stratum > 15 || reply.received == 0 || reply.sent == 0 {
            return Err(PacketError::NotSynchronized);
        }
        Ok(reply)
    }
}

/// Decrypts the body of the authenticator, that also covers `clear`.
fn open(clear: &[u8], body: &[u8], key: &[u8; 32]) -> Option<Vec<u8>> {
    let (nonce_size, rest) = body.split_first_chunk::<2>()?;
    let (sealed_size, rest) = rest.split_first_chunk::<2>()?;
    let (nonce_size, sealed_size) = (u16::from_be_bytes(*nonce_size).into(), usize::from(u16::from_be_bytes(*sealed_size)));
    let nonce = rest.get(..nonce_size).filter(|nonce| !nonce.is_empty())?;
    let sealed = rest.get(usize::next_multiple_of(nonce_size, 4)..)?.get(..sealed_size)?;
    Aes128Siv::new(key.into()).decrypt([clear, nonce], sealed).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const TO_SERVER: [u8; 32] = [7; 32];
    pub const TO_CLIENT: [u8; 32] = [9; 32];

    fn random(seed: u8) -> [u8; RANDOM] {
        core::array::from_fn(|i| (i as u8).wrapping_mul(29) ^ seed)
    }

    /// The other side, as RFC 8915 describes it.
    fn answer(request: &[u8], change: impl FnOnce(&mut [u8]), key: &[u8; 32]) -> Vec<u8> {
        let mut packet = alloc::vec![0; HEADER];
        packet[0] = 4 << 3 | 4;
        packet[1] = 2;
        packet[4..8].copy_from_slice(&0x0000_8000u32.to_be_bytes()); // root delay: 0.5 s
        packet[8..12].copy_from_slice(&0x0000_4000u32.to_be_bytes()); // dispersion: 0.25 s
        packet[24..32].copy_from_slice(&request[40..48]);
        packet[32..40].copy_from_slice(&(0xED00_0000u64 << 32 | 1 << 31).to_be_bytes());
        packet[40..48].copy_from_slice(&(0xED00_0001u64 << 32).to_be_bytes());
        change(&mut packet);
        let (_, unique, _) = split(&request[HEADER..]).unwrap();
        field(&mut packet, UNIQUE_ID, unique);
        let mut hidden = Vec::new();
        field(&mut hidden, COOKIE, &[0xC0; 100]);
        field(&mut hidden, COOKIE, &[0xC1; 100]);
        let nonce = [5; 16];
        let sealed = Aes128Siv::new(key.into()).encrypt([&packet[..], &nonce], &hidden).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&16u16.to_be_bytes());
        body.extend_from_slice(&(sealed.len() as u16).to_be_bytes());
        body.extend_from_slice(&nonce);
        body.extend_from_slice(&sealed);
        field(&mut packet, AUTHENTICATOR, &body);
        packet
    }

    #[test]
    fn a_question_is_what_the_server_expects() {
        let request = Request::new(&[0xAB; 100], 2, &TO_SERVER, &random(1));
        let (kind, unique, rest) = split(&request.bytes[HEADER..]).unwrap();
        assert_eq!((request.bytes[0], kind, unique), (0x23, UNIQUE_ID, &random(1)[..32]));
        let (kind, cookie, rest) = split(rest).unwrap();
        assert_eq!((kind, cookie), (COOKIE, &[0xAB; 100][..]));
        let (kind, empty, rest) = split(rest).unwrap();
        assert_eq!((kind, empty), (PLACEHOLDER, &[0; 100][..]));
        let (_, _, rest) = split(rest).unwrap();
        let (kind, body, end) = split(rest).unwrap();
        assert_eq!((kind, end.len()), (AUTHENTICATOR, 0));
        let clear = &request.bytes[..request.bytes.len() - rest.len()];
        assert_eq!(open(clear, body, &TO_SERVER), Some(Vec::new()));
        assert_eq!(open(clear, body, &TO_CLIENT), None);
    }

    #[test]
    fn a_good_answer_is_read() {
        let request = Request::new(&[0xAB; 100], 1, &TO_SERVER, &random(1));
        let reply = request.check(&answer(&request.bytes, |_| (), &TO_CLIENT), &TO_CLIENT).unwrap();
        assert_eq!((reply.received, reply.sent), (0xED00_0000 << 32 | 1 << 31, 0xED00_0001 << 32));
        assert_eq!(reply.root_error_ns, 500_000_000);
        assert_eq!(reply.cookies, [[0xC0; 100].to_vec(), [0xC1; 100].to_vec()]);
    }

    #[test]
    fn nobody_on_the_way_can_change_anything() {
        let request = Request::new(&[0xAB; 100], 1, &TO_SERVER, &random(1));
        let good = answer(&request.bytes, |_| (), &TO_CLIENT);
        for at in 0..good.len() {
            for bit in 0..8 {
                let mut altered = good.clone();
                altered[at] ^= 1 << bit;
                // A refusal is not authenticated: it gives no time.
                assert!(matches!(request.check(&altered, &TO_CLIENT), Err(PacketError::NotOurs | PacketError::Refused(_))), "{at}.{bit}");
            }
        }
        for end in 0..good.len() {
            assert_eq!(request.check(&good[..end], &TO_CLIENT), Err(PacketError::NotOurs), "{end}");
        }
        // What is added after the authenticator is not read.
        let mut longer = good.clone();
        field(&mut longer, COOKIE, &[0xEE; 100]);
        assert_eq!(request.check(&longer, &TO_CLIENT).unwrap().cookies.len(), 2);
    }

    #[test]
    fn old_answers_and_other_keys_are_refused() {
        let first = Request::new(&[0xAB; 100], 1, &TO_SERVER, &random(1));
        let second = Request::new(&[0xAB; 100], 1, &TO_SERVER, &random(2));
        let old = answer(&first.bytes, |_| (), &TO_CLIENT);
        assert_eq!(second.check(&old, &TO_CLIENT), Err(PacketError::NotOurs));
        assert_eq!(first.check(&answer(&first.bytes, |_| (), &TO_SERVER), &TO_CLIENT), Err(PacketError::NotOurs));
        // The question itself, sent back.
        assert_eq!(first.check(&first.bytes, &TO_SERVER), Err(PacketError::NotOurs));
    }

    #[test]
    fn a_server_that_is_lost_gives_no_time() {
        let request = Request::new(&[0xAB; 100], 1, &TO_SERVER, &random(1));
        let check = |change: fn(&mut [u8])| request.check(&answer(&request.bytes, change, &TO_CLIENT), &TO_CLIENT);
        assert_eq!(check(|p| p[0] |= 0xC0), Err(PacketError::NotSynchronized));
        assert_eq!(check(|p| p[1] = 16), Err(PacketError::NotSynchronized));
        assert_eq!(check(|p| p[40..48].fill(0)), Err(PacketError::NotSynchronized));
        assert_eq!(check(|p| { p[1] = 0; p[12..16].copy_from_slice(b"NTSN") }), Err(PacketError::Refused(*b"NTSN")));
    }
}
