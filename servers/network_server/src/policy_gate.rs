//! Network policy gate (network/TLS plan, phase 4).
//!
//! The Engine refuses `connect`, explicit-destination `sendto` and `listen`
//! unless an admission installed by the Arbiter (`net_policy_server`) covers
//! the caller. Until the Arbiter has loaded a valid signed policy the gate is
//! `POLICY_MODE_FROZEN`: only loopback works (fail-closed). In
//! `POLICY_MODE_OBSERVE` the gate decides and reports, but never refuses.
//!
//! The gate only checks at connection set-up: there is no per-packet cost.

use exo_netpolicy::admissions::{Admission, AdmissionTable, InsertError};
use exo_syscall_abi::{
    AdmitEntry, Ip, PolicyAck, PolicyCtrlHeader, ADMIT_KIND_CONNECT, ADMIT_KIND_LISTEN, ADMIT_PROTO_ICMP, ADMIT_PROTO_TCP, ADMIT_PROTO_UDP,
    POLICY_CTRL_MAX_ENTRIES, POLICY_MODE_ENFORCE, POLICY_MODE_FROZEN, POLICY_MODE_OBSERVE,
    POLICY_OP_ADMIT, POLICY_OP_RESET, POLICY_OP_REVOKE_PACTS, POLICY_OP_SET_MODE,
};

use crate::socket_table::SocketKind;

/// Admissions the Engine can hold (24 B of payload each; see design doc).
pub const GATE_CAPACITY: usize = 1024;

const ENOBUFS: i32 = -105;
const EINVAL: i32 = -22;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// An admission covers the caller.
    Admitted(u16),
    /// No admission, observe mode: let it through and report it.
    WouldDeny,
    /// No admission: refuse with `EACCES`.
    Deny,
}

pub struct PolicyGate {
    table: AdmissionTable<GATE_CAPACITY>,
    mode: u8,
    last_purge_ms: u64,
}

/// Transport of a socket kind, as Pacts name it.
pub fn proto_of(kind: SocketKind) -> u8 {
    match kind {
        SocketKind::Tcp => ADMIT_PROTO_TCP,
        SocketKind::Udp => ADMIT_PROTO_UDP,
        SocketKind::Raw => ADMIT_PROTO_ICMP,
    }
}

impl PolicyGate {
    pub const fn new() -> Self {
        Self {
            table: AdmissionTable::new(),
            mode: POLICY_MODE_FROZEN,
            last_purge_ms: 0,
        }
    }

    pub fn mode(&self) -> u8 {
        self.mode
    }

    /// Decide for the first subject that holds an admission (`0` subjects are skipped).
    pub fn decide(
        &self,
        subjects: &[u64],
        ip: Ip,
        port: u16,
        proto: u8,
        kind: u8,
        now_ms: u64,
    ) -> Verdict {
        for &s in subjects {
            if s == 0 {
                continue;
            }
            if let Some(pact) = self.table.check(s, ip, port, proto, kind, now_ms) {
                return Verdict::Admitted(pact);
            }
        }
        if self.mode == POLICY_MODE_OBSERVE {
            Verdict::WouldDeny
        } else {
            Verdict::Deny
        }
    }

    /// Whether a program may hear a datagram, that anybody can send to its port: it comes from somebody that the program
    /// may write to, or the program has the right to listen there.
    pub fn may_hear(&self, subjects: &[u64], local_port: u16, from: Ip, from_port: u16, now_ms: u64) -> bool {
        let may = |ip, port, kind| self.decide(subjects, ip, port, ADMIT_PROTO_UDP, kind, now_ms) != Verdict::Deny;
        from.is_loopback() || may(from, from_port, ADMIT_KIND_CONNECT) || may(Ip::ANY, local_port, ADMIT_KIND_LISTEN)
    }

    /// Apply one control envelope from the Arbiter.
    pub fn apply(
        &mut self,
        hdr: &PolicyCtrlHeader,
        entries: &[AdmitEntry],
        now_ms: u64,
    ) -> PolicyAck {
        let mut ack = PolicyAck {
            seq: hdr.seq,
            status: 0,
            applied: 0,
            reaches: 0,
        };
        if hdr.count as usize > POLICY_CTRL_MAX_ENTRIES || hdr.count as usize > entries.len() {
            ack.status = EINVAL;
            return ack;
        }
        let entries = &entries[..hdr.count as usize];
        match hdr.op {
            POLICY_OP_ADMIT => {
                if now_ms.saturating_sub(self.last_purge_ms) > 10_000 {
                    self.table.purge_expired(now_ms);
                    self.last_purge_ms = now_ms;
                }
                for e in entries {
                    match self.table.insert(Admission::from_entry(e, now_ms), now_ms) {
                        Ok(()) => ack.applied += 1,
                        Err(InsertError::Full) => {
                            ack.status = ENOBUFS;
                            break;
                        }
                    }
                }
            }
            POLICY_OP_REVOKE_PACTS => {
                for e in entries {
                    ack.applied += self.table.revoke_pact(e.pact) as u32;
                }
            }
            POLICY_OP_SET_MODE => match hdr.mode {
                POLICY_MODE_FROZEN | POLICY_MODE_OBSERVE | POLICY_MODE_ENFORCE => {
                    self.mode = hdr.mode;
                    ack.applied = 1;
                }
                _ => ack.status = EINVAL,
            },
            POLICY_OP_RESET => {
                self.table.clear();
                ack.applied = 1;
            }
            _ => ack.status = EINVAL,
        }
        ack
    }

    pub fn live_admissions(&self, now_ms: u64) -> usize {
        self.table.live(now_ms).count()
    }
}

impl Default for PolicyGate {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_syscall_abi::{
        subject_from_class, ADMIT_KIND_CONNECT, ADMIT_KIND_LISTEN, ADMIT_NO_EXPIRY,
    };

    fn hdr(op: u8, count: u8, mode: u8) -> PolicyCtrlHeader {
        PolicyCtrlHeader {
            op,
            count,
            mode,
            _pad: 0,
            seq: 9,
            reply_ep: 0,
        }
    }

    fn entry(subject: u64, ip: u32, port: u16, kind: u8, lifetime_secs: u32) -> AdmitEntry {
        AdmitEntry {
            subject,
            ip: if ip == 0 { Ip::ANY } else { Ip::v4(ip) },
            port,
            proto: ADMIT_PROTO_TCP,
            kind,
            pact: 3,
            _pad: 0,
            lifetime_secs,
            _pad2: 0,
        }
    }

    #[test]
    fn frozen_until_the_arbiter_sets_a_mode() {
        let g = PolicyGate::new();
        assert_eq!(
            g.decide(&[5], Ip::v4(1), 2, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 0),
            Verdict::Deny
        );
    }

    #[test]
    fn admissions_modes_and_revocation() {
        let mut g = PolicyGate::new();
        let s = subject_from_class(14);
        let ack = g.apply(
            &hdr(POLICY_OP_ADMIT, 2, 0),
            &[
                entry(s, 10, 443, ADMIT_KIND_CONNECT, 300),
                entry(s, 0, 8443, ADMIT_KIND_LISTEN, ADMIT_NO_EXPIRY),
            ],
            1_000,
        );
        assert_eq!((ack.seq, ack.status, ack.applied), (9, 0, 2));
        assert_eq!(
            g.apply(&hdr(POLICY_OP_SET_MODE, 0, POLICY_MODE_ENFORCE), &[], 1_000)
                .applied,
            1
        );
        assert_eq!(
            g.decide(&[0, s], Ip::v4(10), 443, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 2_000),
            Verdict::Admitted(3)
        );
        assert_eq!(
            g.decide(&[s], Ip::v4(11), 443, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 2_000),
            Verdict::Deny
        );
        assert_eq!(
            g.decide(&[s], Ip::ANY, 8443, ADMIT_PROTO_TCP, ADMIT_KIND_LISTEN, 2_000),
            Verdict::Admitted(3)
        );
        // Expired after 300 s.
        assert_eq!(
            g.decide(&[s], Ip::v4(10), 443, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 301_001),
            Verdict::Deny
        );
        g.apply(&hdr(POLICY_OP_SET_MODE, 0, POLICY_MODE_OBSERVE), &[], 0);
        assert_eq!(
            g.decide(&[s], Ip::v4(11), 443, ADMIT_PROTO_TCP, ADMIT_KIND_CONNECT, 2_000),
            Verdict::WouldDeny
        );
        assert_eq!(
            g.apply(
                &hdr(POLICY_OP_REVOKE_PACTS, 1, 0),
                &[entry(0, 0, 0, 0, 0)],
                2_000
            )
            .applied,
            2
        );
        assert_eq!(g.live_admissions(2_000), 0);
    }

    /// Anybody on the network may write to any port: a program hears those that it may write to, and only where it may
    /// listen does it hear the others.
    #[test]
    fn a_program_does_not_hear_strangers() {
        let (mut gate, program) = (PolicyGate::new(), subject_from_class(14));
        let udp = |ip, port, kind| AdmitEntry { proto: ADMIT_PROTO_UDP, ..entry(program, ip, port, kind, 300) };
        assert!(gate.may_hear(&[program], 5000, Ip::LOOPBACK_V4, 9, 0) && !gate.may_hear(&[program], 5000, Ip::v4(10), 53, 0));
        gate.apply(&hdr(POLICY_OP_SET_MODE, 0, POLICY_MODE_ENFORCE), &[], 0);
        gate.apply(&hdr(POLICY_OP_ADMIT, 1, 0), &[udp(10, 53, ADMIT_KIND_CONNECT)], 0);
        let hears = |gate: &PolicyGate, own, ip, port| gate.may_hear(&[0, program], own, Ip::v4(ip), port, 1_000);
        assert!(hears(&gate, 5000, 10, 53));
        assert!(!hears(&gate, 5000, 10, 54) && !hears(&gate, 5000, 11, 53));
        assert!(!gate.may_hear(&[program + 1], 5000, Ip::v4(10), 53, 1_000));
        gate.apply(&hdr(POLICY_OP_ADMIT, 1, 0), &[udp(0, 5000, ADMIT_KIND_LISTEN)], 0);
        assert!(hears(&gate, 5000, 11, 53) && !hears(&gate, 5001, 11, 53));
        gate.apply(&hdr(POLICY_OP_SET_MODE, 0, POLICY_MODE_OBSERVE), &[], 0);
        assert!(hears(&gate, 5001, 11, 53));
    }

    #[test]
    fn malformed_envelopes_change_nothing() {
        let mut g = PolicyGate::new();
        assert_eq!(
            g.apply(&hdr(POLICY_OP_ADMIT, 8, 0), &[entry(1, 1, 1, 0, 1); 8], 0)
                .status,
            EINVAL
        );
        assert_eq!(
            g.apply(&hdr(POLICY_OP_ADMIT, 3, 0), &[entry(1, 1, 1, 0, 1); 2], 0)
                .status,
            EINVAL
        );
        assert_eq!(
            g.apply(&hdr(POLICY_OP_SET_MODE, 0, 7), &[], 0).status,
            EINVAL
        );
        assert_eq!(g.apply(&hdr(99, 0, 0), &[], 0).status, EINVAL);
        assert_eq!(g.mode(), POLICY_MODE_FROZEN);
        assert_eq!(g.live_admissions(0), 0);
    }
}
