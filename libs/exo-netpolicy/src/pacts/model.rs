//! What a policy says: who, where, how long.

use alloc::string::String;
use alloc::vec::Vec;

use exo_wire::ip::Ip;
use exo_wire::netpolicy::{subject_from_class, subject_from_image};

/// Where the signed policy is staged in the root filesystem.
pub const POLICY_PATH: &[u8] = b"/etc/exonet/pacts.signed\0";

pub(super) const MAGIC: &[u8; 8] = b"EXOPACT1";
/// 2 adds the time servers, after the resolvers. In 3, every address has 16 bytes.
pub(super) const VERSION: u16 = 3;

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
    pub(super) fn matches(&self, req: &Requester) -> bool {
        match self {
            Subject::Class(c) => *c != UNKNOWN_CLASS && *c == req.class,
            Subject::Image(prefix) => *prefix != [0u8; 16] && *prefix == req.image_prefix,
        }
    }
}
