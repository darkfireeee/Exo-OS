//! Key establishment: one exchange of records inside a TLS 1.3 session (RFC 8915, section 4).

use alloc::vec::Vec;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256, Sha384};

pub const ALPN: &[u8] = b"ntske/1";
pub const DEFAULT_PORT: u16 = 4460;
const NTP_PORT: u16 = 123;

const NTPV4: u16 = 0;
/// AEAD_AES_SIV_CMAC_256, the one that every server has.
const AES_SIV: u16 = 15;

const CRITICAL: u16 = 0x8000;
const END: u16 = 0;
const NEXT_PROTOCOL: u16 = 1;
const ERROR: u16 = 2;
const WARNING: u16 = 3;
const AEAD: u16 = 4;
const COOKIE: u16 = 5;
const SERVER: u16 = 6;
const PORT: u16 = 7;

/// More than any server sends; the memory that a hostile one can take is bounded.
pub const MAX_COOKIES: usize = 8;
pub const MAX_COOKIE: usize = 512;
/// Longest message accepted.
pub const MAX_MESSAGE: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeError {
    Malformed,
    /// Error or warning of the server, with its number.
    Refused(u16),
    /// A record that must be understood, and is not.
    Unknown(u16),
    /// The server chose something that was not offered.
    NotOffered,
    NoCookie,
    /// The server sends to another machine by its name, which nobody has allowed.
    OtherServer,
}

/// What the server gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Granted {
    pub cookies: Vec<Vec<u8>>,
    /// Where to ask the time, if it is not the same machine.
    pub address: Option<[u8; 4]>,
    pub port: u16,
}

fn record(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
}

/// The whole message of the client.
pub fn request() -> Vec<u8> {
    let mut out = Vec::new();
    record(&mut out, CRITICAL | NEXT_PROTOCOL, &NTPV4.to_be_bytes());
    record(&mut out, CRITICAL | AEAD, &AES_SIV.to_be_bytes());
    record(&mut out, CRITICAL | END, &[]);
    out
}

/// First record of `bytes`: its kind, its body, and what follows.
fn split(bytes: &[u8]) -> Option<(u16, &[u8], &[u8])> {
    let (kind, rest) = bytes.split_first_chunk::<2>()?;
    let (length, rest) = rest.split_first_chunk::<2>()?;
    let (body, rest) = rest.split_at_checked(u16::from_be_bytes(*length).into())?;
    Some((u16::from_be_bytes(*kind), body, rest))
}

/// Length of the message at the start of `bytes`, once it is complete.
pub fn message_len(bytes: &[u8]) -> Option<usize> {
    let mut left = bytes;
    loop {
        let (kind, _, rest) = split(left)?;
        left = rest;
        if kind & !CRITICAL == END {
            return Some(bytes.len() - left.len());
        }
    }
}

fn number(body: &[u8]) -> Result<u16, KeError> {
    body.try_into().map(u16::from_be_bytes).map_err(|_| KeError::Malformed)
}

/// Reads four decimal numbers.
fn ipv4(text: &[u8]) -> Option<[u8; 4]> {
    let mut parts = core::str::from_utf8(text).ok()?.split('.');
    let mut out = [0; 4];
    for byte in &mut out {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *byte = part.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// Reads the whole answer of the server.
pub fn parse(message: &[u8]) -> Result<Granted, KeError> {
    let (mut protocol, mut aead) = (None, None);
    let mut granted = Granted { cookies: Vec::new(), address: None, port: NTP_PORT };
    let mut left = message;
    loop {
        let (kind, body, rest) = split(left).ok_or(KeError::Malformed)?;
        left = rest;
        match kind & !CRITICAL {
            END if body.is_empty() && left.is_empty() => break,
            NEXT_PROTOCOL if protocol.is_none() => protocol = Some(number(body)?),
            AEAD if aead.is_none() => aead = Some(number(body)?),
            ERROR | WARNING => return Err(KeError::Refused(number(body)?)),
            COOKIE if !body.is_empty() && body.len() <= MAX_COOKIE => {
                if granted.cookies.len() < MAX_COOKIES {
                    granted.cookies.push(body.to_vec());
                }
            }
            SERVER if granted.address.is_none() => granted.address = Some(ipv4(body).ok_or(KeError::OtherServer)?),
            PORT => granted.port = number(body)?,
            END | NEXT_PROTOCOL | AEAD | COOKIE | SERVER => return Err(KeError::Malformed),
            unknown if kind & CRITICAL != 0 => return Err(KeError::Unknown(unknown)),
            _ => {}
        }
    }
    if protocol != Some(NTPV4) || aead != Some(AES_SIV) {
        return Err(KeError::NotOffered);
    }
    if granted.cookies.is_empty() || granted.port == 0 {
        return Err(KeError::NoCookie);
    }
    Ok(granted)
}

/// One key for each direction.
#[derive(Clone, PartialEq, Eq)]
pub struct Keys {
    pub to_server: [u8; 32],
    pub to_client: [u8; 32],
}

impl Keys {
    /// Derives the keys from the exporter secret of the TLS 1.3 session, that has the size of the hash
    /// of its cipher suite. `None` for a size that no suite has.
    pub fn from_exporter_secret(secret: &[u8]) -> Option<Self> {
        let key = |direction: u8| {
            let [p1, p2] = NTPV4.to_be_bytes();
            let [a1, a2] = AES_SIV.to_be_bytes();
            export(secret, b"EXPORTER-network-time-security", &[p1, p2, a1, a2, direction])
        };
        Some(Self { to_server: key(0)?, to_client: key(1)? })
    }
}

/// `TLS-Exporter` of RFC 8446, section 7.5, for 32 bytes.
fn export(secret: &[u8], label: &[u8], context: &[u8]) -> Option<[u8; 32]> {
    let mut out = [0; 32];
    match secret.len() {
        32 => {
            let derived = expand_256(secret, label, &Sha256::digest([]), 32);
            out.copy_from_slice(&expand_256(&derived, b"exporter", &Sha256::digest(context), 32));
        }
        48 => {
            let derived = expand_384(secret, label, &Sha384::digest([]), 48);
            out.copy_from_slice(&expand_384(&derived, b"exporter", &Sha384::digest(context), 32)[..32]);
        }
        _ => return None,
    }
    Some(out)
}

/// `HkdfLabel`, and the number of the first block: no more than one is needed here.
fn hkdf_label(label: &[u8], context: &[u8], length: u16) -> Vec<u8> {
    const PREFIX: &[u8] = b"tls13 ";
    let mut info = Vec::new();
    info.extend_from_slice(&length.to_be_bytes());
    info.push((PREFIX.len() + label.len()) as u8);
    info.extend_from_slice(PREFIX);
    info.extend_from_slice(label);
    info.push(context.len() as u8);
    info.extend_from_slice(context);
    info.push(1);
    info
}

fn expand_256(secret: &[u8], label: &[u8], context: &[u8], length: u16) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret).expect("any size is a key");
    mac.update(&hkdf_label(label, context, length));
    mac.finalize().into_bytes().into()
}

fn expand_384(secret: &[u8], label: &[u8], context: &[u8], length: u16) -> [u8; 48] {
    let mut mac = <Hmac<Sha384> as KeyInit>::new_from_slice(secret).expect("any size is a key");
    mac.update(&hkdf_label(label, context, length));
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn answer(records: &[(u16, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        records.iter().for_each(|(kind, body)| record(&mut out, *kind, body));
        out
    }

    const GOOD: [(u16, &[u8]); 5] =
        [(0x8001, &[0, 0]), (4, &[0, 15]), (5, b"cookie one"), (5, b"cookie two"), (0x8000, &[])];

    #[test]
    fn a_good_answer_gives_its_cookies() {
        let message = answer(&GOOD);
        let granted = parse(&message).unwrap();
        assert_eq!(granted.cookies, [b"cookie one".to_vec(), b"cookie two".to_vec()]);
        assert_eq!((granted.address, granted.port), (None, 123));
        assert_eq!(message_len(&message), Some(message.len()));

        let mut other = GOOD.to_vec();
        other.splice(2..2, [(0x8006, &b"192.0.2.7"[..]), (0x8007, &[0x2B, 0x67]), (99, b"unknown, not critical")]);
        let granted = parse(&answer(&other)).unwrap();
        assert_eq!((granted.address, granted.port), (Some([192, 0, 2, 7]), 11111));
    }

    #[test]
    fn a_message_is_never_read_past_its_end() {
        let message = answer(&GOOD);
        for end in 0..message.len() {
            assert_eq!(message_len(&message[..end]), None, "{end}");
            assert_eq!(parse(&message[..end]), Err(KeError::Malformed), "{end}");
        }
        let mut more = message.clone();
        more.push(0);
        assert_eq!(message_len(&more), Some(message.len()));
        assert_eq!(parse(&more), Err(KeError::Malformed));
        for at in 0..message.len() {
            for bit in 0..8 {
                let mut altered = message.clone();
                altered[at] ^= 1 << bit;
                let _ = (parse(&altered), message_len(&altered));
            }
        }
    }

    #[test]
    fn a_server_cannot_impose_anything() {
        let with = |at: usize, new: (u16, &'static [u8])| {
            let mut records = GOOD.to_vec();
            records[at] = new;
            parse(&answer(&records))
        };
        assert_eq!(with(0, (0x8001, &[0, 1])), Err(KeError::NotOffered));
        assert_eq!(with(1, (4, &[0, 1])), Err(KeError::NotOffered));
        assert_eq!(with(1, (0x8063, b"?")), Err(KeError::Unknown(99)));
        assert_eq!(with(1, (2, &[0, 1])), Err(KeError::Refused(1)));
        assert_eq!(with(1, (0x8001, &[0, 0])), Err(KeError::Malformed));
        for name in ["time.example.org", "1.2.3", "1.2.3.4.5", "1.2.3.256", "+1.2.3.4", ""] {
            assert_eq!(parse(&answer(&[(6, name.as_bytes()), (0x8000, &[])])), Err(KeError::OtherServer), "{name}");
        }
        assert_eq!(parse(&answer(&[GOOD[0], GOOD[1], GOOD[4]])), Err(KeError::NoCookie));
        let long = vec![1; MAX_COOKIE + 1];
        assert_eq!(parse(&answer(&[GOOD[0], GOOD[1], (5, &long), GOOD[4]])), Err(KeError::Malformed));
        let many = [&[GOOD[0], GOOD[1]][..], &[(5, &b"c"[..]); 100], &[GOOD[4]]].concat();
        assert_eq!(parse(&answer(&many)).unwrap().cookies.len(), MAX_COOKIES);
    }
}
