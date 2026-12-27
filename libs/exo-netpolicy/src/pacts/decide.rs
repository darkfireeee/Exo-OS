//! May this one go there?

use alloc::vec::Vec;

use exo_verity::{verify_image, KernelVerdict, SIG_FOOTER_SIZE};
use exo_wire::ip::Ip;
use exo_wire::netpolicy::{
    subject_from_class, AdmitEntry, ADMIT_KIND_ANY, ADMIT_KIND_CONNECT, ADMIT_KIND_LISTEN,
    ADMIT_NO_EXPIRY, ADMIT_PROTO_TCP, ADMIT_PROTO_UDP,
};

use crate::name::{pattern_matches, HostName};
use super::model::{ARBITER_CLASS, Decision, PactKind, Policy, PolicyError, Requester, Transport};

impl Policy {
    /// Verify `signed` (body + `EXOSIG01` footer) against `pubkey` and parse it.
    pub fn load_signed(signed: &[u8], pubkey: &[u8; 32]) -> Result<Self, PolicyError> {
        match verify_image(signed, pubkey) {
            KernelVerdict::Verified => {}
            KernelVerdict::Unsigned => return Err(PolicyError::Unsigned),
            _ => return Err(PolicyError::BadSignature),
        }
        Self::parse_body(&signed[..signed.len() - SIG_FOOTER_SIZE])
    }

    /// Decide what `req` may do with `name` on `port` (0 = unspecified).
    ///
    /// First matching Pact wins, in file order: an `Any` Pact, or a `NameTls`
    /// Pact whose patterns match `name` and whose ports include `port`.
    pub fn decide(&self, req: &Requester, name: &HostName, port: u16) -> Decision {
        for pact in &self.pacts {
            if !pact.subject.matches(req) {
                continue;
            }
            match &pact.kind {
                PactKind::Any => return Decision::Unrestricted { pact: pact.id },
                PactKind::NameTls { patterns } => {
                    if !patterns.iter().any(|p| pattern_matches(p.as_bytes(), name)) {
                        continue;
                    }
                    if port != 0 && !pact.ports.is_empty() && !pact.ports.contains(&port) {
                        continue;
                    }
                    let ports = if port != 0 {
                        alloc::vec![port]
                    } else {
                        pact.ports.clone()
                    };
                    return Decision::Admit {
                        pact: pact.id,
                        subject: pact.subject.wire(),
                        proto: pact.proto,
                        ports,
                        max_admissions: pact.max_admissions,
                    };
                }
                PactKind::Pinned { .. } | PactKind::Listen => {}
            }
        }
        Decision::Denied
    }

    /// Clamp a DNS TTL to the policy's admission lifetime bounds.
    pub fn admission_secs(&self, dns_ttl: u32) -> u32 {
        dns_ttl.clamp(self.ttl_floor, self.ttl_ceiling)
    }

    /// Admissions that hold for the whole life of the policy: `Pinned`, `Listen`
    /// and `Any` Pacts, plus the Arbiter's own access to its resolvers.
    pub fn static_admissions(&self) -> Vec<AdmitEntry> {
        let mut out = Vec::new();
        let arbiter = subject_from_class(ARBITER_CLASS);
        for r in &self.resolvers {
            out.push(AdmitEntry {
                subject: arbiter,
                ip: r.ip,
                port: r.port,
                proto: match r.transport {
                    Transport::Dot => ADMIT_PROTO_TCP,
                    Transport::Udp => ADMIT_PROTO_UDP,
                },
                kind: ADMIT_KIND_CONNECT,
                pact: 0,
                _pad: 0,
                lifetime_secs: ADMIT_NO_EXPIRY,
                _pad2: 0,
            });
        }
        for pact in &self.pacts {
            let subject = pact.subject.wire();
            let mut push = |ip: Ip, port: u16, kind: u8| {
                out.push(AdmitEntry {
                    subject,
                    ip,
                    port,
                    proto: pact.proto,
                    kind,
                    pact: pact.id,
                    _pad: 0,
                    lifetime_secs: ADMIT_NO_EXPIRY,
                    _pad2: 0,
                });
            };
            match pact.kind {
                PactKind::Any => push(Ip::ANY, 0, ADMIT_KIND_ANY),
                PactKind::Pinned { ip } => {
                    if pact.ports.is_empty() {
                        push(ip, 0, ADMIT_KIND_CONNECT);
                    }
                    for &p in &pact.ports {
                        push(ip, p, ADMIT_KIND_CONNECT);
                    }
                }
                PactKind::Listen => {
                    if pact.ports.is_empty() {
                        push(Ip::ANY, 0, ADMIT_KIND_LISTEN);
                    }
                    for &p in &pact.ports {
                        push(Ip::ANY, p, ADMIT_KIND_LISTEN);
                    }
                }
                PactKind::NameTls { .. } => {}
            }
        }
        out
    }
}
