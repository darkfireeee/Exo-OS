//! The policy as bytes, read back with care.

use alloc::string::String;
use alloc::vec::Vec;

use exo_wire::ip::Ip;
use exo_wire::netpolicy::{
    ADMIT_PROTO_ANY, ADMIT_PROTO_ICMP, ADMIT_PROTO_TCP, ADMIT_PROTO_UDP, POLICY_MODE_ENFORCE,
    POLICY_MODE_OBSERVE,
};

use crate::name::{pattern_is_valid, HostName};
use super::model::{
    CLASS_NAMES, MAGIC, MAX_ADMISSIONS_PER_PACT, MAX_PACTS, MAX_PATTERNS, MAX_PORTS, MAX_RESOLVERS,
    MAX_TIME_SERVERS, Pact, PactKind, Policy, PolicyError, Resolver, Subject, TTL_CEILING_MAX,
    TimeServer, Transport, VERSION,
};

impl Policy {

    // ── Binary format ────────────────────────────────────────────────────────

    /// Serialise to an `EXOPACT1` body (to be signed).
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        o.extend_from_slice(MAGIC);
        o.extend_from_slice(&VERSION.to_le_bytes());
        o.push(self.mode);
        o.push(0);
        o.extend_from_slice(&self.ttl_floor.to_le_bytes());
        o.extend_from_slice(&self.ttl_ceiling.to_le_bytes());
        o.push(self.resolvers.len() as u8);
        o.extend_from_slice(&(self.pacts.len() as u16).to_le_bytes());
        for r in &self.resolvers {
            o.push(match r.transport {
                Transport::Dot => 1,
                Transport::Udp => 2,
            });
            o.extend_from_slice(&r.ip.0);
            o.extend_from_slice(&r.port.to_le_bytes());
            o.push(r.tls_name.len() as u8);
            o.extend_from_slice(r.tls_name.as_bytes());
        }
        o.push(self.time_servers.len() as u8);
        for server in &self.time_servers {
            o.extend_from_slice(&server.port.to_le_bytes());
            o.push(server.name.len() as u8);
            o.extend_from_slice(server.name.as_bytes());
        }
        for p in &self.pacts {
            o.extend_from_slice(&p.id.to_le_bytes());
            o.push(match p.kind {
                PactKind::NameTls { .. } => 1,
                PactKind::Pinned { .. } => 2,
                PactKind::Listen => 3,
                PactKind::Any => 4,
            });
            let mut subj = [0u8; 16];
            match p.subject {
                Subject::Class(c) => {
                    o.push(1);
                    subj[0] = c;
                }
                Subject::Image(prefix) => {
                    o.push(2);
                    subj = prefix;
                }
            }
            o.extend_from_slice(&subj);
            o.push(p.proto);
            o.extend_from_slice(&p.max_admissions.to_le_bytes());
            o.push(p.ports.len() as u8);
            for port in &p.ports {
                o.extend_from_slice(&port.to_le_bytes());
            }
            match &p.kind {
                PactKind::NameTls { patterns } => {
                    o.push(patterns.len() as u8);
                    for pat in patterns {
                        o.push(pat.len() as u8);
                        o.extend_from_slice(pat.as_bytes());
                    }
                }
                PactKind::Pinned { ip } => o.extend_from_slice(&ip.0),
                PactKind::Listen | PactKind::Any => {}
            }
        }
        o
    }

    /// Parse an `EXOPACT1` body. Every count, length and value is bounded;
    /// trailing bytes are refused.
    pub fn parse_body(body: &[u8]) -> Result<Self, PolicyError> {
        let mut r = Reader { buf: body };
        if r.take(8)? != MAGIC {
            return Err(PolicyError::Malformed);
        }
        let version = r.u16()?;
        if !(1..=VERSION).contains(&version) {
            return Err(PolicyError::Malformed);
        }
        let mode = r.u8()?;
        let _reserved = r.u8()?;
        let ttl_floor = r.u32()?;
        let ttl_ceiling = r.u32()?;
        let n_res = r.u8()? as usize;
        let n_pacts = r.u16()? as usize;
        if n_res == 0 || n_res > MAX_RESOLVERS || n_pacts > MAX_PACTS {
            return Err(PolicyError::Malformed);
        }
        let mut resolvers = Vec::with_capacity(n_res);
        for _ in 0..n_res {
            let transport = match r.u8()? {
                1 => Transport::Dot,
                2 => Transport::Udp,
                _ => return Err(PolicyError::Malformed),
            };
            let ip = r.ip(version)?;
            let port = r.u16()?;
            let name_len = r.u8()? as usize;
            let name = r.take(name_len)?;
            let tls_name =
                String::from(core::str::from_utf8(name).map_err(|_| PolicyError::Malformed)?);
            resolvers.push(Resolver {
                transport,
                ip,
                port,
                tls_name,
            });
        }
        let mut time_servers = Vec::new();
        for _ in 0..if version >= 2 { r.u8()? } else { 0 } {
            let port = r.u16()?;
            let length = r.u8()? as usize;
            let name = core::str::from_utf8(r.take(length)?).map_err(|_| PolicyError::Malformed)?;
            time_servers.push(TimeServer { name: String::from(name), port });
        }
        let mut pacts = Vec::with_capacity(n_pacts);
        for _ in 0..n_pacts {
            let id = r.u16()?;
            let kind_tag = r.u8()?;
            let subj_tag = r.u8()?;
            let subj = r.take(16)?;
            let subject = match subj_tag {
                1 => Subject::Class(subj[0]),
                2 => {
                    let mut p = [0u8; 16];
                    p.copy_from_slice(subj);
                    Subject::Image(p)
                }
                _ => return Err(PolicyError::Malformed),
            };
            let proto = r.u8()?;
            let max_admissions = r.u16()?;
            let n_ports = r.u8()? as usize;
            if n_ports > MAX_PORTS {
                return Err(PolicyError::Malformed);
            }
            let mut ports = Vec::with_capacity(n_ports);
            for _ in 0..n_ports {
                ports.push(r.u16()?);
            }
            let kind = match kind_tag {
                1 => {
                    let n = r.u8()? as usize;
                    if n == 0 || n > MAX_PATTERNS {
                        return Err(PolicyError::Malformed);
                    }
                    let mut patterns = Vec::with_capacity(n);
                    for _ in 0..n {
                        let len = r.u8()? as usize;
                        let pat = r.take(len)?;
                        let s = core::str::from_utf8(pat).map_err(|_| PolicyError::Malformed)?;
                        patterns.push(String::from(s));
                    }
                    PactKind::NameTls { patterns }
                }
                2 => PactKind::Pinned { ip: r.ip(version)? },
                3 => PactKind::Listen,
                4 => PactKind::Any,
                _ => return Err(PolicyError::Malformed),
            };
            pacts.push(Pact {
                id,
                subject,
                kind,
                proto,
                ports,
                max_admissions,
            });
        }
        if !r.buf.is_empty() {
            return Err(PolicyError::Malformed);
        }
        let policy = Policy {
            mode,
            ttl_floor,
            ttl_ceiling,
            resolvers,
            time_servers,
            pacts,
        };
        policy.validate().map_err(|_| PolicyError::Malformed)?;
        Ok(policy)
    }

    /// Semantic checks shared by the binary parser and the source compiler.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.mode != POLICY_MODE_OBSERVE && self.mode != POLICY_MODE_ENFORCE {
            return Err("mode must be observe or enforce");
        }
        if self.ttl_floor == 0
            || self.ttl_floor > self.ttl_ceiling
            || self.ttl_ceiling > TTL_CEILING_MAX
        {
            return Err("admission lifetimes must satisfy 0 < floor <= ceiling <= 86400");
        }
        if self.resolvers.is_empty() || self.resolvers.len() > MAX_RESOLVERS {
            return Err("between 1 and 8 resolvers");
        }
        for r in &self.resolvers {
            if r.ip.is_any() || r.port == 0 {
                return Err("resolver address and port must be set");
            }
            match r.transport {
                Transport::Dot => {
                    let ok = HostName::parse(r.tls_name.as_bytes())
                        .map(|h| h.as_bytes() == r.tls_name.as_bytes())
                        .unwrap_or(false);
                    if !ok {
                        return Err("DNS over TLS resolver needs a lowercase certificate name");
                    }
                }
                Transport::Udp => {
                    if !r.tls_name.is_empty() {
                        return Err("UDP resolver takes no certificate name");
                    }
                }
            }
        }
        if self.time_servers.len() > MAX_TIME_SERVERS {
            return Err("at most 8 time servers");
        }
        for server in &self.time_servers {
            let is_name = HostName::parse(server.name.as_bytes()).is_ok_and(|name| name.as_bytes() == server.name.as_bytes());
            if !is_name || server.port == 0 {
                return Err("a time server is a lowercase name and a port");
            }
        }
        if self.pacts.len() > MAX_PACTS {
            return Err("too many pacts");
        }
        for (i, p) in self.pacts.iter().enumerate() {
            if p.id == 0 {
                return Err("pact id 0 is reserved for the Arbiter");
            }
            if self.pacts[..i].iter().any(|q| q.id == p.id) {
                return Err("duplicate pact id");
            }
            match p.subject {
                Subject::Class(c) => {
                    if !CLASS_NAMES.iter().any(|&(_, id)| id == c) {
                        return Err("unknown service class");
                    }
                }
                Subject::Image(prefix) => {
                    if prefix == [0u8; 16] {
                        return Err("empty image identity");
                    }
                }
            }
            if !matches!(
                p.proto,
                ADMIT_PROTO_ANY | ADMIT_PROTO_ICMP | ADMIT_PROTO_TCP | ADMIT_PROTO_UDP
            ) {
                return Err("bad protocol");
            }
            if p.max_admissions == 0 || p.max_admissions > MAX_ADMISSIONS_PER_PACT {
                return Err("max admissions must be 1..=1024");
            }
            if p.ports.len() > MAX_PORTS || p.ports.contains(&0) {
                return Err("ports must be 1..=65535, at most 16");
            }
            match &p.kind {
                PactKind::NameTls { patterns } => {
                    if p.proto != ADMIT_PROTO_TCP {
                        return Err("name_tls pacts are TCP");
                    }
                    if patterns.is_empty() || patterns.len() > MAX_PATTERNS {
                        return Err("name_tls needs 1..=32 names");
                    }
                    if patterns.iter().any(|s| !pattern_is_valid(s.as_bytes())) {
                        return Err("bad name pattern");
                    }
                }
                PactKind::Pinned { ip } => {
                    if ip.is_any() {
                        return Err("pinned pact needs an address");
                    }
                }
                PactKind::Listen => {
                    if p.proto == ADMIT_PROTO_ICMP {
                        return Err("listen pacts are TCP or UDP");
                    }
                }
                PactKind::Any => {
                    if !p.ports.is_empty() {
                        return Err("an any pact takes no ports");
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], PolicyError> {
        if self.buf.len() < n {
            return Err(PolicyError::Malformed);
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Ok(head)
    }
    pub(super) fn u8(&mut self) -> Result<u8, PolicyError> {
        Ok(self.take(1)?[0])
    }
    pub(super) fn u16(&mut self) -> Result<u16, PolicyError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    pub(super) fn u32(&mut self) -> Result<u32, PolicyError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub(super) fn ip(&mut self, version: u16) -> Result<Ip, PolicyError> {
        if version < 3 {
            return self.u32().map(Ip::v4);
        }
        self.take(16)?.try_into().map(Ip).map_err(|_| PolicyError::Malformed)
    }
}
