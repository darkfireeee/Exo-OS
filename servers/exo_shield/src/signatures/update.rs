//! # Signature Update System — Updates, Ed25519 Verification, Rollback
//!
//! Signature update system with:
//! - Version tracking
//! - Ed25519 verification delegated to `crypto_server`
//! - Rollback (stack of 8 snapshots)
//! - Scheduling via TSC
//!
//! ## Rules
//! - NS-01: core::sync::atomic + spin only, no heap
//! - Zero stubs, zero TODOs, zero placeholders

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use exo_syscall_abi as syscall;
use spin::Mutex;

use super::database;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum rollback depth.
const MAX_ROLLBACK_DEPTH: usize = 8;

/// Size of an Ed25519 public key (32 bytes).
pub const ED25519_PUBLIC_KEY_SIZE: usize = 32;

/// Size of an Ed25519 signature (64 bytes).
pub const ED25519_SIGNATURE_SIZE: usize = 64;

/// Size of an update block (matches `crypto_server::verify::VERIFY_MAX_MESSAGE = 4096`).
const MAX_UPDATE_PAYLOAD: usize = 4096;
#[cfg(target_os = "none")]
const EXO_SHIELD_CRYPTO_REPLY_SLOT: u64 = 0x5349_4755;
const VERIFY_UPDATE_CHUNK_SIZE: usize = syscall::CRYPTO_REQUEST_PAYLOAD_SIZE - 7;
const VERIFY_OP_BEGIN: u8 = 0;
const VERIFY_OP_UPDATE: u8 = 1;
const VERIFY_OP_FINAL: u8 = 2;
const VERIFY_OP_ABORT: u8 = 3;
#[cfg(target_os = "none")]
const IPC_RECV_TIMEOUT_MS: u64 = 5_000;
#[cfg(target_os = "none")]
const IPC_FLAG_TIMEOUT: u64 = syscall::IPC_FLAG_TIMEOUT;

// ── TSC reading ──────────────────────────────────────────────────────────────

#[inline(always)]
fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: `rdtsc` is a read-only unprivileged x86_64 instruction with no memory side effects.
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nostack, nomem),
        );
    }
    ((hi as u64) << 32) | lo as u64
}

static CRYPTO_VERIFY_IPC_LOCK: Mutex<()> = Mutex::new(());
static CRYPTO_SERVICE_TOKEN: Mutex<syscall::ExoCapTokenWire> =
    Mutex::new(syscall::ExoCapTokenWire::empty());
static UPDATE_APPLY_LOCK: Mutex<()> = Mutex::new(());

#[cfg(target_os = "none")]
fn crypto_reply_endpoint() -> Option<u64> {
    // SAFETY: SYS_GETPID takes no pointer arguments.
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
    if pid <= 0 {
        return None;
    }
    Some(((pid as u64) << 32) | EXO_SHIELD_CRYPTO_REPLY_SLOT)
}

#[cfg(not(target_os = "none"))]
fn crypto_reply_endpoint() -> Option<u64> {
    None
}

#[cfg(target_os = "none")]
fn register_crypto_reply_endpoint(reply_endpoint: u64) -> bool {
    let name = b"exo_shield_sigupd";
    // SAFETY: `name` is a valid static byte slice with matching pointer and length.
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            reply_endpoint,
        )
    };
    rc >= 0 || rc == syscall::EEXIST
}

#[cfg(not(target_os = "none"))]
fn register_crypto_reply_endpoint(_reply_endpoint: u64) -> bool {
    false
}

#[cfg(target_os = "none")]
fn drain_stale_crypto_replies(reply_endpoint: u64) {
    let mut junk = syscall::CryptoReply::new(syscall::CRYPTO_ERR_AUTH);
    for _ in 0..8 {
        // SAFETY: `junk` is a valid aligned `#[repr(C)]` receive buffer.
        let rc = unsafe {
            syscall::syscall4(
                syscall::SYS_EXO_IPC_RECV_NB,
                reply_endpoint,
                &mut junk as *mut syscall::CryptoReply as u64,
                core::mem::size_of::<syscall::CryptoReply>() as u64,
                0,
            )
        };
        if rc <= 0 {
            break;
        }
    }
}

#[cfg(target_os = "none")]
fn is_authentic_crypto_sender(sender_pid: u32) -> bool {
    sender_pid != 0 && syscall::peer_service_class(sender_pid) == syscall::SVC_CRYPTO_SERVER
}

#[cfg(target_os = "none")]
fn crypto_ipc_roundtrip(
    req: &syscall::CryptoRequest,
    reply_endpoint: u64,
) -> Option<syscall::CryptoReply> {
    drain_stale_crypto_replies(reply_endpoint);

    // SAFETY: `req` is a valid `#[repr(C)]` request buffer of exact size `size_of::<CryptoRequest>()`.
    let send_rc = unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            syscall::CRYPTO_SERVER_ENDPOINT,
            req as *const syscall::CryptoRequest as u64,
            core::mem::size_of::<syscall::CryptoRequest>() as u64,
            syscall::IPC_FLAG_INJECT_SRC_PID,
            0,
            0,
        )
    };
    if send_rc < 0 {
        return None;
    }

    let mut reply = syscall::CryptoReply::new(syscall::CRYPTO_ERR_AUTH);
    // SAFETY: `reply` is a valid `#[repr(C)]` reply buffer of exact size `size_of::<CryptoReply>()`.
    let recv_rc = unsafe {
        syscall::syscall4(
            syscall::SYS_EXO_IPC_RECV,
            reply_endpoint,
            &mut reply as *mut syscall::CryptoReply as u64,
            core::mem::size_of::<syscall::CryptoReply>() as u64,
            IPC_FLAG_TIMEOUT | IPC_RECV_TIMEOUT_MS,
        )
    };
    if recv_rc as usize != core::mem::size_of::<syscall::CryptoReply>() {
        return None;
    }
    if reply.version != syscall::CRYPTO_PROTOCOL_VERSION
        || !is_authentic_crypto_sender(reply.sender_pid)
    {
        return None;
    }
    Some(reply)
}

#[cfg(not(target_os = "none"))]
fn crypto_ipc_roundtrip(
    _req: &syscall::CryptoRequest,
    _reply_endpoint: u64,
) -> Option<syscall::CryptoReply> {
    None
}

#[cfg(target_os = "none")]
fn revoke_cached_crypto_token_locked(token: &mut syscall::ExoCapTokenWire) {
    let oid = token.object_id();
    if oid != 0 && oid <= u32::MAX as u64 {
        // SAFETY: `oid` is the `u32` capability handle minted by `exo_cap_create` for this process.
        let _ = unsafe { syscall::exo_cap_revoke(oid as u32) };
    }
    *token = syscall::ExoCapTokenWire::empty();
}

#[cfg(target_os = "none")]
fn ensure_crypto_service_token() -> bool {
    // Resolve `crypto_server`'s live PID dynamically (handles dynamic init_server PIDs
    // and ExoPhoenix cold respawns) and revoke any prior token before minting a fresh
    // 1s ExoKairos token so `SERVICE_CAP_META` never leaks slots.
    let mut token = CRYPTO_SERVICE_TOKEN.lock();
    revoke_cached_crypto_token_locked(&mut token);

    let Some(crypto_pid) = syscall::endpoint_owner_pid(syscall::CRYPTO_SERVER_ENDPOINT) else {
        return false;
    };

    let mut fresh = syscall::ExoCapTokenWire::empty();
    // SAFETY: `fresh` is a valid stack-allocated `ExoCapTokenWire` output buffer.
    let rc = unsafe {
        syscall::exo_cap_create(
            syscall::EXO_CAP_TYPE_IPC_ENDPOINT,
            syscall::EXO_CAP_RIGHT_IPC_SEND,
            crypto_pid,
            &mut fresh,
        )
    };
    if rc >= 0 && !fresh.is_empty() {
        *token = fresh;
        return true;
    }
    false
}

#[cfg(not(target_os = "none"))]
fn ensure_crypto_service_token() -> bool {
    false
}

#[cfg(target_os = "none")]
fn release_crypto_service_token() {
    let mut token = CRYPTO_SERVICE_TOKEN.lock();
    revoke_cached_crypto_token_locked(&mut token);
}

#[cfg(not(target_os = "none"))]
fn release_crypto_service_token() {}

fn crypto_verify_op_handle(
    op: u8,
    ctx_handle: u32,
    reply_endpoint: u64,
    cap_token: syscall::ExoCapTokenWire,
) -> Option<syscall::CryptoReply> {
    let mut req = syscall::CryptoRequest {
        sender_pid: 0,
        msg_type: syscall::CRYPTO_VERIFY,
        reply_endpoint,
        payload_len: 5,
        version: syscall::CRYPTO_PROTOCOL_VERSION,
        flags: 0,
        cap_token,
        payload: [0u8; syscall::CRYPTO_REQUEST_PAYLOAD_SIZE],
    };
    req.payload[0] = op;
    req.payload[1..5].copy_from_slice(&ctx_handle.to_le_bytes());
    crypto_ipc_roundtrip(&req, reply_endpoint)
}

fn crypto_verify_ed25519(
    public_key: &[u8; ED25519_PUBLIC_KEY_SIZE],
    message: &[u8],
    signature: &[u8; ED25519_SIGNATURE_SIZE],
) -> bool {
    if message.is_empty() || message.len() > MAX_UPDATE_PAYLOAD {
        return false;
    }

    let Some(reply_endpoint) = crypto_reply_endpoint() else {
        return false;
    };
    if !register_crypto_reply_endpoint(reply_endpoint) {
        return false;
    }

    let _guard = CRYPTO_VERIFY_IPC_LOCK.lock();
    if !ensure_crypto_service_token() {
        return false;
    }
    let cap_token = *CRYPTO_SERVICE_TOKEN.lock();

    let mut begin = syscall::CryptoRequest {
        sender_pid: 0,
        msg_type: syscall::CRYPTO_VERIFY,
        reply_endpoint,
        payload_len: 99,
        version: syscall::CRYPTO_PROTOCOL_VERSION,
        flags: 0,
        cap_token,
        payload: [0u8; syscall::CRYPTO_REQUEST_PAYLOAD_SIZE],
    };
    begin.payload[0] = VERIFY_OP_BEGIN;
    begin.payload[1..33].copy_from_slice(public_key);
    begin.payload[33..97].copy_from_slice(signature);
    begin.payload[97..99].copy_from_slice(&(message.len() as u16).to_le_bytes());

    let Some(begin_reply) = crypto_ipc_roundtrip(&begin, reply_endpoint) else {
        release_crypto_service_token();
        return false;
    };
    if begin_reply.status != syscall::CRYPTO_OK || begin_reply.key_handle == 0 {
        release_crypto_service_token();
        return false;
    }

    let ctx_handle = begin_reply.key_handle;
    for chunk in message.chunks(VERIFY_UPDATE_CHUNK_SIZE) {
        let mut update = syscall::CryptoRequest {
            sender_pid: 0,
            msg_type: syscall::CRYPTO_VERIFY,
            reply_endpoint,
            payload_len: (7 + chunk.len()) as u16,
            version: syscall::CRYPTO_PROTOCOL_VERSION,
            flags: 0,
            cap_token,
            payload: [0u8; syscall::CRYPTO_REQUEST_PAYLOAD_SIZE],
        };
        update.payload[0] = VERIFY_OP_UPDATE;
        update.payload[1..5].copy_from_slice(&ctx_handle.to_le_bytes());
        update.payload[5..7].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
        update.payload[7..7 + chunk.len()].copy_from_slice(chunk);

        let Some(update_reply) = crypto_ipc_roundtrip(&update, reply_endpoint) else {
            let _ = crypto_verify_op_handle(VERIFY_OP_ABORT, ctx_handle, reply_endpoint, cap_token);
            release_crypto_service_token();
            return false;
        };
        if update_reply.status != syscall::CRYPTO_OK || update_reply.key_handle != ctx_handle {
            let _ = crypto_verify_op_handle(VERIFY_OP_ABORT, ctx_handle, reply_endpoint, cap_token);
            release_crypto_service_token();
            return false;
        }
    }

    let verified = matches!(
        crypto_verify_op_handle(VERIFY_OP_FINAL, ctx_handle, reply_endpoint, cap_token),
        Some(reply) if reply.status == syscall::CRYPTO_OK && reply.key_handle == ctx_handle
    );
    release_crypto_service_token();
    verified
}

// ═══════════════════════════════════════════════════════════════════════════════
// ED25519 VERIFICATION
// ═══════════════════════════════════════════════════════════════════════════════

/// Verifies an Ed25519 signature via the centralized crypto_server.
///
/// SRV-02 forbids local cryptographic primitives in exo_shield;
/// this public API remains available but always delegates to the crypto server.
pub fn verify_ed25519(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    crypto_verify_ed25519(public_key, message, signature)
}
// ═══════════════════════════════════════════════════════════════════════════════
// VERSION AND UPDATE
// ═══════════════════════════════════════════════════════════════════════════════

/// Signature database version.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateVersion {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
    pub build: u16,
}

impl UpdateVersion {
    pub const fn new(major: u16, minor: u16, patch: u16, build: u16) -> Self {
        Self {
            major,
            minor,
            patch,
            build,
        }
    }

    pub const fn zero() -> Self {
        Self {
            major: 0,
            minor: 0,
            patch: 0,
            build: 0,
        }
    }

    /// Encodes as u64 for comparison.
    pub fn to_u64(&self) -> u64 {
        ((self.major as u64) << 48)
            | ((self.minor as u64) << 32)
            | ((self.patch as u64) << 16)
            | (self.build as u64)
    }

    pub fn is_newer_than(&self, other: &UpdateVersion) -> bool {
        self.to_u64() > other.to_u64()
    }
}

/// Update status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum UpdateStatus {
    Idle = 0,
    Downloading = 1,
    Verifying = 2,
    Applying = 3,
    Applied = 4,
    Failed = 5,
    RolledBack = 6,
}

// ── Rollback snapshot ────────────────────────────────────────────────────────

/// Signature database snapshot for rollback.
#[derive(Clone, Copy)]
struct RollbackSnapshot {
    entries: [database::SignatureEntry; database::MAX_SIGNATURES],
    count: usize,
    version: UpdateVersion,
    timestamp_tsc: u64,
    valid: bool,
}

impl RollbackSnapshot {
    const fn empty() -> Self {
        Self {
            entries: [database::SignatureEntry::empty(); database::MAX_SIGNATURES],
            count: 0,
            version: UpdateVersion::zero(),
            timestamp_tsc: 0,
            valid: false,
        }
    }

    fn reset(&mut self) {
        for entry in self.entries.iter_mut() {
            *entry = database::SignatureEntry::empty();
        }
        self.count = 0;
        self.version = UpdateVersion::zero();
        self.timestamp_tsc = 0;
        self.valid = false;
    }
}

// ── Signed update ────────────────────────────────────────────────────────────

/// Signature update header.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SignatureUpdateHeader {
    /// Update version.
    pub version: UpdateVersion,
    /// Number of signatures in this update.
    pub signature_count: u32,
    /// Total payload size (in bytes).
    pub payload_size: u32,
    /// Publisher Ed25519 public key (32 bytes).
    pub publisher_key: [u8; ED25519_PUBLIC_KEY_SIZE],
    /// Ed25519 signature of the payload (64 bytes).
    pub signature: [u8; ED25519_SIGNATURE_SIZE],
    /// TSC timestamp of creation.
    pub created_tsc: u64,
    /// CRC32 checksum of the payload.
    pub checksum: u32,
    /// Reserved.
    _reserved: [u8; 4],
}

impl SignatureUpdateHeader {
    pub const fn empty() -> Self {
        Self {
            version: UpdateVersion::zero(),
            signature_count: 0,
            payload_size: 0,
            publisher_key: [0u8; ED25519_PUBLIC_KEY_SIZE],
            signature: [0u8; ED25519_SIGNATURE_SIZE],
            created_tsc: 0,
            checksum: 0,
            _reserved: [0; 4],
        }
    }
}

const SIGNATURE_UPDATE_SIGNATURE_OFFSET: usize = core::mem::size_of::<UpdateVersion>()
    + core::mem::size_of::<u32>()
    + core::mem::size_of::<u32>()
    + ED25519_PUBLIC_KEY_SIZE;

const _: () = assert!(
    SIGNATURE_UPDATE_SIGNATURE_OFFSET
        + ED25519_SIGNATURE_SIZE
        + core::mem::size_of::<u64>()
        + core::mem::size_of::<u32>()
        + 4
        == core::mem::size_of::<SignatureUpdateHeader>(),
    "Unexpected SignatureUpdateHeader layout"
);

/// Wire size of one `EncodedSignature` (40 bytes, matching `#[repr(C)]` layout).
pub const ENCODED_SIGNATURE_WIRE_SIZE: usize = 4 + database::PATTERN_SIZE + 4;
const _: () = assert!(
    core::mem::size_of::<EncodedSignature>() == ENCODED_SIGNATURE_WIRE_SIZE,
    "EncodedSignature wire size mismatch"
);

/// Safe little-endian serializer for `SignatureUpdateHeader` with signature
/// bytes zeroed (eliminates `from_raw_parts` over struct bytes).
fn encode_header_without_signature(header: &SignatureUpdateHeader, dst: &mut [u8]) {
    dst[0..2].copy_from_slice(&header.version.major.to_le_bytes());
    dst[2..4].copy_from_slice(&header.version.minor.to_le_bytes());
    dst[4..6].copy_from_slice(&header.version.patch.to_le_bytes());
    dst[6..8].copy_from_slice(&header.version.build.to_le_bytes());
    dst[8..12].copy_from_slice(&header.signature_count.to_le_bytes());
    dst[12..16].copy_from_slice(&header.payload_size.to_le_bytes());
    dst[16..48].copy_from_slice(&header.publisher_key);
    dst[48..112].fill(0); // signature zeroed during verification
    dst[112..120].copy_from_slice(&header.created_tsc.to_le_bytes());
    dst[120..124].copy_from_slice(&header.checksum.to_le_bytes());
    dst[124..128].fill(0); // reserved padding zeroed
}

/// Safe unaligned little-endian decoder for `EncodedSignature` (eliminates
/// unaligned `core::ptr::read` UB on 1-aligned `&[u8]` slices).
pub fn decode_encoded_signature(bytes: &[u8]) -> Option<EncodedSignature> {
    if bytes.len() < ENCODED_SIGNATURE_WIRE_SIZE {
        return None;
    }
    let id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let mut pattern = [0u8; database::PATTERN_SIZE];
    pattern.copy_from_slice(&bytes[4..4 + database::PATTERN_SIZE]);
    let base = 4 + database::PATTERN_SIZE;
    Some(EncodedSignature {
        id,
        pattern,
        pattern_len: bytes[base],
        severity: bytes[base + 1],
        category: bytes[base + 2],
        enabled: bytes[base + 3],
    })
}

// ── Encoded signature entry for update ───────────────────────────────────────

/// Signature encoded in an update payload.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EncodedSignature {
    pub id: u32,
    pub pattern: [u8; database::PATTERN_SIZE],
    pub pattern_len: u8,
    pub severity: u8,
    pub category: u8,
    pub enabled: u8,
}

impl EncodedSignature {
    pub fn to_entry(&self) -> database::SignatureEntry {
        let mut entry = database::SignatureEntry::empty();
        entry.id = self.id;
        entry.pattern = self.pattern;
        entry.pattern_len = self.pattern_len;
        entry.severity =
            database::Severity::from_u8(self.severity).unwrap_or(database::Severity::Low);
        entry.category =
            database::Category::from_u8(self.category).unwrap_or(database::Category::Custom);
        entry.enabled = self.enabled != 0;
        entry
    }

    pub fn from_entry(entry: &database::SignatureEntry) -> Self {
        Self {
            id: entry.id,
            pattern: entry.pattern,
            pattern_len: entry.pattern_len,
            severity: entry.severity.as_u8(),
            category: entry.category.as_u8(),
            enabled: if entry.enabled { 1 } else { 0 },
        }
    }
}

// ── CRC32 computation ────────────────────────────────────────────────────────

/// CRC32 table (IEEE 802.3).
static CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut crc = i;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb88320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i as usize] = crc;
        i += 1;
    }
    table
};

/// Computes the CRC32 of a buffer.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffffffffu32;
    for &byte in data.iter() {
        let idx = ((crc ^ byte as u32) & 0xff) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    crc ^ 0xffffffff
}

// ── Update manager ───────────────────────────────────────────────────────────

static UPDATE_MANAGER: Mutex<UpdateManagerInner> = Mutex::new(UpdateManagerInner::new());

static CURRENT_VERSION: AtomicU64 = AtomicU64::new(0);
static UPDATE_STATUS: AtomicU8 = AtomicU8::new(UpdateStatus::Idle as u8);
static LAST_UPDATE_TSC: AtomicU64 = AtomicU64::new(0);
static NEXT_SCHEDULED_TSC: AtomicU64 = AtomicU64::new(0);
static TOTAL_UPDATES_APPLIED: AtomicU32 = AtomicU32::new(0);
static TOTAL_UPDATES_FAILED: AtomicU32 = AtomicU32::new(0);

struct UpdateManagerInner {
    current_version: UpdateVersion,
    rollback_stack: [RollbackSnapshot; MAX_ROLLBACK_DEPTH],
    rollback_depth: usize,
    trusted_keys: [[u8; ED25519_PUBLIC_KEY_SIZE]; 4],
    trusted_key_count: usize,
}

impl UpdateManagerInner {
    const fn new() -> Self {
        Self {
            current_version: UpdateVersion::zero(),
            rollback_stack: [
                RollbackSnapshot::empty(),
                RollbackSnapshot::empty(),
                RollbackSnapshot::empty(),
                RollbackSnapshot::empty(),
                RollbackSnapshot::empty(),
                RollbackSnapshot::empty(),
                RollbackSnapshot::empty(),
                RollbackSnapshot::empty(),
            ],
            rollback_depth: 0,
            trusted_keys: [[0u8; ED25519_PUBLIC_KEY_SIZE]; 4],
            trusted_key_count: 0,
        }
    }
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Adds a trusted public key for update verification.
pub fn add_trusted_key(key: &[u8; ED25519_PUBLIC_KEY_SIZE]) -> bool {
    let mut mgr = UPDATE_MANAGER.lock();
    if mgr.trusted_key_count >= 4 {
        return false;
    }

    // Check if the key already exists
    for i in 0..mgr.trusted_key_count {
        let mut diff = 0u8;
        for j in 0..ED25519_PUBLIC_KEY_SIZE {
            diff |= mgr.trusted_keys[i][j] ^ key[j];
        }
        if diff == 0 {
            return true; // Already present
        }
    }

    let idx = mgr.trusted_key_count;
    mgr.trusted_keys[idx] = *key;
    mgr.trusted_key_count += 1;
    true
}

/// Removes a trusted public key.
pub fn remove_trusted_key(key: &[u8; ED25519_PUBLIC_KEY_SIZE]) -> bool {
    let mut mgr = UPDATE_MANAGER.lock();
    for i in 0..mgr.trusted_key_count {
        let mut diff = 0u8;
        for j in 0..ED25519_PUBLIC_KEY_SIZE {
            diff |= mgr.trusted_keys[i][j] ^ key[j];
        }
        if diff == 0 {
            // Shift subsequent keys
            for k in i..mgr.trusted_key_count - 1 {
                mgr.trusted_keys[k] = mgr.trusted_keys[k + 1];
            }
            mgr.trusted_key_count -= 1;
            let last_idx = mgr.trusted_key_count;
            mgr.trusted_keys[last_idx] = [0u8; ED25519_PUBLIC_KEY_SIZE];
            return true;
        }
    }
    false
}

/// Verifies the Ed25519 signature of an update against trusted keys.
fn verify_update_signature(header: &SignatureUpdateHeader, payload: &[u8]) -> bool {
    let mut trusted_keys = [[0u8; ED25519_PUBLIC_KEY_SIZE]; 4];
    let trusted_key_count = {
        let mgr = UPDATE_MANAGER.lock();
        for i in 0..mgr.trusted_key_count {
            trusted_keys[i] = mgr.trusted_keys[i];
        }
        mgr.trusted_key_count
    };

    let mut publisher_trusted = false;
    for trusted_key in trusted_keys.iter().take(trusted_key_count) {
        let mut diff = 0u8;
        for i in 0..ED25519_PUBLIC_KEY_SIZE {
            diff |= trusted_key[i] ^ header.publisher_key[i];
        }
        if diff == 0 {
            publisher_trusted = true;
            break;
        }
    }
    if !publisher_trusted {
        return false;
    }

    // Build the message to verify: header (without signature) || payload
    let header_size = core::mem::size_of::<SignatureUpdateHeader>();
    let msg_len = header_size + payload.len();
    if msg_len > MAX_UPDATE_PAYLOAD {
        return false;
    }

    let mut msg = [0u8; MAX_UPDATE_PAYLOAD];
    // Encode the header deterministically with signature bytes zeroed (no raw byte cast).
    encode_header_without_signature(header, &mut msg[..header_size]);
    if !payload.is_empty() {
        msg[header_size..header_size + payload.len()].copy_from_slice(payload);
    }

    crypto_verify_ed25519(&header.publisher_key, &msg[..msg_len], &header.signature)
}

/// Verifies the payload CRC32.
fn verify_update_checksum(header: &SignatureUpdateHeader, payload: &[u8]) -> bool {
    let computed = crc32(payload);
    computed == header.checksum
}

/// Creates a snapshot of the current database for rollback.
fn create_snapshot(version: UpdateVersion) -> bool {
    let mut mgr = UPDATE_MANAGER.lock();

    if mgr.rollback_depth >= MAX_ROLLBACK_DEPTH {
        // Shift the stack (FIFO: discard the oldest).
        mgr.rollback_stack.copy_within(1..MAX_ROLLBACK_DEPTH, 0);
        mgr.rollback_stack[MAX_ROLLBACK_DEPTH - 1].reset();
        mgr.rollback_depth = MAX_ROLLBACK_DEPTH - 1;
    }

    let idx = mgr.rollback_depth;
    mgr.rollback_stack[idx].version = version;
    mgr.rollback_stack[idx].timestamp_tsc = read_tsc();
    mgr.rollback_stack[idx].count = database::snapshot(
        &mut mgr.rollback_stack[idx].entries,
        database::MAX_SIGNATURES,
    );
    mgr.rollback_stack[idx].valid = true;
    mgr.rollback_depth += 1;

    true
}

/// Applies a signature update.
///
/// # Arguments
/// - `header`: update header (with signature).
/// - `payload`: update data (sequence of EncodedSignature).
/// - `merge`: if true, merges with existing signatures; if false, replaces.
///
/// # Returns
/// - UpdateStatus::Applied on success.
/// - UpdateStatus::Failed on failure.
pub fn apply_update(header: &SignatureUpdateHeader, payload: &[u8], merge: bool) -> UpdateStatus {
    // Serialize the entire verify -> snapshot -> apply -> version commit sequence
    // to prevent TOCTOU races between concurrent update attempts.
    let _apply_guard = UPDATE_APPLY_LOCK.lock();
    UPDATE_STATUS.store(UpdateStatus::Verifying as u8, Ordering::Release);

    // 1. Validate monotonic version (no downgrade even in merge mode) and exact payload framing.
    let current_ver = {
        let mgr = UPDATE_MANAGER.lock();
        mgr.current_version
    };

    let version_ok = if merge {
        header.version.to_u64() >= current_ver.to_u64()
    } else {
        header.version.is_newer_than(&current_ver)
    };
    if !version_ok {
        UPDATE_STATUS.store(UpdateStatus::Failed as u8, Ordering::Release);
        TOTAL_UPDATES_FAILED.fetch_add(1, Ordering::Relaxed);
        return UpdateStatus::Failed;
    }

    let expected_size = match (header.signature_count as usize)
        .checked_mul(ENCODED_SIGNATURE_WIRE_SIZE)
    {
        Some(sz) => sz,
        None => {
            UPDATE_STATUS.store(UpdateStatus::Failed as u8, Ordering::Release);
            TOTAL_UPDATES_FAILED.fetch_add(1, Ordering::Relaxed);
            return UpdateStatus::Failed;
        }
    };
    if header.payload_size as usize != payload.len() || payload.len() != expected_size {
        UPDATE_STATUS.store(UpdateStatus::Failed as u8, Ordering::Release);
        TOTAL_UPDATES_FAILED.fetch_add(1, Ordering::Relaxed);
        return UpdateStatus::Failed;
    }

    // 2. Verify CRC32
    if !verify_update_checksum(header, payload) {
        UPDATE_STATUS.store(UpdateStatus::Failed as u8, Ordering::Release);
        TOTAL_UPDATES_FAILED.fetch_add(1, Ordering::Relaxed);
        return UpdateStatus::Failed;
    }

    // 3. Verify Ed25519 signature
    if !verify_update_signature(header, payload) {
        UPDATE_STATUS.store(UpdateStatus::Failed as u8, Ordering::Release);
        TOTAL_UPDATES_FAILED.fetch_add(1, Ordering::Relaxed);
        return UpdateStatus::Failed;
    }

    // 4. Create a snapshot for rollback
    if !create_snapshot(current_ver) {
        UPDATE_STATUS.store(UpdateStatus::Failed as u8, Ordering::Release);
        TOTAL_UPDATES_FAILED.fetch_add(1, Ordering::Relaxed);
        return UpdateStatus::Failed;
    }

    UPDATE_STATUS.store(UpdateStatus::Applying as u8, Ordering::Release);

    // 5. Decode and apply signatures safely (no unaligned pointer read)
    if !merge {
        database::database_init();
    }

    let mut applied = 0u32;
    for i in 0..header.signature_count as usize {
        let offset = i * ENCODED_SIGNATURE_WIRE_SIZE;
        let Some(encoded) =
            decode_encoded_signature(&payload[offset..offset + ENCODED_SIGNATURE_WIRE_SIZE])
        else {
            break;
        };

        let entry = encoded.to_entry();
        if !entry.is_valid() {
            continue;
        }

        let added_id = database::add_signature_with_id(
            entry.id,
            &entry.pattern[..entry.pattern_len as usize],
            entry.severity,
            entry.category,
            entry.enabled,
        );

        if added_id != 0 {
            applied += 1;
        }
    }

    if header.signature_count > 0 && applied == 0 {
        let _ = rollback();
        UPDATE_STATUS.store(UpdateStatus::Failed as u8, Ordering::Release);
        TOTAL_UPDATES_FAILED.fetch_add(1, Ordering::Relaxed);
        return UpdateStatus::Failed;
    }

    // 6. Commit monotonic version
    {
        let mut mgr = UPDATE_MANAGER.lock();
        if header.version.to_u64() > mgr.current_version.to_u64() {
            mgr.current_version = header.version;
        }
        CURRENT_VERSION.store(mgr.current_version.to_u64(), Ordering::Release);
    }

    LAST_UPDATE_TSC.store(read_tsc(), Ordering::Release);
    TOTAL_UPDATES_APPLIED.fetch_add(1, Ordering::Relaxed);

    UPDATE_STATUS.store(UpdateStatus::Applied as u8, Ordering::Release);
    UpdateStatus::Applied
}

/// Performs a rollback to the previous version.
///
/// # Returns
/// - true if rollback succeeded, false if no snapshot is available.
pub fn rollback() -> bool {
    let mut mgr = UPDATE_MANAGER.lock();

    if mgr.rollback_depth == 0 {
        return false;
    }

    mgr.rollback_depth -= 1;
    let snapshot_idx = mgr.rollback_depth;
    let snapshot = &mgr.rollback_stack[snapshot_idx];
    if !snapshot.valid {
        mgr.rollback_depth += 1;
        return false;
    }

    // Restore signatures
    let restored = database::restore(&snapshot.entries[..snapshot.count]);
    let snapshot_version = snapshot.version;
    mgr.current_version = snapshot_version;

    // Invalidate the snapshot
    mgr.rollback_stack[snapshot_idx].valid = false;

    CURRENT_VERSION.store(snapshot_version.to_u64(), Ordering::Release);
    LAST_UPDATE_TSC.store(read_tsc(), Ordering::Release);
    UPDATE_STATUS.store(UpdateStatus::RolledBack as u8, Ordering::Release);

    let _ = restored;
    true
}

/// Schedules an update check at a future TSC.
pub fn schedule_update_check(tsc_deadline: u64) {
    NEXT_SCHEDULED_TSC.store(tsc_deadline, Ordering::Release);
}

/// Checks whether an update is due (to be called periodically).
///
/// # Returns
/// - true if a check is due, false otherwise.
pub fn is_update_due() -> bool {
    let deadline = NEXT_SCHEDULED_TSC.load(Ordering::Acquire);
    if deadline == 0 {
        return false;
    }
    let now = read_tsc();
    now >= deadline
}

/// Returns the current version.
pub fn get_current_version() -> UpdateVersion {
    let mgr = UPDATE_MANAGER.lock();
    mgr.current_version
}

/// Returns the current status.
pub fn get_update_status() -> UpdateStatus {
    match UPDATE_STATUS.load(Ordering::Acquire) {
        0 => UpdateStatus::Idle,
        1 => UpdateStatus::Downloading,
        2 => UpdateStatus::Verifying,
        3 => UpdateStatus::Applying,
        4 => UpdateStatus::Applied,
        5 => UpdateStatus::Failed,
        6 => UpdateStatus::RolledBack,
        _ => UpdateStatus::Idle,
    }
}

/// Update statistics.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UpdateStats {
    pub current_version: UpdateVersion,
    pub status: UpdateStatus,
    pub updates_applied: u32,
    pub updates_failed: u32,
    pub rollback_depth: usize,
    pub last_update_tsc: u64,
    pub next_scheduled_tsc: u64,
}

/// Returns update statistics.
pub fn get_update_stats() -> UpdateStats {
    let mgr = UPDATE_MANAGER.lock();
    UpdateStats {
        current_version: mgr.current_version,
        status: get_update_status(),
        updates_applied: TOTAL_UPDATES_APPLIED.load(Ordering::Relaxed),
        updates_failed: TOTAL_UPDATES_FAILED.load(Ordering::Relaxed),
        rollback_depth: mgr.rollback_depth,
        last_update_tsc: LAST_UPDATE_TSC.load(Ordering::Relaxed),
        next_scheduled_tsc: NEXT_SCHEDULED_TSC.load(Ordering::Relaxed),
    }
}

/// Initializes the update manager.
pub fn update_init() {
    if let Some(reply_endpoint) = crypto_reply_endpoint() {
        let _ = register_crypto_reply_endpoint(reply_endpoint);
    }
    let _ = ensure_crypto_service_token();
    let mut mgr = UPDATE_MANAGER.lock();
    mgr.current_version = UpdateVersion::new(1, 0, 0, 0);
    mgr.rollback_depth = 0;
    mgr.trusted_key_count = 0;
    for i in 0..MAX_ROLLBACK_DEPTH {
        mgr.rollback_stack[i].reset();
    }
    for i in 0..4 {
        mgr.trusted_keys[i] = [0u8; ED25519_PUBLIC_KEY_SIZE];
    }

    CURRENT_VERSION.store(mgr.current_version.to_u64(), Ordering::Release);
    UPDATE_STATUS.store(UpdateStatus::Idle as u8, Ordering::Release);
    LAST_UPDATE_TSC.store(0, Ordering::Release);
    NEXT_SCHEDULED_TSC.store(0, Ordering::Release);
    TOTAL_UPDATES_APPLIED.store(0, Ordering::Release);
    TOTAL_UPDATES_FAILED.store(0, Ordering::Release);
}
