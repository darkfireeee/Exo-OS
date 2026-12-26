//! # tls — `ExoIPC-KX` Internal Inter-Server Session Protocol (`crypto_server`, SRV-04)
//!
//! Lightweight authenticated key-exchange and record protection protocol for
//! Exo-OS Stratum 1 inter-server IPC (wire opcodes `CRYPTO_TLS_*` retained for ABI
//! compatibility; this is **not** a standard X.509 / RFC 8446 TLS 1.3 stack).
//!
//! ## Cryptographic Suite (`0xE701`)
//! - Key exchange: Ephemeral X25519 ECDH (`x25519-dalek`, RFC 7748 §6 neutral-point check)
//! - Key schedule: Domain-separated keyed BLAKE3 XOF KDF
//! - Record AEAD: XChaCha20-Poly1305 (`chacha20poly1305`, 192-bit deterministic counter nonce)
//! - Wire record: `nonce[24] || ciphertext[N] || tag[16]`, where
//!   `nonce = write_iv[12] || seq_le[8] || dir_tag_le[4]` and
//!   `aad = content_type[1] || suite_le[2] || seq_le[8]`
//!
//! ## Security Properties
//! - Strict `owner_principal: u64` isolation (zero wildcard bypasses, no `u32` truncation)
//! - Generation-tagged session handles `(gen24 << 8) | (idx + 1)` preventing ABA reuse
//! - Dedicated `ephemeral_private` field scrubbed immediately on DH completion or error
//! - Strict monotonic `recv_counter` anti-replay protection
//! - Immediate key shredding on close, error, timeout, or `PHOENIX_WAKE_ENTROPY`

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use x25519_dalek::{PublicKey, StaticSecret};

use crate::wire::wipe_bytes;
use crate::xchacha20::{self, NONCE_SIZE, TAG_SIZE};

// ── Constants ────────────────────────────────────────────────────────────────

const RANDOM_SIZE: usize = 32;
const SHARED_SECRET_SIZE: usize = 32;
const KEY_SIZE: usize = 32;
const IV_SIZE: usize = 12;

/// Maximum number of concurrent `ExoIPC-KX` sessions across all callers.
const MAX_SESSIONS: usize = 16;
/// Per-owner session quota to prevent single-caller pool exhaustion.
const MAX_SESSIONS_PER_OWNER: usize = 4;

const TLS_ROLE_SERVER: u32 = 1 << 0;

/// Session idle timeout (~60 seconds at 3 GHz).
const SESSION_TIMEOUT_TSC: u64 = 180_000_000_000;

/// Direction tags embedded in bytes `[20..24]` of each deterministic record nonce.
const EXOIPC_KX_DIR_C2S: u32 = 0x4353_4B58; // "XKS C->S"
const EXOIPC_KX_DIR_S2C: u32 = 0x5343_4B58; // "XKS S->C"

const HANDLE_SLOT_MASK: u32 = 0xFF;
const HANDLE_GEN_MASK: u32 = 0x00FF_FFFF;

// ── Helpers ──────────────────────────────────────────────────────────────────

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

#[inline]
fn next_generation(current: u32) -> u32 {
    let next = current.wrapping_add(1) & HANDLE_GEN_MASK;
    if next == 0 {
        1
    } else {
        next
    }
}

#[inline]
fn encode_handle(idx: usize, gen: u32) -> u32 {
    (gen << 8) | ((idx + 1) as u32)
}

#[inline]
fn decode_handle(handle: u32) -> Option<(usize, u32)> {
    let slot_num = (handle & HANDLE_SLOT_MASK) as usize;
    let gen = (handle >> 8) & HANDLE_GEN_MASK;
    if slot_num == 0 || slot_num > MAX_SESSIONS || gen == 0 {
        return None;
    }
    Some((slot_num - 1, gen))
}

#[inline]
fn dec_active_sessions(delta: u32) {
    if delta == 0 {
        return;
    }
    let _ = ACTIVE_SESSION_COUNT.fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
        Some(cur.saturating_sub(delta))
    });
}

fn fill_random(buf: &mut [u8]) -> bool {
    crate::secure_random(buf)
}

#[inline]
fn build_record_nonce(iv: &[u8; IV_SIZE], seq: u64, dir_tag: u32) -> [u8; NONCE_SIZE] {
    let mut nonce = [0u8; NONCE_SIZE];
    nonce[0..12].copy_from_slice(iv);
    nonce[12..20].copy_from_slice(&seq.to_le_bytes());
    nonce[20..24].copy_from_slice(&dir_tag.to_le_bytes());
    nonce
}

#[inline]
fn build_record_aad(content_type: ContentType, suite: u16, seq: u64) -> [u8; 11] {
    let mut aad = [0u8; 11];
    aad[0] = content_type as u8;
    aad[1..3].copy_from_slice(&suite.to_le_bytes());
    aad[3..11].copy_from_slice(&seq.to_le_bytes());
    aad
}

// ── Protocol enums ───────────────────────────────────────────────────────────

/// Sole `ExoIPC-KX` cipher suite (`X25519` + `BLAKE3-KDF` + `XChaCha20-Poly1305`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum CipherSuite {
    /// Wire suite ID `0xE701` (`XChaCha20-Poly1305` + `BLAKE3-KDF`).
    XChaCha20Poly1305 = 0xE701,
}

impl CipherSuite {
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            0xE701 => Some(Self::XChaCha20Poly1305),
            _ => None,
        }
    }
}

/// State of an `ExoIPC-KX` session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TlsState {
    Closed = 0,
    HandshakePending = 1,
    KeyExchange = 2,
    Verified = 3,
    Error = 4,
}

impl TlsState {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Closed),
            1 => Some(Self::HandshakePending),
            2 => Some(Self::KeyExchange),
            3 => Some(Self::Verified),
            4 => Some(Self::Error),
            _ => None,
        }
    }
}

/// Record content types bound in AAD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ContentType {
    Invalid = 0,
    Alert = 21,
    Handshake = 22,
    ApplicationData = 23,
}

// ── Session table ────────────────────────────────────────────────────────────

/// `ExoIPC-KX` session slot (fixed-size, zero heap allocation).
#[repr(C)]
pub struct TlsSession {
    pub state: u8,
    pub cipher_suite: u16,
    pub generation: u32,
    pub client_random: [u8; RANDOM_SIZE],
    pub server_random: [u8; RANDOM_SIZE],
    /// Dedicated ephemeral X25519 private scalar (scrubbed immediately after DH or on error).
    ephemeral_private: [u8; 32],
    pub shared_secret: [u8; SHARED_SECRET_SIZE],
    pub handshake_hash: [u8; 32],
    pub client_write_key: [u8; KEY_SIZE],
    pub server_write_key: [u8; KEY_SIZE],
    pub client_write_iv: [u8; IV_SIZE],
    pub server_write_iv: [u8; IV_SIZE],
    pub send_counter: AtomicU64,
    pub recv_counter: AtomicU64,
    /// Full 64-bit owning principal (authenticated PID for userspace, or kernel capability OID).
    pub owner_principal: u64,
    pub peer_pid: u32,
    pub key_handle: u32,
    pub last_activity_tsc: AtomicU64,
    pub flags: u32,
}

impl TlsSession {
    pub const fn new() -> Self {
        Self {
            state: TlsState::Closed as u8,
            cipher_suite: CipherSuite::XChaCha20Poly1305 as u16,
            generation: 0,
            client_random: [0u8; RANDOM_SIZE],
            server_random: [0u8; RANDOM_SIZE],
            ephemeral_private: [0u8; 32],
            shared_secret: [0u8; SHARED_SECRET_SIZE],
            handshake_hash: [0u8; 32],
            client_write_key: [0u8; KEY_SIZE],
            server_write_key: [0u8; KEY_SIZE],
            client_write_iv: [0u8; IV_SIZE],
            server_write_iv: [0u8; IV_SIZE],
            send_counter: AtomicU64::new(0),
            recv_counter: AtomicU64::new(0),
            owner_principal: 0,
            peer_pid: 0,
            key_handle: 0,
            last_activity_tsc: AtomicU64::new(0),
            flags: 0,
        }
    }

    pub fn is_active(&self) -> bool {
        self.state == TlsState::Verified as u8
    }

    /// Cryptographically wipes all secret and handshake buffers in this slot.
    fn shred_keys(&mut self) {
        wipe_bytes(&mut self.ephemeral_private);
        wipe_bytes(&mut self.shared_secret);
        wipe_bytes(&mut self.client_write_key);
        wipe_bytes(&mut self.server_write_key);
        wipe_bytes(&mut self.client_write_iv);
        wipe_bytes(&mut self.server_write_iv);
        wipe_bytes(&mut self.handshake_hash);
        wipe_bytes(&mut self.client_random);
        wipe_bytes(&mut self.server_random);
    }

    /// Closes, wipes, resets metadata, and advances the slot generation to prevent ABA reuse.
    fn close_and_reset(&mut self) {
        self.shred_keys();
        self.state = TlsState::Closed as u8;
        self.owner_principal = 0;
        self.peer_pid = 0;
        self.key_handle = 0;
        self.send_counter.store(0, Ordering::Release);
        self.recv_counter.store(0, Ordering::Release);
        self.last_activity_tsc.store(0, Ordering::Release);
        self.flags = 0;
        self.generation = next_generation(self.generation);
    }
}

static SESSION_POOL: spin::Mutex<[TlsSession; MAX_SESSIONS]> =
    spin::Mutex::new([const { TlsSession::new() }; MAX_SESSIONS]);

static ACTIVE_SESSION_COUNT: AtomicU32 = AtomicU32::new(0);

// ── Keyed BLAKE3 derivation ──────────────────────────────────────────────────

fn hkdf_expand(secret: &[u8], label: &[u8], context: &[u8], output: &mut [u8]) {
    let salt = [0u8; 32];
    let mut prk = *blake3::keyed_hash(&salt, secret).as_bytes();
    let mut hasher = blake3::Hasher::new_keyed(&prk);
    hasher.update(b"Exo-OS ExoIPC-KX v1 traffic secret");
    hasher.update(label);
    hasher.update(context);
    hasher.finalize_xof().fill(output);
    wipe_bytes(&mut prk);
}

fn derive_traffic_keys(session: &mut TlsSession) {
    let mut derived_secret = [0u8; 32];
    let mut full_context = [0u8; 64];
    full_context[..32].copy_from_slice(&session.client_random);
    full_context[32..64].copy_from_slice(&session.server_random);

    hkdf_expand(
        &session.shared_secret,
        b"derived",
        &full_context,
        &mut derived_secret,
    );
    hkdf_expand(
        &derived_secret,
        b"c ws",
        &full_context,
        &mut session.client_write_key,
    );
    hkdf_expand(
        &derived_secret,
        b"s ws",
        &full_context,
        &mut session.server_write_key,
    );
    hkdf_expand(
        &derived_secret,
        b"c wi",
        &full_context,
        &mut session.client_write_iv,
    );
    hkdf_expand(
        &derived_secret,
        b"s wi",
        &full_context,
        &mut session.server_write_iv,
    );

    // Compute transcript binding hash and wipe temporary derivation material.
    let mut th = blake3::Hasher::new();
    th.update(&session.cipher_suite.to_le_bytes());
    th.update(&full_context);
    session.handshake_hash = *th.finalize().as_bytes();

    wipe_bytes(&mut derived_secret);
    wipe_bytes(&mut full_context);
    // Shared secret is no longer needed once traffic keys are derived.
    wipe_bytes(&mut session.shared_secret);
}

// ── X25519 ───────────────────────────────────────────────────────────────────

/// X25519 ECDH via `x25519-dalek`, rejecting the all-zeros neutral point (RFC 7748 §6).
fn x25519_dh(private_key: &[u8; 32], public_key: &[u8; 32]) -> Option<[u8; 32]> {
    let secret = StaticSecret::from(*private_key);
    let public = PublicKey::from(*public_key);
    let shared = secret.diffie_hellman(&public).to_bytes();

    let non_zero = shared.iter().fold(0u8, |acc, &b| acc | b);
    if non_zero == 0 {
        None
    } else {
        Some(shared)
    }
}

fn generate_x25519_keypair() -> Option<([u8; 32], [u8; 32])> {
    let mut private = [0u8; 32];
    if !fill_random(&mut private) {
        wipe_bytes(&mut private);
        return None;
    }
    let secret = StaticSecret::from(private);
    let public = PublicKey::from(&secret).to_bytes();
    Some((private, public))
}

fn reap_expired_locked(pool: &mut [TlsSession; MAX_SESSIONS], now: u64) -> u32 {
    let mut closed = 0u32;
    for session in pool.iter_mut() {
        if session.state == TlsState::Closed as u8 {
            continue;
        }
        let last = session.last_activity_tsc.load(Ordering::Acquire);
        if now.wrapping_sub(last) > SESSION_TIMEOUT_TSC {
            session.close_and_reset();
            closed += 1;
        }
    }
    dec_active_sessions(closed);
    closed
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Initiates an `ExoIPC-KX` client handshake.
///
/// ClientHello layout (67 bytes):
/// `msg_type=1 || suite_le[2] || client_random[32] || client_x25519_pub[32]`
pub fn tls_handshake_initiate(owner_principal: u64, peer_pid: u32) -> (u32, [u8; 67]) {
    let mut hello = [0u8; 67];
    if owner_principal == 0 {
        return (0, hello);
    }

    let now = read_tsc();
    let mut pool = SESSION_POOL.lock();
    let _ = reap_expired_locked(&mut pool, now);

    let mut owner_count = 0usize;
    let mut free_idx = None;
    for (idx, session) in pool.iter().enumerate() {
        if session.state != TlsState::Closed as u8 {
            if session.owner_principal == owner_principal {
                owner_count += 1;
            }
        } else if free_idx.is_none() {
            free_idx = Some(idx);
        }
    }

    if owner_count >= MAX_SESSIONS_PER_OWNER {
        return (0, hello);
    }
    let Some(idx) = free_idx else {
        return (0, hello);
    };

    let session = &mut pool[idx];
    if !fill_random(&mut session.client_random) {
        wipe_bytes(&mut session.client_random);
        return (0, hello);
    }
    let (mut private_key, public_key) = match generate_x25519_keypair() {
        Some(kp) => kp,
        None => {
            wipe_bytes(&mut session.client_random);
            return (0, hello);
        }
    };

    session.ephemeral_private.copy_from_slice(&private_key);
    wipe_bytes(&mut private_key);

    hello[0] = 1; // ClientHello
    hello[1..3].copy_from_slice(&(CipherSuite::XChaCha20Poly1305 as u16).to_le_bytes());
    hello[3..35].copy_from_slice(&session.client_random);
    hello[35..67].copy_from_slice(&public_key);

    let gen = next_generation(session.generation);
    session.generation = gen;
    session.state = TlsState::HandshakePending as u8;
    session.cipher_suite = CipherSuite::XChaCha20Poly1305 as u16;
    session.owner_principal = owner_principal;
    session.peer_pid = peer_pid;
    session.flags = 0;
    session.send_counter.store(1, Ordering::Release);
    session.recv_counter.store(0, Ordering::Release);
    session.last_activity_tsc.store(now, Ordering::Release);

    ACTIVE_SESSION_COUNT.fetch_add(1, Ordering::AcqRel);
    (encode_handle(idx, gen), hello)
}

/// Processes a 67-byte ServerHello and completes the client-side `ExoIPC-KX` handshake.
///
/// ServerHello layout (67 bytes):
/// `msg_type=2 || suite_le[2] || server_random[32] || server_x25519_pub[32]`
///
/// Any malformed message or weak public key immediately shreds and releases the session slot.
pub fn tls_handshake_complete_client(
    session_handle: u32,
    caller_principal: u64,
    server_hello: &[u8],
) -> bool {
    let Some((idx, expected_gen)) = decode_handle(session_handle) else {
        return false;
    };

    let mut pool = SESSION_POOL.lock();
    let session = &mut pool[idx];

    if session.state != TlsState::HandshakePending as u8
        || session.generation != expected_gen
        || session.owner_principal != caller_principal
    {
        return false;
    }

    if server_hello.len() != 67 || server_hello[0] != 2 {
        session.close_and_reset();
        dec_active_sessions(1);
        return false;
    }

    let suite = u16::from_le_bytes([server_hello[1], server_hello[2]]);
    if suite != CipherSuite::XChaCha20Poly1305 as u16 {
        session.close_and_reset();
        dec_active_sessions(1);
        return false;
    }

    let mut private_key = session.ephemeral_private;
    wipe_bytes(&mut session.ephemeral_private);

    let mut server_public = [0u8; 32];
    server_public.copy_from_slice(&server_hello[35..67]);

    let shared = match x25519_dh(&private_key, &server_public) {
        Some(s) => s,
        None => {
            wipe_bytes(&mut private_key);
            session.close_and_reset();
            dec_active_sessions(1);
            return false;
        }
    };
    wipe_bytes(&mut private_key);

    session.server_random.copy_from_slice(&server_hello[3..35]);
    session.shared_secret = shared;
    derive_traffic_keys(session);

    session.state = TlsState::Verified as u8;
    session.send_counter.store(1, Ordering::Release);
    session.recv_counter.store(0, Ordering::Release);
    session
        .last_activity_tsc
        .store(read_tsc(), Ordering::Release);

    true
}

/// Processes a 67-byte ClientHello and returns a generation-tagged handle and 67-byte ServerHello.
pub fn tls_handshake_respond(
    client_hello: &[u8],
    owner_principal: u64,
    peer_pid: u32,
) -> (u32, [u8; 67]) {
    let mut server_hello = [0u8; 67];
    if owner_principal == 0 || client_hello.len() != 67 || client_hello[0] != 1 {
        return (0, server_hello);
    }

    let suite = u16::from_le_bytes([client_hello[1], client_hello[2]]);
    if suite != CipherSuite::XChaCha20Poly1305 as u16 {
        return (0, server_hello);
    }

    let now = read_tsc();
    let mut pool = SESSION_POOL.lock();
    let _ = reap_expired_locked(&mut pool, now);

    let mut owner_count = 0usize;
    let mut free_idx = None;
    for (idx, session) in pool.iter().enumerate() {
        if session.state != TlsState::Closed as u8 {
            if session.owner_principal == owner_principal {
                owner_count += 1;
            }
        } else if free_idx.is_none() {
            free_idx = Some(idx);
        }
    }

    if owner_count >= MAX_SESSIONS_PER_OWNER {
        return (0, server_hello);
    }
    let Some(idx) = free_idx else {
        return (0, server_hello);
    };

    let session = &mut pool[idx];
    let mut client_public = [0u8; 32];
    client_public.copy_from_slice(&client_hello[35..67]);

    if !fill_random(&mut session.server_random) {
        wipe_bytes(&mut session.server_random);
        return (0, server_hello);
    }
    let (mut private_key, public_key) = match generate_x25519_keypair() {
        Some(kp) => kp,
        None => {
            wipe_bytes(&mut session.server_random);
            return (0, server_hello);
        }
    };

    let shared = match x25519_dh(&private_key, &client_public) {
        Some(s) => s,
        None => {
            wipe_bytes(&mut private_key);
            wipe_bytes(&mut session.server_random);
            return (0, server_hello);
        }
    };
    wipe_bytes(&mut private_key);

    session.client_random.copy_from_slice(&client_hello[3..35]);
    session.shared_secret = shared;
    session.cipher_suite = CipherSuite::XChaCha20Poly1305 as u16;
    derive_traffic_keys(session);

    server_hello[0] = 2; // ServerHello
    server_hello[1..3].copy_from_slice(&(CipherSuite::XChaCha20Poly1305 as u16).to_le_bytes());
    server_hello[3..35].copy_from_slice(&session.server_random);
    server_hello[35..67].copy_from_slice(&public_key);

    let gen = next_generation(session.generation);
    session.generation = gen;
    session.state = TlsState::Verified as u8;
    session.owner_principal = owner_principal;
    session.peer_pid = peer_pid;
    session.flags = TLS_ROLE_SERVER;
    session.send_counter.store(1, Ordering::Release);
    session.recv_counter.store(0, Ordering::Release);
    session.last_activity_tsc.store(now, Ordering::Release);

    ACTIVE_SESSION_COUNT.fetch_add(1, Ordering::AcqRel);
    (encode_handle(idx, gen), server_hello)
}

/// Encrypts an `ExoIPC-KX` application record using a deterministic sequence-bound 192-bit nonce
/// (`write_iv[12] || seq[8] || dir_tag[4]`) and AAD binding `(ContentType, suite, seq)`.
///
/// Output layout: `nonce[24] || ciphertext[data.len()] || tag[16]`.
/// Returns `Some(total_len)` on success, or `None` on invalid session, wrong owner, or overflow.
pub fn tls_encrypt_record(
    session_handle: u32,
    caller_principal: u64,
    data: &[u8],
    output: &mut [u8],
) -> Option<usize> {
    let total_needed = NONCE_SIZE.checked_add(data.len())?.checked_add(TAG_SIZE)?;
    if output.len() < total_needed {
        return None;
    }

    let (idx, expected_gen) = decode_handle(session_handle)?;
    let now = read_tsc();

    let (mut key, iv, dir_tag, seq, suite) = {
        let mut pool = SESSION_POOL.lock();
        let session = &mut pool[idx];

        if !session.is_active()
            || session.generation != expected_gen
            || session.owner_principal != caller_principal
        {
            return None;
        }
        let last = session.last_activity_tsc.load(Ordering::Acquire);
        if now.wrapping_sub(last) > SESSION_TIMEOUT_TSC {
            session.close_and_reset();
            dec_active_sessions(1);
            return None;
        }

        let seq = session
            .send_counter
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                if cur == 0 || cur == u64::MAX {
                    None
                } else {
                    Some(cur + 1)
                }
            })
            .ok()?;

        session.last_activity_tsc.store(now, Ordering::Release);
        let is_server = (session.flags & TLS_ROLE_SERVER) != 0;
        let key = if is_server {
            session.server_write_key
        } else {
            session.client_write_key
        };
        let iv = if is_server {
            session.server_write_iv
        } else {
            session.client_write_iv
        };
        let dir_tag = if is_server {
            EXOIPC_KX_DIR_S2C
        } else {
            EXOIPC_KX_DIR_C2S
        };
        (key, iv, dir_tag, seq, session.cipher_suite)
    };

    let nonce = build_record_nonce(&iv, seq, dir_tag);
    let aad = build_record_aad(ContentType::ApplicationData, suite, seq);
    let sealed = xchacha20::xchacha20_seal_with_nonce(
        &key,
        &nonce,
        data,
        &aad,
        &mut output[NONCE_SIZE..total_needed],
    );
    wipe_bytes(&mut key);

    let sealed_len = sealed?;
    if sealed_len != data.len() + TAG_SIZE {
        wipe_bytes(&mut output[..total_needed]);
        return None;
    }
    output[..NONCE_SIZE].copy_from_slice(&nonce);
    Some(total_needed)
}

/// Decrypts and authenticates an `ExoIPC-KX` application record, enforcing peer IV/direction
/// binding, AAD verification, and strict monotonic `recv_counter` anti-replay protection.
///
/// Returns `Some(plaintext_len)` (including `Some(0)` for authenticated empty records) on success.
pub fn tls_decrypt_record(
    session_handle: u32,
    caller_principal: u64,
    input: &[u8],
    plaintext: &mut [u8],
) -> Option<usize> {
    if input.len() < NONCE_SIZE + TAG_SIZE {
        return None;
    }
    let pt_len = input.len() - NONCE_SIZE - TAG_SIZE;
    if plaintext.len() < pt_len {
        return None;
    }

    let (idx, expected_gen) = decode_handle(session_handle)?;
    let now = read_tsc();

    let mut nonce = [0u8; NONCE_SIZE];
    nonce.copy_from_slice(&input[..NONCE_SIZE]);
    let seq = u64::from_le_bytes([
        nonce[12], nonce[13], nonce[14], nonce[15], nonce[16], nonce[17], nonce[18], nonce[19],
    ]);
    let dir_tag = u32::from_le_bytes([nonce[20], nonce[21], nonce[22], nonce[23]]);

    if seq == 0 {
        return None;
    }

    let (mut key, suite) = {
        let mut pool = SESSION_POOL.lock();
        let session = &mut pool[idx];

        if !session.is_active()
            || session.generation != expected_gen
            || session.owner_principal != caller_principal
        {
            return None;
        }
        let last = session.last_activity_tsc.load(Ordering::Acquire);
        if now.wrapping_sub(last) > SESSION_TIMEOUT_TSC {
            session.close_and_reset();
            dec_active_sessions(1);
            return None;
        }

        let is_server = (session.flags & TLS_ROLE_SERVER) != 0;
        let expected_iv = if is_server {
            &session.client_write_iv
        } else {
            &session.server_write_iv
        };
        let expected_dir = if is_server {
            EXOIPC_KX_DIR_C2S
        } else {
            EXOIPC_KX_DIR_S2C
        };

        // Constant-time IV check + direction binding + strict anti-replay check.
        let mut iv_diff = 0u8;
        for i in 0..IV_SIZE {
            iv_diff |= nonce[i] ^ expected_iv[i];
        }
        if iv_diff != 0 || dir_tag != expected_dir {
            return None;
        }
        if seq <= session.recv_counter.load(Ordering::Acquire) {
            return None;
        }

        let key = if is_server {
            session.client_write_key
        } else {
            session.server_write_key
        };
        (key, session.cipher_suite)
    };

    let aad = build_record_aad(ContentType::ApplicationData, suite, seq);
    let opened = xchacha20::xchacha20_open(&key, &nonce, &input[NONCE_SIZE..], &aad, plaintext);
    wipe_bytes(&mut key);

    let opened_len = opened?;

    // Commit anti-replay watermark ONLY after Poly1305 authentication passes.
    let committed = {
        let pool = SESSION_POOL.lock();
        let session = &pool[idx];
        if !session.is_active()
            || session.generation != expected_gen
            || session.owner_principal != caller_principal
        {
            false
        } else {
            let ok = session
                .recv_counter
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    if seq > cur {
                        Some(seq)
                    } else {
                        None
                    }
                })
                .is_ok();
            if ok {
                session.last_activity_tsc.store(now, Ordering::Release);
            }
            ok
        }
    };

    if !committed {
        wipe_bytes(&mut plaintext[..opened_len]);
        return None;
    }

    Some(opened_len)
}

/// Securely closes an `ExoIPC-KX` session owned strictly by `caller_principal`.
pub fn tls_close(session_handle: u32, caller_principal: u64) -> bool {
    let Some((idx, expected_gen)) = decode_handle(session_handle) else {
        return false;
    };

    let mut pool = SESSION_POOL.lock();
    let session = &mut pool[idx];

    if session.state == TlsState::Closed as u8
        || session.generation != expected_gen
        || session.owner_principal != caller_principal
    {
        return false;
    }

    session.close_and_reset();
    dec_active_sessions(1);
    true
}

/// Closes and shreds all active/pending `ExoIPC-KX` sessions during `PHOENIX_WAKE_ENTROPY`.
pub fn close_all_pre_phoenix() -> u32 {
    close_owners(&|_| true)
}

/// Closes and shreds the sessions of these owners.
pub fn close_owners(is_theirs: &dyn Fn(u64) -> bool) -> u32 {
    let mut closed = 0u32;
    let mut pool = SESSION_POOL.lock();
    for session in pool.iter_mut() {
        if session.state != TlsState::Closed as u8 && is_theirs(session.owner_principal) {
            session.close_and_reset();
            closed += 1;
        }
    }
    dec_active_sessions(closed);
    closed
}

/// Verifies a peer certificate via the internal PKI.
pub fn tls_verify_certificate(cert: &crate::pki::Certificate) -> bool {
    crate::pki::pki_init();
    crate::pki::verify_certificate(cert)
}

/// Returns the number of currently active/pending sessions.
pub fn active_session_count() -> u32 {
    ACTIVE_SESSION_COUNT.load(Ordering::Acquire)
}

/// Returns the state of a session matching `session_handle` (generation-checked).
pub fn session_state(session_handle: u32) -> Option<TlsState> {
    let (idx, expected_gen) = decode_handle(session_handle)?;
    let pool = SESSION_POOL.lock();
    let session = &pool[idx];
    if session.generation != expected_gen {
        return None;
    }
    TlsState::from_u8(session.state)
}

/// Reaps sessions idle for more than `SESSION_TIMEOUT_TSC` (~60s at 3 GHz).
pub fn cleanup_expired_sessions() -> u32 {
    let now = read_tsc();
    let mut pool = SESSION_POOL.lock();
    reap_expired_locked(&mut pool, now)
}

/// Initializes or resets the `ExoIPC-KX` session table.
pub fn tls_init() {
    let mut pool = SESSION_POOL.lock();
    for session in pool.iter_mut() {
        session.close_and_reset();
        session.generation = 0;
    }
    ACTIVE_SESSION_COUNT.store(0, Ordering::Release);
}
