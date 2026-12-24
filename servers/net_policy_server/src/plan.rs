//! From a Pact decision and resolved addresses to the admissions to install.

use exo_syscall_abi::{AdmitEntry, Ip, ADMIT_KIND_CONNECT};

/// Admissions for `addrs` x `ports` (empty `ports` = any port), at most
/// `max_admissions`, each living `lifetime_secs`. Addresses beyond the quota
/// are dropped (they are also left out of the reply, so the caller never gets
/// an address it cannot reach).
pub fn admissions_for(
    subject: u64,
    pact: u16,
    proto: u8,
    ports: &[u16],
    addrs: &[Ip],
    max_admissions: u16,
    lifetime_secs: u32,
) -> (Vec<AdmitEntry>, usize) {
    let per_addr = ports.len().max(1);
    let addrs_kept = (max_admissions as usize / per_addr).min(addrs.len());
    let mut out = Vec::with_capacity(addrs_kept * per_addr);
    for &ip in &addrs[..addrs_kept] {
        if ports.is_empty() {
            out.push(entry(subject, pact, proto, ip, 0, lifetime_secs));
        }
        for &port in ports {
            out.push(entry(subject, pact, proto, ip, port, lifetime_secs));
        }
    }
    (out, addrs_kept)
}

fn entry(subject: u64, pact: u16, proto: u8, ip: Ip, port: u16, lifetime_secs: u32) -> AdmitEntry {
    AdmitEntry {
        subject,
        ip,
        port,
        proto,
        kind: ADMIT_KIND_CONNECT,
        pact,
        _pad: 0,
        lifetime_secs,
        _pad2: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_times_addresses_within_the_quota() {
        let (e, kept) = admissions_for(9, 2, 6, &[443, 8443], &[1, 2, 3].map(Ip::v4), 16, 300);
        assert_eq!((e.len(), kept), (6, 3));
        assert_eq!((e[0].ip, e[0].port, e[1].port, e[5].ip), (Ip::v4(1), 443, 8443, Ip::v4(3)));
        assert!(e
            .iter()
            .all(|x| x.subject == 9 && x.pact == 2 && x.lifetime_secs == 300));
        // Quota 3 with 2 ports: one address only.
        let (e, kept) = admissions_for(9, 2, 6, &[443, 8443], &[1, 2, 3].map(Ip::v4), 3, 300);
        assert_eq!((e.len(), kept), (2, 1));
        // Any port: one wildcard entry per address.
        let (e, kept) = admissions_for(9, 2, 6, &[], &[1, 2].map(Ip::v4), 16, 300);
        assert_eq!((e.len(), kept, e[1].port), (2, 2, 0));
    }
}
