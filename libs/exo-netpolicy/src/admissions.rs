//! Fixed-capacity admission table (no allocation): open addressing, linear
//! probing, tombstones. Used by the Engine to decide `connect` / `sendto` /
//! `listen`, and by the Arbiter as the reference copy it re-pushes after an
//! Engine restart.

use exo_wire::ip::Ip;
use exo_wire::netpolicy::{AdmitEntry, ADMIT_KIND_ANY, ADMIT_NO_EXPIRY, ADMIT_PROTO_ANY};

/// One admission. `expires_ms == u64::MAX` never expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Admission {
    pub subject: u64,
    pub ip: Ip,
    pub port: u16,
    pub proto: u8,
    pub kind: u8,
    pub pact: u16,
    pub expires_ms: u64,
}

impl Admission {
    /// From a wire entry received at `now_ms`.
    pub fn from_entry(e: &AdmitEntry, now_ms: u64) -> Self {
        let expires_ms = if e.lifetime_secs == ADMIT_NO_EXPIRY {
            u64::MAX
        } else {
            now_ms.saturating_add(e.lifetime_secs as u64 * 1000)
        };
        Self {
            subject: e.subject,
            ip: e.ip,
            port: e.port,
            proto: e.proto,
            kind: e.kind,
            pact: e.pact,
            expires_ms,
        }
    }

    /// Back to a wire entry, with the lifetime left at `now_ms` (None if expired).
    pub fn to_entry(&self, now_ms: u64) -> Option<AdmitEntry> {
        let lifetime_secs = if self.expires_ms == u64::MAX {
            ADMIT_NO_EXPIRY
        } else if self.expires_ms <= now_ms {
            return None;
        } else {
            (((self.expires_ms - now_ms) + 999) / 1000).min(ADMIT_NO_EXPIRY as u64 - 1) as u32
        };
        Some(AdmitEntry {
            subject: self.subject,
            ip: self.ip,
            port: self.port,
            proto: self.proto,
            kind: self.kind,
            pact: self.pact,
            _pad: 0,
            lifetime_secs,
            _pad2: 0,
        })
    }

    #[inline]
    fn same_key(&self, o: &Admission) -> bool {
        self.subject == o.subject
            && self.ip == o.ip
            && self.port == o.port
            && self.proto == o.proto
            && self.kind == o.kind
    }

    #[inline]
    fn live(&self, now_ms: u64) -> bool {
        self.expires_ms > now_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Empty,
    Tombstone,
    Full(Admission),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertError {
    /// No free or expired slot left: nothing is evicted.
    Full,
}

pub struct AdmissionTable<const N: usize> {
    slots: [Slot; N],
}

#[inline]
fn hash(subject: u64, ip: Ip, port: u16, proto: u8, kind: u8) -> u64 {
    let address = u128::from_ne_bytes(ip.0);
    let mut h = subject ^ 0x9E37_79B9_7F4A_7C15;
    h = (h ^ address as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h = (h ^ h >> 32 ^ (address >> 64) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h = (h ^ ((port as u64) << 16 | (proto as u64) << 8 | kind as u64))
        .wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    h ^ (h >> 29)
}

impl<const N: usize> AdmissionTable<N> {
    pub const fn new() -> Self {
        assert!(N.is_power_of_two());
        Self {
            slots: [Slot::Empty; N],
        }
    }

    fn find(&self, subject: u64, ip: Ip, port: u16, proto: u8, kind: u8) -> Option<usize> {
        let mut i = hash(subject, ip, port, proto, kind) as usize & (N - 1);
        for _ in 0..N {
            match &self.slots[i] {
                Slot::Empty => return None,
                Slot::Full(a)
                    if a.subject == subject
                        && a.ip == ip
                        && a.port == port
                        && a.proto == proto
                        && a.kind == kind =>
                {
                    return Some(i)
                }
                _ => {}
            }
            i = (i + 1) & (N - 1);
        }
        None
    }

    /// Insert or refresh (the later expiry wins). Expired entries met while
    /// probing are reused; a live entry is never evicted.
    pub fn insert(&mut self, adm: Admission, now_ms: u64) -> Result<(), InsertError> {
        if let Some(i) = self.find(adm.subject, adm.ip, adm.port, adm.proto, adm.kind) {
            if let Slot::Full(a) = &mut self.slots[i] {
                a.expires_ms = a.expires_ms.max(adm.expires_ms);
                a.pact = adm.pact;
            }
            return Ok(());
        }
        let mut i = hash(adm.subject, adm.ip, adm.port, adm.proto, adm.kind) as usize & (N - 1);
        for _ in 0..N {
            let reusable = match &self.slots[i] {
                Slot::Empty | Slot::Tombstone => true,
                Slot::Full(a) => !a.live(now_ms),
            };
            if reusable {
                self.slots[i] = Slot::Full(adm);
                return Ok(());
            }
            i = (i + 1) & (N - 1);
        }
        Err(InsertError::Full)
    }

    /// The Pact admitting `subject` to reach (`ip`, `port`, `proto`) for `kind`,
    /// if any live admission does. Port 0 and `ADMIT_PROTO_ANY` entries are
    /// wildcards; an `ADMIT_KIND_ANY` entry admits everything for its subject.
    pub fn check(
        &self,
        subject: u64,
        ip: Ip,
        port: u16,
        proto: u8,
        kind: u8,
        now_ms: u64,
    ) -> Option<u16> {
        if subject == 0 {
            return None;
        }
        let probe = |ip, port, proto, kind| {
            self.find(subject, ip, port, proto, kind)
                .and_then(|i| match &self.slots[i] {
                    Slot::Full(a) if a.live(now_ms) => Some(a.pact),
                    _ => None,
                })
        };
        for &pr in &[proto, ADMIT_PROTO_ANY] {
            for &po in &[port, 0] {
                if let Some(p) = probe(ip, po, pr, kind) {
                    return Some(p);
                }
                if po == 0 {
                    break;
                }
            }
            if proto == ADMIT_PROTO_ANY {
                break;
            }
        }
        probe(Ip::ANY, 0, ADMIT_PROTO_ANY, ADMIT_KIND_ANY)
    }

    /// Remove every admission of `pact`. Returns how many were removed.
    pub fn revoke_pact(&mut self, pact: u16) -> usize {
        let mut n = 0;
        for s in self.slots.iter_mut() {
            if matches!(s, Slot::Full(a) if a.pact == pact) {
                *s = Slot::Tombstone;
                n += 1;
            }
        }
        n
    }

    /// Drop everything.
    pub fn clear(&mut self) {
        self.slots = [Slot::Empty; N];
    }

    /// Live admissions at `now_ms`.
    pub fn live(&self, now_ms: u64) -> impl Iterator<Item = &Admission> {
        self.slots.iter().filter_map(move |s| match s {
            Slot::Full(a) if a.live(now_ms) => Some(a),
            _ => None,
        })
    }

    /// Number of live admissions of `pact` for `subject` (per-Pact quota).
    pub fn count_for(&self, subject: u64, pact: u16, now_ms: u64) -> usize {
        self.live(now_ms)
            .filter(|a| a.subject == subject && a.pact == pact)
            .count()
    }

    /// Turn expired entries into tombstones; returns how many.
    pub fn purge_expired(&mut self, now_ms: u64) -> usize {
        let mut n = 0;
        for s in self.slots.iter_mut() {
            if matches!(s, Slot::Full(a) if !a.live(now_ms)) {
                *s = Slot::Tombstone;
                n += 1;
            }
        }
        n
    }

    /// Does an entry with the same key as `adm` exist (live or not)?
    pub fn contains_key(&self, adm: &Admission) -> bool {
        self.find(adm.subject, adm.ip, adm.port, adm.proto, adm.kind)
            .map(|i| matches!(&self.slots[i], Slot::Full(a) if a.same_key(adm)))
            .unwrap_or(false)
    }
}

impl<const N: usize> Default for AdmissionTable<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_wire::netpolicy::{
        ADMIT_KIND_CONNECT, ADMIT_KIND_LISTEN, ADMIT_PROTO_ICMP, ADMIT_PROTO_TCP, ADMIT_PROTO_UDP,
    };

    fn adm(subject: u64, ip: u32, port: u16, proto: u8, kind: u8, expires_ms: u64) -> Admission {
        Admission {
            subject,
            ip: if ip == 0 { Ip::ANY } else { Ip::v4(ip) },
            port,
            proto,
            kind,
            pact: 7,
            expires_ms,
        }
    }

    #[test]
    fn exact_wildcard_and_any_lookups() {
        let mut t = AdmissionTable::<64>::new();
        t.insert(
            adm(1, 10, 443, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 1000),
            0,
        )
        .unwrap();
        t.insert(
            adm(1, 11, 0, ADMIT_PROTO_ICMP, ADMIT_KIND_CONNECT, u64::MAX),
            0,
        )
        .unwrap();
        t.insert(adm(2, 0, 0, ADMIT_PROTO_ANY, ADMIT_KIND_ANY, u64::MAX), 0)
            .unwrap();
        t.insert(
            adm(1, 0, 8443, ADMIT_PROTO_TCP, ADMIT_KIND_LISTEN, u64::MAX),
            0,
        )
        .unwrap();
        assert_eq!(
            t.check(1, Ip::v4(10), 443, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 10),
            Some(7)
        );
        assert_eq!(
            t.check(1, Ip::v4(10), 80, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 10),
            None
        );
        assert_eq!(
            t.check(1, Ip::v4(10), 443, ADMIT_PROTO_UDP, ADMIT_KIND_CONNECT, 10),
            None
        );
        assert_eq!(
            t.check(1, Ip::v4(11), 0, ADMIT_PROTO_ICMP, ADMIT_KIND_CONNECT, 10),
            Some(7)
        );
        assert_eq!(
            t.check(1, Ip::v4(11), 5, ADMIT_PROTO_ICMP, ADMIT_KIND_CONNECT, 10),
            Some(7)
        );
        assert_eq!(
            t.check(2, Ip::v4(99), 1, ADMIT_PROTO_UDP, ADMIT_KIND_CONNECT, 10),
            Some(7)
        );
        assert_eq!(
            t.check(2, Ip::ANY, 9, ADMIT_PROTO_TCP, ADMIT_KIND_LISTEN, 10),
            Some(7)
        );
        assert_eq!(
            t.check(1, Ip::ANY, 8443, ADMIT_PROTO_TCP, ADMIT_KIND_LISTEN, 10),
            Some(7)
        );
        assert_eq!(
            t.check(1, Ip::ANY, 8444, ADMIT_PROTO_TCP, ADMIT_KIND_LISTEN, 10),
            None
        );
        assert_eq!(
            t.check(3, Ip::v4(10), 443, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 10),
            None,
            "other subject"
        );
        assert_eq!(
            t.check(0, Ip::v4(10), 443, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 10),
            None,
            "no subject"
        );
    }

    #[test]
    fn expiry_refresh_and_reuse() {
        let mut t = AdmissionTable::<4>::new();
        t.insert(adm(1, 10, 443, 6, 0, 100), 0).unwrap();
        assert_eq!(t.check(1, Ip::v4(10), 443, 6, 0, 99), Some(7));
        assert_eq!(t.check(1, Ip::v4(10), 443, 6, 0, 100), None);
        // Refresh keeps the later expiry.
        t.insert(adm(1, 10, 443, 6, 0, 500), 50).unwrap();
        t.insert(adm(1, 10, 443, 6, 0, 200), 60).unwrap();
        assert_eq!(t.check(1, Ip::v4(10), 443, 6, 0, 400), Some(7));
        // Full table refuses, never evicts a live entry, but reuses expired ones.
        for ip in 11..14 {
            t.insert(adm(1, ip, 443, 6, 0, 1000), 0).unwrap();
        }
        assert_eq!(
            t.insert(adm(1, 20, 443, 6, 0, 1000), 0),
            Err(InsertError::Full)
        );
        assert!(t.insert(adm(1, 20, 443, 6, 0, 2000), 1500).is_ok());
        assert_eq!(t.check(1, Ip::v4(20), 443, 6, 0, 1600), Some(7));
    }

    #[test]
    fn revoke_and_count() {
        let mut t = AdmissionTable::<16>::new();
        for ip in 0..5 {
            t.insert(adm(1, ip + 1, 443, 6, 0, u64::MAX), 0).unwrap();
        }
        let mut other = adm(1, 50, 443, 6, 0, u64::MAX);
        other.pact = 9;
        t.insert(other, 0).unwrap();
        assert_eq!(t.count_for(1, 7, 0), 5);
        assert_eq!(t.revoke_pact(7), 5);
        assert_eq!(t.check(1, Ip::v4(1), 443, 6, 0, 0), None);
        assert_eq!(
            t.check(1, Ip::v4(50), 443, 6, 0, 0),
            Some(9),
            "a tombstone does not break the probe chain"
        );
        assert_eq!(t.live(0).count(), 1);
    }

    #[test]
    fn wire_round_trip_keeps_remaining_lifetime() {
        let e = AdmitEntry {
            subject: 5,
            ip: Ip([7; 16]),
            port: 2,
            proto: 6,
            kind: 0,
            pact: 3,
            _pad: 0,
            lifetime_secs: 300,
            _pad2: 0,
        };
        let a = Admission::from_entry(&e, 1_000);
        assert_eq!(a.expires_ms, 301_000);
        assert_eq!(a.to_entry(101_000).unwrap().lifetime_secs, 200);
        assert_eq!(a.to_entry(301_000), None);
        let forever = Admission::from_entry(
            &AdmitEntry {
                lifetime_secs: ADMIT_NO_EXPIRY,
                ..e
            },
            7,
        );
        assert_eq!(
            forever.to_entry(u64::MAX - 1).unwrap().lifetime_secs,
            ADMIT_NO_EXPIRY
        );
    }

    /// The low bits of an IPv6 address must not be the only ones that count, nor an IPv4 address be taken
    /// for the IPv6 one that ends in the same way.
    #[test]
    fn every_bit_of_an_address_counts() {
        let good = Ip([0x20, 1, 0xD, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0, 10, 0, 0, 1]);
        let mut t = AdmissionTable::<256>::new();
        let entry = Admission { ip: good, ..adm(1, 1, 443, 6, 0, u64::MAX) };
        t.insert(entry, 0).unwrap();
        assert_eq!(t.check(1, good, 443, 6, 0, 0), Some(7));
        assert_eq!(t.check(1, Ip::v4(0x0A00_0001), 443, 6, 0, 0), None);
        for bit in 0..128 {
            let mut other = good;
            other.0[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(t.check(1, other, 443, 6, 0, 0), None, "bit {bit}");
            t.insert(Admission { ip: other, pact: 100 + bit as u16, ..entry }, 0).unwrap();
        }
        assert_eq!(t.check(1, good, 443, 6, 0, 0), Some(7));
        assert_eq!(t.live(0).count(), 129);
    }
}
