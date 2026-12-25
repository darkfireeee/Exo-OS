//! DNS query encoding and bounded response parsing (RFC 1035, RFC 3596): A and AAAA
//! records, following CNAMEs inside the answer section.
//!
//! Everything here reads untrusted bytes from the network: every offset is
//! bounds-checked, compression pointers must point strictly backwards (so a
//! loop is impossible), and the number of records and CNAME hops is capped.

use crate::name::{HostName, NAME_MAX};
use exo_wire::ip::Ip;

pub const HEADER_LEN: usize = 12;
pub const TYPE_A: u16 = 1;
pub const TYPE_CNAME: u16 = 5;
pub const TYPE_AAAA: u16 = 28;
pub const CLASS_IN: u16 = 1;
/// Largest query: header + encoded name (255) + type + class.
pub const QUERY_MAX: usize = HEADER_LEN + 255 + 4;
/// Most addresses kept from one answer.
pub const MAX_ADDRS: usize = 8;
/// Most resource records examined in the answer section.
pub const MAX_RECORDS: usize = 32;
/// Longest CNAME chain followed.
pub const MAX_CNAME_HOPS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsError {
    /// Bytes that do not form a DNS message.
    Malformed,
    /// Not the answer to our query (ID, flags or question differ).
    Mismatch,
    /// The server says the name does not exist (NXDOMAIN).
    NoSuchName,
    /// Any other server error code.
    ServerFailure(u8),
    /// The answer was truncated (TC bit); retry over TCP.
    Truncated,
    /// The name exists but has no such address (after CNAMEs).
    NoAddress,
    /// The output buffer is too small.
    BufferTooSmall,
}

/// Addresses of an answer and the smallest TTL along the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    pub addrs: [Ip; MAX_ADDRS],
    pub count: usize,
    pub ttl: u32,
}

impl Answer {
    pub fn addrs(&self) -> &[Ip] {
        &self.addrs[..self.count]
    }

    /// The addresses of both answers, those of `self` first. When there are too many, each keeps half.
    pub fn and(&self, other: &Self) -> Self {
        let kept = self.count.min(MAX_ADDRS - other.count.min(MAX_ADDRS / 2));
        let mut both = Self { count: kept, ttl: self.ttl.min(other.ttl), ..*self };
        for &address in other.addrs().iter().take(MAX_ADDRS - kept) {
            both.addrs[both.count] = address;
            both.count += 1;
        }
        both
    }
}

/// What is asked about a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Its IPv4 addresses.
    A,
    /// Its IPv6 addresses.
    Aaaa,
}

impl Kind {
    const fn number(self) -> u16 {
        match self {
            Kind::A => TYPE_A,
            Kind::Aaaa => TYPE_AAAA,
        }
    }

    fn address(self, data: &[u8]) -> Result<Ip, DnsError> {
        match self {
            Kind::A => data.try_into().map(|bytes| Ip::v4(u32::from_be_bytes(bytes))),
            Kind::Aaaa => data.try_into().map(Ip),
        }
        .map_err(|_| DnsError::Malformed)
    }
}

/// Encode a recursive query for `name` with `id`. Returns the length.
pub fn encode_query(id: u16, name: &HostName, kind: Kind, out: &mut [u8]) -> Result<usize, DnsError> {
    let need = HEADER_LEN + name.as_bytes().len() + 2 + 4;
    if out.len() < need {
        return Err(DnsError::BufferTooSmall);
    }
    out[..HEADER_LEN].fill(0);
    out[0..2].copy_from_slice(&id.to_be_bytes());
    out[2] = 0x01; // RD
    out[4..6].copy_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    let mut pos = HEADER_LEN;
    for label in name.labels() {
        out[pos] = label.len() as u8;
        pos += 1;
        out[pos..pos + label.len()].copy_from_slice(label);
        pos += label.len();
    }
    out[pos] = 0;
    pos += 1;
    out[pos..pos + 2].copy_from_slice(&kind.number().to_be_bytes());
    out[pos + 2..pos + 4].copy_from_slice(&CLASS_IN.to_be_bytes());
    Ok(pos + 4)
}

/// A name decoded from a message, in normalised presentation form.
struct Decoded {
    buf: [u8; NAME_MAX],
    len: usize,
}

impl Decoded {
    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// Decode the name at `off`. Returns the name and the offset just after it in
/// the original (uncompressed) position.
fn read_name(msg: &[u8], mut off: usize) -> Result<(Decoded, usize), DnsError> {
    let mut out = Decoded {
        buf: [0; NAME_MAX],
        len: 0,
    };
    let mut end_after: Option<usize> = None;
    // Every pointer must go strictly backwards: at most `msg.len()` jumps.
    let mut lowest = off;
    loop {
        let len = *msg.get(off).ok_or(DnsError::Malformed)? as usize;
        match len & 0xC0 {
            0x00 => {
                if len == 0 {
                    if end_after.is_none() {
                        end_after = Some(off + 1);
                    }
                    break;
                }
                let label = msg.get(off + 1..off + 1 + len).ok_or(DnsError::Malformed)?;
                let sep = usize::from(out.len != 0);
                if out.len + sep + len > NAME_MAX {
                    return Err(DnsError::Malformed);
                }
                if sep == 1 {
                    out.buf[out.len] = b'.';
                    out.len += 1;
                }
                for &b in label {
                    let b = b.to_ascii_lowercase();
                    let ok = b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_';
                    if !ok {
                        return Err(DnsError::Malformed);
                    }
                    out.buf[out.len] = b;
                    out.len += 1;
                }
                off += 1 + len;
            }
            0xC0 => {
                let lo = *msg.get(off + 1).ok_or(DnsError::Malformed)? as usize;
                let target = ((len & 0x3F) << 8) | lo;
                if target >= lowest {
                    return Err(DnsError::Malformed);
                }
                if end_after.is_none() {
                    end_after = Some(off + 2);
                }
                lowest = target;
                off = target;
            }
            _ => return Err(DnsError::Malformed),
        }
    }
    Ok((out, end_after.unwrap_or(off + 1)))
}

fn be16(msg: &[u8], off: usize) -> Result<u16, DnsError> {
    let b = msg.get(off..off + 2).ok_or(DnsError::Malformed)?;
    Ok(u16::from_be_bytes([b[0], b[1]]))
}

fn be32(msg: &[u8], off: usize) -> Result<u32, DnsError> {
    let b = msg.get(off..off + 4).ok_or(DnsError::Malformed)?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

#[derive(Clone, Copy)]
struct Record {
    owner_off: usize,
    rtype: u16,
    ttl: u32,
    rdata_off: usize,
    rdlen: usize,
}

/// Parse the answer to the query `id` for `name`.
pub fn parse_response(id: u16, name: &HostName, kind: Kind, msg: &[u8]) -> Result<Answer, DnsError> {
    if msg.len() < HEADER_LEN {
        return Err(DnsError::Malformed);
    }
    if be16(msg, 0)? != id {
        return Err(DnsError::Mismatch);
    }
    let flags = be16(msg, 2)?;
    let qr = flags & 0x8000 != 0;
    let opcode = (flags >> 11) & 0xF;
    let tc = flags & 0x0200 != 0;
    let rcode = (flags & 0xF) as u8;
    if !qr || opcode != 0 {
        return Err(DnsError::Mismatch);
    }
    if tc {
        return Err(DnsError::Truncated);
    }
    let qdcount = be16(msg, 4)?;
    let ancount = be16(msg, 6)? as usize;
    if qdcount != 1 {
        return Err(DnsError::Mismatch);
    }
    let (qname, mut off) = read_name(msg, HEADER_LEN)?;
    if qname.as_bytes() != name.as_bytes() {
        return Err(DnsError::Mismatch);
    }
    if be16(msg, off)? != kind.number() || be16(msg, off + 2)? != CLASS_IN {
        return Err(DnsError::Mismatch);
    }
    off += 4;
    match rcode {
        0 => {}
        3 => return Err(DnsError::NoSuchName),
        other => return Err(DnsError::ServerFailure(other)),
    }

    let mut records = [Record {
        owner_off: 0,
        rtype: 0,
        ttl: 0,
        rdata_off: 0,
        rdlen: 0,
    }; MAX_RECORDS];
    let n = ancount.min(MAX_RECORDS);
    for slot in records.iter_mut().take(n) {
        let owner_off = off;
        let (_, after) = read_name(msg, off)?;
        let rtype = be16(msg, after)?;
        let class = be16(msg, after + 2)?;
        let ttl = be32(msg, after + 4)?;
        let rdlen = be16(msg, after + 8)? as usize;
        let rdata_off = after + 10;
        if rdata_off + rdlen > msg.len() {
            return Err(DnsError::Malformed);
        }
        *slot = Record {
            owner_off,
            rtype: if class == CLASS_IN { rtype } else { 0 },
            // RFC 2181 §8: a TTL with the top bit set is treated as zero.
            ttl: if ttl & 0x8000_0000 != 0 { 0 } else { ttl },
            rdata_off,
            rdlen,
        };
        off = rdata_off + rdlen;
    }

    // Follow the CNAME chain from the question name.
    let mut current = Decoded {
        buf: [0; NAME_MAX],
        len: 0,
    };
    current.buf[..name.as_bytes().len()].copy_from_slice(name.as_bytes());
    current.len = name.as_bytes().len();
    let mut min_ttl = u32::MAX;
    for _ in 0..=MAX_CNAME_HOPS {
        let mut answer = Answer {
            addrs: [Ip::ANY; MAX_ADDRS],
            count: 0,
            ttl: min_ttl,
        };
        let mut next: Option<Decoded> = None;
        for r in records.iter().take(n) {
            let (owner, _) = read_name(msg, r.owner_off)?;
            if owner.as_bytes() != current.as_bytes() {
                continue;
            }
            match r.rtype {
                found if found == kind.number() => {
                    let ip = kind.address(&msg[r.rdata_off..r.rdata_off + r.rdlen])?;
                    // `::ffff:a.b.c.d` in an AAAA record would go around what is decided for IPv4.
                    if answer.count < MAX_ADDRS && (kind == Kind::A || !ip.is_v4()) {
                        if !answer.addrs[..answer.count].contains(&ip) {
                            answer.addrs[answer.count] = ip;
                            answer.count += 1;
                        }
                    }
                    answer.ttl = answer.ttl.min(r.ttl);
                }
                TYPE_CNAME if next.is_none() => {
                    let (target, end) = read_name(msg, r.rdata_off)?;
                    if end != r.rdata_off + r.rdlen {
                        return Err(DnsError::Malformed);
                    }
                    min_ttl = min_ttl.min(r.ttl);
                    next = Some(target);
                }
                _ => {}
            }
        }
        if answer.count > 0 {
            return Ok(answer);
        }
        match next {
            Some(target) => current = target,
            None => return Err(DnsError::NoAddress),
        }
    }
    Err(DnsError::NoAddress)
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec;
    use std::vec::Vec;

    fn host(s: &[u8]) -> HostName {
        HostName::parse(s).unwrap()
    }

    fn enc_name(out: &mut Vec<u8>, name: &str) {
        for l in name.split('.') {
            out.push(l.len() as u8);
            out.extend_from_slice(l.as_bytes());
        }
        out.push(0);
    }

    /// A response to `query` with the given answer records (owner, type, ttl, rdata).
    fn response(query: &[u8], rcode: u8, answers: &[(&[u8], u16, u32, Vec<u8>)]) -> Vec<u8> {
        let mut m = query.to_vec();
        m[2] = 0x81;
        m[3] = 0x80 | rcode;
        m[6..8].copy_from_slice(&(answers.len() as u16).to_be_bytes());
        for (owner, t, ttl, rdata) in answers {
            m.extend_from_slice(owner);
            m.extend_from_slice(&t.to_be_bytes());
            m.extend_from_slice(&CLASS_IN.to_be_bytes());
            m.extend_from_slice(&ttl.to_be_bytes());
            m.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
            m.extend_from_slice(rdata);
        }
        m
    }

    const PTR_Q: &[u8] = &[0xC0, 0x0C];

    fn query(name: &[u8]) -> Vec<u8> {
        let mut q = [0u8; QUERY_MAX];
        let n = encode_query(0x1234, &host(name), Kind::A, &mut q).unwrap();
        q[..n].to_vec()
    }

    #[test]
    fn encodes_a_standard_query() {
        let q = query(b"Www.Example.org");
        assert_eq!(&q[..12], &[0x12, 0x34, 0x01, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&q[12..], b"\x03www\x07example\x03org\x00\x00\x01\x00\x01");
    }

    #[test]
    fn parses_a_records_with_compression() {
        let q = query(b"www.example.org");
        let r = response(
            &q,
            0,
            &[
                (PTR_Q, TYPE_A, 300, vec![93, 184, 216, 34]),
                (PTR_Q, TYPE_A, 120, vec![93, 184, 216, 35]),
            ],
        );
        let a = parse_response(0x1234, &host(b"www.example.org"), Kind::A, &r).unwrap();
        assert_eq!(a.addrs(), &[Ip::v4(0x5db8_d822), Ip::v4(0x5db8_d823)]);
        assert_eq!(a.ttl, 120);
    }

    #[test]
    fn follows_a_cname_chain_and_keeps_the_smallest_ttl() {
        let q = query(b"www.example.org");
        let mut target = Vec::new();
        enc_name(&mut target, "cdn.example.net");
        let mut owner2 = Vec::new();
        enc_name(&mut owner2, "cdn.example.net");
        let r = response(
            &q,
            0,
            &[
                (PTR_Q, TYPE_CNAME, 60, target),
                (&owner2, TYPE_A, 600, vec![10, 0, 0, 1]),
            ],
        );
        let a = parse_response(0x1234, &host(b"www.example.org"), Kind::A, &r).unwrap();
        assert_eq!(a.addrs(), &[Ip::v4(0x0a00_0001)]);
        assert_eq!(a.ttl, 60);
    }

    #[test]
    fn ignores_addresses_for_other_names() {
        let q = query(b"www.example.org");
        let mut other = Vec::new();
        enc_name(&mut other, "evil.example");
        let r = response(&q, 0, &[(&other, TYPE_A, 300, vec![6, 6, 6, 6])]);
        assert_eq!(
            parse_response(0x1234, &host(b"www.example.org"), Kind::A, &r),
            Err(DnsError::NoAddress)
        );
    }

    #[test]
    fn reports_server_errors() {
        let q = query(b"nope.example.org");
        let nx = response(&q, 3, &[]);
        assert_eq!(
            parse_response(0x1234, &host(b"nope.example.org"), Kind::A, &nx),
            Err(DnsError::NoSuchName)
        );
        let fail = response(&q, 2, &[]);
        assert_eq!(
            parse_response(0x1234, &host(b"nope.example.org"), Kind::A, &fail),
            Err(DnsError::ServerFailure(2))
        );
        let mut tc = response(&q, 0, &[]);
        tc[2] |= 0x02;
        assert_eq!(
            parse_response(0x1234, &host(b"nope.example.org"), Kind::A, &tc),
            Err(DnsError::Truncated)
        );
    }

    #[test]
    fn refuses_answers_to_another_query() {
        let q = query(b"www.example.org");
        let r = response(&q, 0, &[(PTR_Q, TYPE_A, 300, vec![1, 2, 3, 4])]);
        assert_eq!(
            parse_response(0x9999, &host(b"www.example.org"), Kind::A, &r),
            Err(DnsError::Mismatch)
        );
        assert_eq!(
            parse_response(0x1234, &host(b"other.example.org"), Kind::A, &r),
            Err(DnsError::Mismatch)
        );
        let mut not_resp = r.clone();
        not_resp[2] &= 0x7F;
        assert_eq!(
            parse_response(0x1234, &host(b"www.example.org"), Kind::A, &not_resp),
            Err(DnsError::Mismatch)
        );
    }

    #[test]
    fn hostile_messages_never_panic_or_loop() {
        let q = query(b"www.example.org");
        // Self-pointing and forward compression pointers.
        let mut looped = q.clone();
        looped[2] = 0x81;
        looped[3] = 0x80;
        looped[7] = 1;
        let here = looped.len();
        looped.extend_from_slice(&[
            0xC0 | (here >> 8) as u8,
            here as u8,
            0,
            1,
            0,
            1,
            0,
            0,
            0,
            1,
            0,
            4,
            1,
            2,
            3,
            4,
        ]);
        assert_eq!(
            parse_response(0x1234, &host(b"www.example.org"), Kind::A, &looped),
            Err(DnsError::Malformed)
        );
        // A record with a wrong length.
        let bad_len = response(&q, 0, &[(PTR_Q, TYPE_A, 300, vec![1, 2, 3])]);
        assert_eq!(
            parse_response(0x1234, &host(b"www.example.org"), Kind::A, &bad_len),
            Err(DnsError::Malformed)
        );
        // Count claims more records than present, and every truncation of a valid answer.
        let ok = response(&q, 0, &[(PTR_Q, TYPE_A, 300, vec![1, 2, 3, 4])]);
        for n in 0..ok.len() {
            assert!(
                parse_response(0x1234, &host(b"www.example.org"), Kind::A, &ok[..n]).is_err(),
                "len {n}"
            );
        }
        // Pseudo-random bytes with a valid header prefix.
        let mut x: u32 = 0x1234_5678;
        for _ in 0..2000 {
            let mut m = ok.clone();
            for b in m.iter_mut().skip(12) {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                if x % 7 == 0 {
                    *b = x as u8;
                }
            }
            let _ = parse_response(0x1234, &host(b"www.example.org"), Kind::A, &m);
        }
    }

    #[test]
    fn cname_loops_end_without_an_address() {
        let q = query(b"a.example");
        let mut b = Vec::new();
        enc_name(&mut b, "b.example");
        let mut a = Vec::new();
        enc_name(&mut a, "a.example");
        let r = response(
            &q,
            0,
            &[(PTR_Q, TYPE_CNAME, 60, b.clone()), (&b, TYPE_CNAME, 60, a)],
        );
        assert_eq!(
            parse_response(0x1234, &host(b"a.example"), Kind::A, &r),
            Err(DnsError::NoAddress)
        );
    }

    #[test]
    fn negative_ttls_count_as_zero() {
        let q = query(b"www.example.org");
        let r = response(&q, 0, &[(PTR_Q, TYPE_A, 0x8000_0001, vec![1, 2, 3, 4])]);
        assert_eq!(
            parse_response(0x1234, &host(b"www.example.org"), Kind::A, &r)
                .unwrap()
                .ttl,
            0
        );
    }

    #[test]
    fn ipv6_addresses() {
        let name = host(b"www.example.org");
        let mut q = [0u8; QUERY_MAX];
        let size = encode_query(7, &name, Kind::Aaaa, &mut q).unwrap();
        assert_eq!(&q[size - 4..size], &[0, 28, 0, 1]);
        let mut target = Vec::new();
        enc_name(&mut target, "cdn.example.net");
        let real = [0x20, 1, 0xD, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9];
        let r = response(
            &q[..size],
            0,
            &[
                (PTR_Q, TYPE_CNAME, 60, target.clone()),
                (&target, TYPE_AAAA, 600, real.to_vec()),
                // Not what was asked, and an IPv4 address in disguise.
                (&target, TYPE_A, 600, vec![10, 0, 0, 1]),
                (&target, TYPE_AAAA, 600, Ip::v4(0x0A00_0001).0.to_vec()),
            ],
        );
        let a = parse_response(7, &name, Kind::Aaaa, &r).unwrap();
        assert_eq!((a.addrs(), a.ttl), (&[Ip(real)][..], 60));
        assert_eq!(parse_response(7, &name, Kind::A, &r), Err(DnsError::Mismatch));
        let short = response(&q[..size], 0, &[(PTR_Q, TYPE_AAAA, 600, real[..15].to_vec())]);
        assert_eq!(parse_response(7, &name, Kind::Aaaa, &short), Err(DnsError::Malformed));
    }

    #[test]
    fn both_kinds_share_the_room() {
        let make = |first: u32, count: usize, ttl| {
            Answer { addrs: core::array::from_fn(|i| Ip::v4(first + i as u32)), count, ttl }
        };
        for (left, right, wanted) in [(8, 8, (4, 4)), (8, 0, (8, 0)), (0, 8, (0, 8)), (8, 1, (7, 1)), (1, 8, (1, 7)), (3, 2, (3, 2))] {
            let both = make(100, left, 60).and(&make(200, right, 50));
            let old = both.addrs().iter().filter(|ip| **ip < Ip::v4(200)).count();
            assert_eq!((old, both.count - old, both.ttl), (wanted.0, wanted.1, 50), "{left} and {right}");
        }
    }
}
