//! Network policy wire ABI (network/TLS plan, phase 4: the Arbiter).
//!
//! Three flows:
//! - **Resolve** (kernel bridge -> `net_policy_server`): a raw RPC call carrying a
//!   [`ResolveRequest`] followed by the name bytes; the Arbiter answers with a
//!   [`ResolveReply`] once the matching admissions are installed in the Engine.
//! - **Policy control** (`net_policy_server` -> `network_server`): a
//!   `DriverCtrlMsg`-shaped envelope (`msg_type = NET_CTRL_POLICY`, sender PID
//!   stamped by the kernel) carrying a [`PolicyCtrlHeader`] and up to
//!   [`POLICY_CTRL_MAX_ENTRIES`] [`AdmitEntry`] records.
//! - **Policy ack** (`network_server` -> Arbiter reply endpoint): [`PolicyAck`].
//!
//! Subjects are 64-bit tags. Bit 63 set: a Ring 1 service class
//! ([`subject_from_class`]). Bit 63 clear and non-zero: the first 8 bytes of the
//! BLAKE3 identity of the caller's executable ([`subject_from_image`]).

use crate::ip::Ip;
use crate::ipc::{IPC_INLINE_PAYLOAD_SIZE, IPC_KERNEL_MAX_MSG_SIZE};

/// `ResolveRequest.magic` ("NRSV").
pub const RESOLVE_MAGIC: u32 = 0x5653_524E;
/// Wire version of [`ResolveRequest`] / [`ResolveReply`].
pub const RESOLVE_VERSION: u16 = 2;
/// Raw-call header size used by `call_raw` (magic, len, cookie, reply_ep).
pub const RESOLVE_CALL_HEADER_SIZE: usize = 24;
/// Longest name the single-envelope resolve call can carry.
///
/// The kernel mailbox caps a raw call at `IPC_KERNEL_MAX_MSG_SIZE` bytes; the call
/// header and [`ResolveRequest`] take the rest. DNS allows 253 bytes: longer names
/// are refused with `ENAMETOOLONG` until a data-window path exists.
pub const RESOLVE_NAME_MAX: usize =
    IPC_KERNEL_MAX_MSG_SIZE - RESOLVE_CALL_HEADER_SIZE - core::mem::size_of::<ResolveRequest>();
/// Most addresses returned by one resolution.
pub const RESOLVE_MAX_ADDRS: usize = 8;

/// `ResolveRequest.flags`: only report what the policy would decide (no DNS).
pub const RESOLVE_F_DRY_RUN: u16 = 1 << 0;

/// Kernel -> Arbiter resolve request. Followed by `name_len` name bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ResolveRequest {
    pub magic: u32,
    pub version: u16,
    pub flags: u16,
    /// Caller PID, stamped by the kernel.
    pub sender_pid: u32,
    /// Caller `ServiceClass` wire ID (`SVC_UNKNOWN` = 255 for applications).
    pub sender_class: u8,
    pub _pad: u8,
    /// Port the caller intends to reach (0 = unspecified).
    pub port: u16,
    /// First 16 bytes of the BLAKE3 identity of the caller's executable (zero if none).
    pub image_prefix: [u8; 16],
    pub name_len: u16,
    pub _pad2: [u8; 6],
}

const _: () = assert!(core::mem::size_of::<ResolveRequest>() == 40);
const _: () = assert!(RESOLVE_NAME_MAX >= 160);

/// Arbiter -> kernel resolve reply.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ResolveReply {
    /// 0 on success, negative errno otherwise (`EACCES`: no Pact; `EAGAIN`: no
    /// resolver available; `ENOENT`: the name does not exist; `ETIMEDOUT`).
    pub status: i32,
    pub count: u16,
    pub _pad: u16,
    /// Seconds the returned addresses stay admitted.
    pub admitted_secs: u32,
    /// The best one first.
    pub addrs: [Ip; RESOLVE_MAX_ADDRS],
}

const _: () = assert!(core::mem::size_of::<ResolveReply>() == 140);

/// `DriverCtrlMsg.msg_type` of Arbiter -> Engine policy control envelopes.
pub const NET_CTRL_POLICY: u32 = 0x4F10;
/// `DriverCtrlMsg.msg_type` of Engine -> Arbiter policy acks.
pub const NET_CTRL_POLICY_ACK: u32 = 0x4F11;

/// Install the carried admissions.
pub const POLICY_OP_ADMIT: u8 = 1;
/// Remove every admission of the carried Pact IDs (`AdmitEntry.pact`).
pub const POLICY_OP_REVOKE_PACTS: u8 = 2;
/// Set the enforcement mode (`PolicyCtrlHeader.mode`).
pub const POLICY_OP_SET_MODE: u8 = 3;
/// Drop every admission (sent before a full re-push).
pub const POLICY_OP_RESET: u8 = 4;

/// No valid policy yet: only loopback is reachable.
pub const POLICY_MODE_FROZEN: u8 = 0;
/// Check and log, but never refuse.
pub const POLICY_MODE_OBSERVE: u8 = 1;
/// Refuse anything without an admission.
pub const POLICY_MODE_ENFORCE: u8 = 2;

/// `AdmitEntry.kind`: outgoing connection or datagram destination.
pub const ADMIT_KIND_CONNECT: u8 = 0;
/// `AdmitEntry.kind`: listening on a local port (`ip` ignored).
pub const ADMIT_KIND_LISTEN: u8 = 1;
/// `AdmitEntry.kind`: any destination (`ip`/`port` ignored).
pub const ADMIT_KIND_ANY: u8 = 2;

/// `AdmitEntry.proto`: any transport.
pub const ADMIT_PROTO_ANY: u8 = 0;
pub const ADMIT_PROTO_ICMP: u8 = 1;
pub const ADMIT_PROTO_TCP: u8 = 6;
pub const ADMIT_PROTO_UDP: u8 = 17;

/// `AdmitEntry.lifetime_secs` for an admission that never expires (Pinned / Any / Listen).
pub const ADMIT_NO_EXPIRY: u32 = u32::MAX;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PolicyCtrlHeader {
    pub op: u8,
    pub count: u8,
    pub mode: u8,
    pub _pad: u8,
    /// Arbiter sequence number, echoed in [`PolicyAck`].
    pub seq: u32,
    /// Endpoint the Engine sends its [`PolicyAck`] to (0 = no ack).
    pub reply_ep: u64,
}

const _: () = assert!(core::mem::size_of::<PolicyCtrlHeader>() == 16);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AdmitEntry {
    pub subject: u64,
    /// Remote address for `ADMIT_KIND_CONNECT`.
    pub ip: Ip,
    /// Remote port (connect) or local port (listen); 0 = any port.
    pub port: u16,
    pub proto: u8,
    pub kind: u8,
    pub pact: u16,
    pub _pad: u16,
    /// Seconds from installation, or [`ADMIT_NO_EXPIRY`].
    pub lifetime_secs: u32,
    pub _pad2: u32,
}

const _: () = assert!(core::mem::size_of::<AdmitEntry>() == 40);

pub const POLICY_CTRL_MAX_ENTRIES: usize = (IPC_INLINE_PAYLOAD_SIZE
    - core::mem::size_of::<PolicyCtrlHeader>())
    / core::mem::size_of::<AdmitEntry>();

const _: () = assert!(POLICY_CTRL_MAX_ENTRIES == 4);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PolicyAck {
    pub seq: u32,
    /// 0, or a negative errno (`ENOBUFS` when the admission table is full).
    pub status: i32,
    /// Entries installed or removed.
    pub applied: u32,
    /// Kinds of addresses that this machine can speak to now: `REACHES_V4`, `REACHES_V6`.
    pub reaches: u32,
}

pub const REACHES_V4: u32 = 1;
pub const REACHES_V6: u32 = 2;

const _: () = assert!(core::mem::size_of::<PolicyAck>() == 16);

/// Subject bit marking a service-class subject.
pub const SUBJECT_CLASS_BIT: u64 = 1 << 63;

/// Subject of a Ring 1 service class.
#[inline]
pub const fn subject_from_class(class: u8) -> u64 {
    SUBJECT_CLASS_BIT | class as u64
}

/// Subject of an executable identity (BLAKE3 of the ELF image). `0` if the
/// identity is all zero (no image recorded).
#[inline]
pub const fn subject_from_image(image_id: &[u8]) -> u64 {
    if image_id.len() < 8 {
        return 0;
    }
    let tag = u64::from_le_bytes([
        image_id[0],
        image_id[1],
        image_id[2],
        image_id[3],
        image_id[4],
        image_id[5],
        image_id[6],
        image_id[7],
    ]) & !SUBJECT_CLASS_BIT;
    tag
}
