//! Network policy file: `EXOPACT1` body, `EXOSIG01` Ed25519 footer.
//!
//! The file is compiled on the host from a text source ([`Policy::from_source`]),
//! signed with `kernel-signer sign`, staged at [`POLICY_PATH`] and verified by the
//! Arbiter against [`crate::NET_PACTS_PUBLIC_KEY`]. The resolvers the Arbiter may
//! use are part of the signed file, so they cannot be redirected by writing a
//! file on the target.

use alloc::string::String;
use alloc::vec::Vec;

use exo_verity::{verify_image, KernelVerdict, SIG_FOOTER_SIZE};
use exo_wire::ip::Ip;
use exo_wire::netpolicy::{
    subject_from_class, subject_from_image, AdmitEntry, ADMIT_KIND_ANY, ADMIT_KIND_CONNECT,
    ADMIT_KIND_LISTEN, ADMIT_NO_EXPIRY, ADMIT_PROTO_ANY, ADMIT_PROTO_ICMP, ADMIT_PROTO_TCP,
    ADMIT_PROTO_UDP, POLICY_MODE_ENFORCE, POLICY_MODE_OBSERVE,
};

use crate::name::{pattern_is_valid, pattern_matches, HostName};

/// Where the signed policy is staged in the root filesystem.
pub const POLICY_PATH: &[u8] = b"/etc/exonet/pacts.signed\0";

const MAGIC: &[u8; 8] = b"EXOPACT1";
/// 2 adds the time servers, after the resolvers. In 3, every address has 16 bytes.
const VERSION: u16 = 3;

pub const MAX_PACTS: usize = 256;
pub const MAX_RESOLVERS: usize = 8;
pub const MAX_TIME_SERVERS: usize = 8;
pub const MAX_PORTS: usize = 16;
pub const MAX_PATTERNS: usize = 32;
pub const MAX_ADMISSIONS_PER_PACT: u16 = 1024;
/// Longest admission lifetime a policy may ask for (1 day).
pub const TTL_CEILING_MAX: u32 = 86_400;

/// `ServiceClass` wire ID of the Arbiter itself (`SVC_NET_POLICY_SERVER`).
pub const ARBITER_CLASS: u8 = 18;
/// `ServiceClass` wire ID meaning "not a service" (`SVC_UNKNOWN`).
pub const UNKNOWN_CLASS: u8 = 255;

/// Service class names accepted in `class:` subjects (wire IDs of `exo-srv-rt`).
pub const CLASS_NAMES: &[(&str, u8)] = &[
    ("init_server", 0),
    ("ipc_router", 1),
    ("memory_server", 2),
    ("vfs_server", 3),
    ("crypto_server", 4),
    ("device_server", 5),
    ("network_server", 6),
    ("scheduler_server", 7),
    ("input_server", 8),
    ("tty_server", 9),
    ("fb_server", 10),
    ("ps2_driver", 11),
    ("virtio_driver", 12),
    ("exo_shield", 13),
    ("exosh", 14),
    ("exo_compositor", 15),
    ("audio_server", 16),
    ("usb_server", 17),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    /// A Ring 1 service class (kernel-attested).
    Class(u8),
    /// The first 16 bytes of the BLAKE3 identity of an executable.
    Image([u8; 16]),
}

impl Subject {
    /// The 64-bit admission subject used on the Arbiter -> Engine wire.
    pub fn wire(&self) -> u64 {
        match self {
            Subject::Class(c) => subject_from_class(*c),
            Subject::Image(prefix) => subject_from_image(prefix),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PactKind {
    /// `NameBoundTls`: names matching `patterns`, TCP, `ports` (empty = any port).
    /// The application validates the certificate for the name (no SNI sniffing).
    NameTls { patterns: Vec<String> },
    /// `PinnedAddress`: one address.
    Pinned { ip: Ip },
    /// Listening on local `ports`.
    Listen,
    /// Any destination: for trusted administration subjects only.
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pact {
    pub id: u16,
    pub subject: Subject,
    pub kind: PactKind,
    /// `ADMIT_PROTO_*`.
    pub proto: u8,
    /// Empty = any port.
    pub ports: Vec<u16>,
    /// Most live admissions one resolution under this Pact may create.
    pub max_admissions: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// DNS over TLS (RFC 7858), certificate checked for `tls_name`.
    Dot,
    /// Plain DNS over UDP.
    Udp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolver {
    pub transport: Transport,
    pub ip: Ip,
    pub port: u16,
    /// Certificate name for DNS over TLS (empty for UDP).
    pub tls_name: String,
}

/// Server that gives the time with NTS (RFC 8915), its certificate checked for `name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeServer {
    pub name: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// `POLICY_MODE_OBSERVE` or `POLICY_MODE_ENFORCE`.
    pub mode: u8,
    /// Admission lifetime bounds (seconds): DNS TTLs are clamped to them.
    pub ttl_floor: u32,
    pub ttl_ceiling: u32,
    pub resolvers: Vec<Resolver>,
    /// May be empty: the clock is then only the one of the machine.
    pub time_servers: Vec<TimeServer>,
    pub pacts: Vec<Pact>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyError {
    /// No `EXOSIG01` footer.
    Unsigned,
    /// Signature does not verify for the embedded key.
    BadSignature,
    /// The signed body is not a valid `EXOPACT1` policy.
    Malformed,
}

/// The caller of a resolution, as stamped by the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Requester {
    /// `ServiceClass` wire ID (`UNKNOWN_CLASS` for applications).
    pub class: u8,
    /// First 16 bytes of the executable identity (all zero if none).
    pub image_prefix: [u8; 16],
}

/// What the policy allows for one resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// No Pact: refuse without any DNS query.
    Denied,
    /// An `Any` Pact covers the subject: resolve, no per-address admission needed.
    Unrestricted { pact: u16 },
    /// Admit the resolved addresses under `pact` for `ports` (empty = any port).
    Admit {
        pact: u16,
        subject: u64,
        proto: u8,
        ports: Vec<u16>,
        max_admissions: u16,
    },
}

impl Subject {
    fn matches(&self, req: &Requester) -> bool {
        match self {
            Subject::Class(c) => *c != UNKNOWN_CLASS && *c == req.class,
            Subject::Image(prefix) => *prefix != [0u8; 16] && *prefix == req.image_prefix,
        }
    }
}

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

    // ── Text source ──────────────────────────────────────────────────────────

    /// Compile the text source. Returns the line number (1-based) and reason of
    /// the first error.
    ///
    /// ```text
    /// mode enforce                               # or observe
    /// admission_ttl 300 3600                     # floor and ceiling, seconds
    /// resolver dot 9.9.9.9 853 dns.quad9.net     # or: resolver udp 10.0.2.3 53
    /// time nts time.example.org                  # port 4460 unless another one follows
    /// pact 1 class:exosh any
    /// pact 2 image:<64 hex> name_tls ports=443 names=*.example.org,example.org
    /// pact 3 class:exosh pinned 10.0.2.2 proto=icmp     # or an IPv6 address
    /// pact 4 class:exosh listen proto=tcp ports=8443
    /// ```
    /// Options: `proto=tcp|udp|icmp|any` (default tcp; `any` pacts default to
    /// any), `ports=` (comma list, absent = any port), `names=` (name_tls),
    /// `max=` (admissions per resolution, default 16).
    pub fn from_source(src: &str) -> Result<Self, (usize, &'static str)> {
        let mut mode = None;
        let mut ttl = None;
        let mut resolvers = Vec::new();
        let mut time_servers = Vec::new();
        let mut pacts = Vec::new();
        for (idx, raw) in src.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut words = line.split_whitespace();
            let keyword = words.next().unwrap_or("");
            let err = |m: &'static str| (line_no, m);
            match keyword {
                "mode" => {
                    mode = Some(match words.next() {
                        Some("observe") => POLICY_MODE_OBSERVE,
                        Some("enforce") => POLICY_MODE_ENFORCE,
                        _ => return Err(err("mode must be observe or enforce")),
                    });
                }
                "admission_ttl" => {
                    let floor =
                        parse_u32(words.next()).ok_or(err("admission_ttl <floor> <ceiling>"))?;
                    let ceil =
                        parse_u32(words.next()).ok_or(err("admission_ttl <floor> <ceiling>"))?;
                    ttl = Some((floor, ceil));
                }
                "resolver" => {
                    let transport = match words.next() {
                        Some("dot") => Transport::Dot,
                        Some("udp") => Transport::Udp,
                        _ => return Err(err("resolver dot|udp <address> <port> [tls-name]")),
                    };
                    let ip = parse_ip(words.next()).ok_or(err("bad resolver address"))?;
                    let port = parse_port(words.next()).ok_or(err("bad resolver port"))?;
                    let tls_name = String::from(words.next().unwrap_or(""));
                    resolvers.push(Resolver {
                        transport,
                        ip,
                        port,
                        tls_name,
                    });
                }
                "time" => {
                    if words.next() != Some("nts") {
                        return Err(err("time nts <name> [port]"));
                    }
                    let name = String::from(words.next().ok_or(err("time nts <name> [port]"))?);
                    let port = match words.next() {
                        None => 4460,
                        word => parse_port(word).ok_or(err("bad time server port"))?,
                    };
                    time_servers.push(TimeServer { name, port });
                }
                "pact" => {
                    let id = words
                        .next()
                        .and_then(|w| w.parse::<u16>().ok())
                        .ok_or(err("pact <id> <subject> <kind> ..."))?;
                    let subject = parse_subject(words.next())
                        .ok_or(err("subject must be class:<name> or image:<64 hex>"))?;
                    let kind_word = words.next().ok_or(err("missing pact kind"))?;
                    let mut pinned_ip = None;
                    if kind_word == "pinned" {
                        pinned_ip = Some(parse_ip(words.next()).ok_or(err("pinned <address>"))?);
                    }
                    let mut proto = if kind_word == "any" {
                        ADMIT_PROTO_ANY
                    } else {
                        ADMIT_PROTO_TCP
                    };
                    let mut ports = Vec::new();
                    let mut names = Vec::new();
                    let mut max_admissions = 16u16;
                    for opt in words {
                        let (k, v) = opt.split_once('=').ok_or(err("options are key=value"))?;
                        match k {
                            "proto" => {
                                proto = match v {
                                    "tcp" => ADMIT_PROTO_TCP,
                                    "udp" => ADMIT_PROTO_UDP,
                                    "icmp" => ADMIT_PROTO_ICMP,
                                    "any" => ADMIT_PROTO_ANY,
                                    _ => return Err(err("proto must be tcp, udp, icmp or any")),
                                }
                            }
                            "ports" => {
                                for p in v.split(',') {
                                    ports.push(parse_port(Some(p)).ok_or(err("bad port"))?);
                                }
                            }
                            "names" => {
                                for n in v.split(',') {
                                    names.push(String::from(n));
                                }
                            }
                            "max" => {
                                max_admissions = v.parse::<u16>().map_err(|_| err("bad max"))?;
                            }
                            _ => return Err(err("unknown option")),
                        }
                    }
                    if kind_word != "name_tls" && !names.is_empty() {
                        return Err(err("names= only applies to name_tls"));
                    }
                    let kind = match kind_word {
                        "name_tls" => PactKind::NameTls { patterns: names },
                        "pinned" => PactKind::Pinned {
                            ip: pinned_ip.unwrap_or_default(),
                        },
                        "listen" => PactKind::Listen,
                        "any" => PactKind::Any,
                        _ => return Err(err("kind must be name_tls, pinned, listen or any")),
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
                _ => return Err(err("unknown keyword")),
            }
        }
        let (ttl_floor, ttl_ceiling) = ttl.unwrap_or((300, 3600));
        let policy = Policy {
            mode: mode.ok_or((0, "missing mode line"))?,
            ttl_floor,
            ttl_ceiling,
            resolvers,
            time_servers,
            pacts,
        };
        policy.validate().map_err(|m| (0, m))?;
        Ok(policy)
    }
}

fn parse_u32(w: Option<&str>) -> Option<u32> {
    w?.parse::<u32>().ok()
}

fn parse_port(w: Option<&str>) -> Option<u16> {
    let p = w?.parse::<u16>().ok()?;
    (p != 0).then_some(p)
}

/// Dotted quad to host-order `u32`.
pub fn parse_ip(w: Option<&str>) -> Option<Ip> {
    w?.parse::<core::net::IpAddr>().ok().map(Ip::from)
}

fn parse_subject(w: Option<&str>) -> Option<Subject> {
    let w = w?;
    if let Some(name) = w.strip_prefix("class:") {
        return CLASS_NAMES
            .iter()
            .find(|&&(n, _)| n == name)
            .map(|&(_, id)| Subject::Class(id));
    }
    let hex = w.strip_prefix("image:")?;
    if hex.len() != 64 {
        return None;
    }
    let mut full = [0u8; 32];
    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
        let s = core::str::from_utf8(chunk).ok()?;
        full[i] = u8::from_str_radix(s, 16).ok()?;
    }
    let mut prefix = [0u8; 16];
    prefix.copy_from_slice(&full[..16]);
    Some(Subject::Image(prefix))
}

struct Reader<'a> {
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
    fn u8(&mut self) -> Result<u8, PolicyError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, PolicyError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, PolicyError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn ip(&mut self, version: u16) -> Result<Ip, PolicyError> {
        if version < 3 {
            return self.u32().map(Ip::v4);
        }
        self.take(16)?.try_into().map(Ip).map_err(|_| PolicyError::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;

    const SRC: &str = "\
mode enforce
admission_ttl 300 3600
resolver dot 9.9.9.9 853 dns.quad9.net
resolver dot 149.112.112.112 853 dns.quad9.net
pact 1 class:exosh name_tls ports=443,8443 names=*.test.exo,example.org
pact 2 image:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff name_tls names=api.example.org max=4
pact 3 class:exosh pinned 10.0.2.2 proto=icmp
pact 4 class:exosh listen proto=tcp ports=8443
";

    fn exosh() -> Requester {
        Requester {
            class: 14,
            image_prefix: [7; 16],
        }
    }

    fn host(s: &[u8]) -> HostName {
        HostName::parse(s).unwrap()
    }

    #[test]
    fn source_round_trips_through_the_binary_format() {
        let p = Policy::from_source(SRC).unwrap();
        assert_eq!(p.mode, POLICY_MODE_ENFORCE);
        assert_eq!(p.resolvers.len(), 2);
        assert_eq!(p.resolvers[0].ip, Ip::v4(0x0909_0909));
        assert_eq!(p.pacts.len(), 4);
        let body = p.encode();
        assert_eq!(Policy::parse_body(&body).unwrap(), p);
    }

    #[test]
    fn decisions_follow_subject_name_and_port() {
        let p = Policy::from_source(SRC).unwrap();
        match p.decide(&exosh(), &host(b"www.test.exo"), 443) {
            Decision::Admit {
                pact, ports, proto, ..
            } => {
                assert_eq!(pact, 1);
                assert_eq!(ports, alloc::vec![443]);
                assert_eq!(proto, ADMIT_PROTO_TCP);
            }
            d => panic!("{d:?}"),
        }
        // Port 0: every port of the Pact.
        match p.decide(&exosh(), &host(b"example.org"), 0) {
            Decision::Admit { ports, .. } => assert_eq!(ports, alloc::vec![443, 8443]),
            d => panic!("{d:?}"),
        }
        assert_eq!(
            p.decide(&exosh(), &host(b"www.test.exo"), 80),
            Decision::Denied
        );
        assert_eq!(
            p.decide(&exosh(), &host(b"evil.org"), 443),
            Decision::Denied
        );
        let app = Requester {
            class: UNKNOWN_CLASS,
            image_prefix: [0; 16],
        };
        assert_eq!(
            p.decide(&app, &host(b"www.test.exo"), 443),
            Decision::Denied
        );
        let mut img = [0u8; 16];
        img.copy_from_slice(&[
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ]);
        let app = Requester {
            class: UNKNOWN_CLASS,
            image_prefix: img,
        };
        match p.decide(&app, &host(b"api.example.org"), 0) {
            Decision::Admit {
                pact,
                ports,
                max_admissions,
                subject,
                ..
            } => {
                assert_eq!(pact, 2);
                assert!(ports.is_empty());
                assert_eq!(max_admissions, 4);
                assert_eq!(subject, subject_from_image(&img));
            }
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn unknown_class_never_matches_a_class_subject() {
        let p =
            Policy::from_source("mode enforce\nresolver udp 10.0.2.3 53\npact 1 class:exosh any\n")
                .unwrap();
        let app = Requester {
            class: UNKNOWN_CLASS,
            image_prefix: [1; 16],
        };
        assert_eq!(p.decide(&app, &host(b"a.b"), 0), Decision::Denied);
        assert_eq!(
            p.decide(&exosh(), &host(b"a.b"), 0),
            Decision::Unrestricted { pact: 1 }
        );
    }

    #[test]
    fn static_admissions_cover_resolvers_pins_listens_and_any() {
        let p = Policy::from_source(SRC).unwrap();
        let s = p.static_admissions();
        // 2 resolvers (Arbiter, TCP 853) + pinned ICMP (any port) + listen 8443.
        assert_eq!(s.len(), 4);
        assert_eq!(s[0].subject, subject_from_class(ARBITER_CLASS));
        assert_eq!(
            (s[0].ip, s[0].port, s[0].proto),
            (Ip::v4(0x0909_0909), 853, ADMIT_PROTO_TCP)
        );
        assert_eq!(
            (s[2].ip, s[2].port, s[2].proto, s[2].kind),
            (Ip::v4(0x0a00_0202), 0, ADMIT_PROTO_ICMP, ADMIT_KIND_CONNECT)
        );
        assert_eq!((s[3].port, s[3].kind), (8443, ADMIT_KIND_LISTEN));
        assert!(s.iter().all(|e| e.lifetime_secs == ADMIT_NO_EXPIRY));
    }

    #[test]
    fn admission_lifetime_is_clamped() {
        let p = Policy::from_source(SRC).unwrap();
        assert_eq!(p.admission_secs(5), 300);
        assert_eq!(p.admission_secs(1200), 1200);
        assert_eq!(p.admission_secs(86_400), 3600);
    }

    #[test]
    fn source_errors_name_the_line() {
        assert_eq!(
            Policy::from_source("mode enforce\nbogus\n").unwrap_err().0,
            2
        );
        assert_eq!(
            Policy::from_source(
                "mode enforce\nresolver dot 9.9.9.9 853 dns.quad9.net\npact 1 class:nobody any\n"
            )
            .unwrap_err()
            .0,
            3
        );
        assert!(
            Policy::from_source("mode enforce\npact 1 class:exosh any\n").is_err(),
            "no resolver"
        );
        assert!(
            Policy::from_source("mode enforce\nresolver dot 9.9.9.9 853\n").is_err(),
            "DoT without name"
        );
        assert!(Policy::from_source(
            "mode enforce\nresolver udp 10.0.2.3 53\npact 1 class:exosh name_tls names=Bad.Org\n"
        )
        .is_err());
        assert!(Policy::from_source("mode enforce\nresolver udp 10.0.2.3 53\npact 1 class:exosh any\npact 1 class:exosh any\n").is_err(), "duplicate id");
        assert!(Policy::from_source(
            "mode enforce\nadmission_ttl 600 300\nresolver udp 10.0.2.3 53\n"
        )
        .is_err());
        assert!(Policy::from_source("mode enforce\nresolver udp 10.0.2.3 53\npact 1 class:exosh name_tls proto=udp names=a.b\n").is_err());
        assert!(Policy::from_source("mode enforce\nresolver udp 1.2.3.256 53\n").is_err());
    }

    #[test]
    fn binary_parser_refuses_every_truncation_and_trailing_bytes() {
        let body = Policy::from_source(SRC).unwrap().encode();
        for n in 0..body.len() {
            assert_eq!(
                Policy::parse_body(&body[..n]),
                Err(PolicyError::Malformed),
                "len {n}"
            );
        }
        let mut extra = body.clone();
        extra.push(0);
        assert_eq!(Policy::parse_body(&extra), Err(PolicyError::Malformed));
        let mut bad_mode = body.clone();
        bad_mode[10] = 9;
        assert_eq!(Policy::parse_body(&bad_mode), Err(PolicyError::Malformed));
    }

    #[test]
    fn signature_is_required_and_checked() {
        let body = Policy::from_source(SRC).unwrap().encode();
        let seed = [0x42u8; 32];
        let key = exo_verity::public_key_from_seed(&seed);
        let signed = exo_verity::sign_image(&body, &seed).unwrap();
        assert!(Policy::load_signed(&signed, &key).is_ok());
        assert_eq!(Policy::load_signed(&body, &key), Err(PolicyError::Unsigned));
        let other = exo_verity::public_key_from_seed(&[0x43u8; 32]);
        assert_eq!(
            Policy::load_signed(&signed, &other),
            Err(PolicyError::BadSignature)
        );
        let mut tampered = signed.clone();
        tampered[20] ^= 1;
        assert_eq!(
            Policy::load_signed(&tampered, &key),
            Err(PolicyError::BadSignature)
        );
    }

    /// The policy shipped with the system: only the administration shell goes out.
    #[test]
    fn shipped_policy_blocks_what_it_does_not_name() {
        let policy = Policy::from_source(include_str!("../../../config/exonet/pacts.conf")).unwrap();
        assert_eq!(policy.mode, POLICY_MODE_ENFORCE);
        let name = HostName::parse(b"example.com").unwrap();
        for &(class, wire) in CLASS_NAMES {
            let req = Requester { class: wire, image_prefix: [0x5a; 16] };
            let allowed = policy.decide(&req, &name, 443) != Decision::Denied;
            assert_eq!(allowed, class == "exosh", "{class}");
        }
        // An unknown program, and one without identity, which must not match anything.
        for image_prefix in [[0x5a; 16], [0; 16]] {
            let req = Requester { class: UNKNOWN_CLASS, image_prefix };
            assert_eq!(policy.decide(&req, &name, 443), Decision::Denied);
        }
        // No permanent opening for anyone but the shell, and the Arbiter to its resolvers.
        let resolvers: Vec<Ip> = policy.resolvers.iter().map(|r| r.ip).collect();
        for entry in policy.static_admissions() {
            let shell = entry.subject == subject_from_class(14);
            let arbiter = entry.subject == subject_from_class(ARBITER_CLASS)
                && entry.port == 853
                && resolvers.contains(&entry.ip);
            assert!(shell || arbiter);
        }
    }

    #[test]
    fn ipv6_in_the_policy() {
        let source = "mode enforce\nresolver dot 2620:fe::fe 853 dns.quad9.net\nresolver udp fec0::3 53\n\
                      pact 3 class:exosh pinned 2001:db8::2 proto=icmp\n";
        let policy = Policy::from_source(source).unwrap();
        assert_eq!(Policy::parse_body(&policy.encode()).as_ref(), Ok(&policy));
        let entries = policy.static_admissions();
        let ips: Vec<_> = entries.iter().map(|entry| std::format!("{}", entry.ip)).collect();
        assert_eq!(ips, ["2620:fe::fe", "fec0::3", "2001:db8::2"]);
        for bad in ["resolver udp :: 53", "resolver udp fe80::1%eth0 53", "resolver udp 1.2.3 53", "resolver udp 2001:db8::1::2 53"] {
            assert!(Policy::from_source(&source.replace("resolver udp fec0::3 53", bad)).is_err(), "{bad}");
        }
    }

    /// A machine can keep a policy that was signed before IPv6.
    #[test]
    fn a_policy_of_the_old_format() {
        let source = "mode enforce\nresolver udp 10.0.2.3 53\npact 3 class:exosh pinned 10.0.2.2 proto=icmp\n";
        let policy = Policy::from_source(source).unwrap();
        let mut body = policy.encode();
        body[8] = 2;
        for address in ["10.0.2.3", "10.0.2.2"] {
            let ip = Ip::from(address.parse::<core::net::IpAddr>().unwrap());
            let at = body.windows(16).position(|bytes| bytes == ip.0).unwrap();
            let old = ip.as_v4().unwrap().to_le_bytes();
            body.splice(at..at + 16, old);
        }
        assert_eq!(Policy::parse_body(&body), Ok(policy));
    }
}
