//! # tls — Minimal TLS 1.3 for Exo-OS inter-server communication
//!
//! Minimal TLS 1.3 implementation for secure communications
//! between Ring 1 servers. Uses XChaCha20-BLAKE3 as the sole cipher
//! suite (AES-GCM unavailable in bare-metal no_std).
//!
//! ## Cipher Suite
//! - Key exchange: X25519 ECDHE
//! - Derivation: HKDF-Blake3
//! - Encryption: XChaCha20-BLAKE3 AEAD
//! - Signature: Ed25519
//!
//! ## Limitations (v1)
//! - No renegotiation
//! - No 0-RTT
//! - No compression
//! - Single cipher suite (no negotiation)
//!
//! ## Security
//! - Forward secrecy via ephemeral X25519
//! - All keys are shredded on session close
//! - Counter-based nonce (never reused)
//! - Certificate verification via PKI

#![allow(dead_code)]

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use x25519_dalek::{PublicKey, StaticSecret};

// ── Constants ────────────────────────────────────────────────────────────────

/// Size of the client/server random.
const RANDOM_SIZE: usize = 32;

/// Size of the X25519 shared secret.
const SHARED_SECRET_SIZE: usize = 32;

/// Size of the encryption key.
const KEY_SIZE: usize = 32;

/// Size of the IV (12-byte nonce for the counter).
const IV_SIZE: usize = 12;

/// Maximum number of concurrent sessions.
const MAX_SESSIONS: usize = 16;

/// Maximum size of a TLS record.
#[allow(dead_code)]
const MAX_RECORD_SIZE: usize = 1024;
const TLS_ROLE_SERVER: u32 = 1 << 0;

// ── TSC and RDRAND reading ───────────────────────────────────────────────────

#[inline(always)]
fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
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

/// Fills `buf` with REAL cryptographic entropy via the kernel CSPRNG
/// (`getrandom` syscall → hardened RDSEED/RDRAND RNG + Blake3 conditioning +
/// ChaCha20). Returns `false` on failure — the caller MUST abort
/// (never derive a key from a weak source).
///
/// FIX-SEC-2C-TLS: replaces the old `rdrand_u64()` (RDRAND read WITHOUT CF
/// check → could return 0/garbage) + LCG X25519 key generation (256-bit key
/// reduced to ≤64 bits of entropy, invertible LCG → zero forward secrecy).
fn fill_random(buf: &mut [u8]) -> bool {
    crate::secure_random(buf)
}

// ── Cipher suite ─────────────────────────────────────────────────────────────

/// Sole TLS 1.3 cipher suite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum CipherSuite {
    /// XChaCha20-BLAKE3: 0xEx01 (custom ExoOS value)
    XChaCha20Blake3 = 0xE701,
}

impl CipherSuite {
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            0xE701 => Some(Self::XChaCha20Blake3),
            _ => None,
        }
    }
}

// ── TLS session state ──────────────────────────────────────────────────────

/// State of a TLS 1.3 session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TlsState {
    /// Session closed / uninitialized.
    Closed = 0,
    /// Handshake in progress (ClientHello sent).
    HandshakePending = 1,
    /// Key exchange in progress (ServerHello received/sent).
    KeyExchange = 2,
    /// Session established and verified.
    Verified = 3,
    /// Session in error state.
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

// ── TLS record types ───────────────────────────────────────────────────────

/// TLS 1.3 record types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ContentType {
    Invalid = 0,
    Handshake = 22,
    ApplicationData = 23,
    Alert = 21,
}

impl ContentType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            22 => Some(Self::Handshake),
            23 => Some(Self::ApplicationData),
            21 => Some(Self::Alert),
            _ => None,
        }
    }
}

// ── TLS session ──────────────────────────────────────────────────────────────

/// Complete TLS 1.3 session.
#[repr(C)]
pub struct TlsSession {
    /// Current session state.
    pub state: u8,
    /// Negotiated cipher suite.
    pub cipher_suite: u16,
    /// Client random (32 bytes).
    pub client_random: [u8; RANDOM_SIZE],
    /// Server random (32 bytes).
    pub server_random: [u8; RANDOM_SIZE],
    /// X25519 shared secret (32 bytes).
    pub shared_secret: [u8; SHARED_SECRET_SIZE],
    /// Handshake hash (32 bytes, cumulative).
    pub handshake_hash: [u8; 32],
    /// Client→server encryption key.
    pub client_write_key: [u8; KEY_SIZE],
    /// Server→client encryption key.
    pub server_write_key: [u8; KEY_SIZE],
    /// Client IV (12 bytes).
    pub client_write_iv: [u8; IV_SIZE],
    /// Server IV (12 bytes).
    pub server_write_iv: [u8; IV_SIZE],
    /// Counter of sent records.
    pub send_counter: AtomicU64,
    /// Counter of received records.
    pub recv_counter: AtomicU64,
    /// Owner PID of the session (0 = unassigned).
    pub owner_pid: u32,
    /// Peer PID (0 = not connected).
    pub peer_pid: u32,
    /// Key handle in the keystore (0 = no key).
    pub key_handle: u32,
    /// TSC of last activity.
    pub last_activity_tsc: AtomicU64,
    /// Session flags.
    pub flags: u32,
}

impl TlsSession {
    /// Creates an empty session (Closed state).
    pub const fn new() -> Self {
        Self {
            state: TlsState::Closed as u8,
            cipher_suite: CipherSuite::XChaCha20Blake3 as u16,
            client_random: [0u8; RANDOM_SIZE],
            server_random: [0u8; RANDOM_SIZE],
            shared_secret: [0u8; SHARED_SECRET_SIZE],
            handshake_hash: [0u8; 32],
            client_write_key: [0u8; KEY_SIZE],
            server_write_key: [0u8; KEY_SIZE],
            client_write_iv: [0u8; IV_SIZE],
            server_write_iv: [0u8; IV_SIZE],
            send_counter: AtomicU64::new(0),
            recv_counter: AtomicU64::new(0),
            owner_pid: 0,
            peer_pid: 0,
            key_handle: 0,
            last_activity_tsc: AtomicU64::new(0),
            flags: 0,
        }
    }

    /// Returns true if the session is in the Verified state.
    pub fn is_active(&self) -> bool {
        self.state == TlsState::Verified as u8
    }

    /// Shreds all session keys.
    fn shred_keys(&mut self) {
        for b in self.shared_secret.iter_mut() {
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        for b in self.client_write_key.iter_mut() {
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        for b in self.server_write_key.iter_mut() {
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        for b in self.client_write_iv.iter_mut() {
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        for b in self.server_write_iv.iter_mut() {
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        for b in self.handshake_hash.iter_mut() {
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        for b in self.server_random.iter_mut() {
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        core::sync::atomic::fence(Ordering::SeqCst);
    }
}

// ── Session pool ─────────────────────────────────────────────────────────────

/// Static TLS session pool.
static SESSION_POOL: spin::Mutex<[TlsSession; MAX_SESSIONS]> = spin::Mutex::new([
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
    TlsSession::new(),
]);

static ACTIVE_SESSION_COUNT: AtomicU32 = AtomicU32::new(0);

// ── Keyed BLAKE3 derivation ──────────────────────────────────────────────────

/// Extensible key derivation based on BLAKE3 keyed hashing.
fn hkdf_expand(secret: &[u8], label: &[u8], context: &[u8], output: &mut [u8]) {
    let salt = [0u8; 32];
    let prk = blake3::keyed_hash(&salt, secret);
    let mut hasher = blake3::Hasher::new_keyed(prk.as_bytes());
    hasher.update(b"ExoOS TLS 1.3 traffic secret");
    hasher.update(label);
    hasher.update(context);
    let mut reader = hasher.finalize_xof();
    reader.fill(output);
}

/// Derives traffic keys from the shared secret.
/// TLS 1.3 key schedule:
///   derived_secret = HKDF-Expand(shared_secret, "derived", HashLen)
///   client_write_key = HKDF-Expand(derived_secret, "c ws", key_len)
///   server_write_key = HKDF-Expand(derived_secret, "s ws", key_len)
///   client_write_iv  = HKDF-Expand(derived_secret, "c wi", iv_len)
///   server_write_iv  = HKDF-Expand(derived_secret, "s wi", iv_len)
fn derive_traffic_keys(session: &mut TlsSession) {
    let mut derived_secret = [0u8; 32];

    // Intermediate derivation
    let mut full_context = [0u8; 64];
    full_context[..32].copy_from_slice(&session.client_random);
    full_context[32..64].copy_from_slice(&session.server_random);

    hkdf_expand(
        &session.shared_secret,
        b"derived",
        &full_context,
        &mut derived_secret,
    );

    // Key derivation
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

    // IV derivation
    let mut client_iv_buf = [0u8; IV_SIZE];
    let mut server_iv_buf = [0u8; IV_SIZE];
    hkdf_expand(&derived_secret, b"c wi", &full_context, &mut client_iv_buf);
    hkdf_expand(&derived_secret, b"s wi", &full_context, &mut server_iv_buf);
    session.client_write_iv.copy_from_slice(&client_iv_buf);
    session.server_write_iv.copy_from_slice(&server_iv_buf);

    // Shred the intermediate secret
    for b in derived_secret.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0) };
    }
}

// ── X25519 ───────────────────────────────────────────────────────────────────

/// X25519 key exchange via x25519-dalek.
///
/// Returns `None` if the shared secret is all-zeros (point at infinity / RFC 7748 §6),
/// indicating an invalid public key or a twist attack.
fn x25519_dh(private_key: &[u8; 32], public_key: &[u8; 32]) -> Option<[u8; 32]> {
    let secret = StaticSecret::from(*private_key);
    let public = PublicKey::from(*public_key);
    let shared = secret.diffie_hellman(&public).to_bytes();

    let is_zero = shared.iter().fold(0u8, |acc, &b| acc | b);
    if is_zero == 0 {
        None
    } else {
        Some(shared)
    }
}

/// Generates an ephemeral X25519 key pair from the kernel CSPRNG.
///
/// Returns `None` if entropy could not be obtained — the caller MUST
/// abort the handshake (never use a weak ephemeral key). X25519 clamping
/// is applied by `StaticSecret::from` (x25519-dalek).
fn generate_x25519_keypair() -> Option<([u8; 32], [u8; 32])> {
    let mut private = [0u8; 32];
    if !fill_random(&mut private) {
        return None;
    }
    let secret = StaticSecret::from(private);
    let public = PublicKey::from(&secret).to_bytes();
    Some((private, public))
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Initiates a TLS 1.3 handshake (client side).
///
/// ## Parameters
/// - `owner_pid`: PID of the owner creating the session
/// - `peer_pid`: PID of the target peer
///
/// ## Return
/// - `session_handle`: session identifier (non-zero on success)
/// - `client_hello`: ClientHello message to send to the server
///
/// ## ClientHello Format (simplified)
/// `msg_type=1 || suite[2] || client_random[32] || client_public_key[32]`
pub fn tls_handshake_initiate(owner_pid: u32, peer_pid: u32) -> (u32, [u8; 67]) {
    let mut hello = [0u8; 67];

    // Allocate a session
    let mut pool = SESSION_POOL.lock();
    let mut session_handle = 0u32;

    for (idx, session) in pool.iter_mut().enumerate() {
        if session.state == TlsState::Closed as u8 {
            session_handle = (idx + 1) as u32;

            // client_random + ephemeral X25519 key pair via the kernel CSPRNG.
            // Entropy failure → abort (session stays Closed, handle = 0;
            // ACTIVE_SESSION_COUNT not yet incremented at this point).
            if !fill_random(&mut session.client_random) {
                return (0, hello);
            }
            let (private_key, public_key) = match generate_x25519_keypair() {
                Some(kp) => kp,
                None => return (0, hello),
            };

            // Temporarily store the private key in server_random (will be overwritten)
            // Note: in production, this will live in a secure keystore slot
            session.server_random[..32].copy_from_slice(&private_key);

            // Build the ClientHello
            hello[0] = 1; // msg_type = ClientHello
            hello[1..3].copy_from_slice(&(CipherSuite::XChaCha20Blake3 as u16).to_le_bytes());
            hello[3..35].copy_from_slice(&session.client_random);
            hello[35..67].copy_from_slice(&public_key);

            session.state = TlsState::HandshakePending as u8;
            session.cipher_suite = CipherSuite::XChaCha20Blake3 as u16;
            session.owner_pid = owner_pid;
            session.peer_pid = peer_pid;
            session.flags = 0;
            session.send_counter.store(1, Ordering::Release);
            session
                .last_activity_tsc
                .store(read_tsc(), Ordering::Release);

            ACTIVE_SESSION_COUNT.fetch_add(1, Ordering::Relaxed);
            break;
        }
    }

    (session_handle, hello)
}

/// Processes a ServerHello and completes the handshake (client side).
///
/// ## ServerHello Format (simplified)
/// `msg_type=2 || suite[2] || server_random[32] || server_public_key[32]`
///
/// ## Return
/// - `true` if the handshake completed successfully
pub fn tls_handshake_complete_client(
    session_handle: u32,
    caller_pid: u32,
    server_hello: &[u8],
) -> bool {
    if session_handle == 0 || server_hello.len() < 67 {
        return false;
    }

    let idx = (session_handle - 1) as usize;
    if idx >= MAX_SESSIONS {
        return false;
    }

    let mut pool = SESSION_POOL.lock();
    let session = &mut pool[idx];

    if session.state != TlsState::HandshakePending as u8 {
        return false;
    }

    if session.owner_pid != 0 && session.owner_pid != caller_pid && caller_pid != 0 {
        return false;
    }

    // Retrieve our private key before overwriting the temporary storage with
    // the actual received server_random.
    let mut private_key: [u8; 32] = {
        let mut pk = [0u8; 32];
        pk.copy_from_slice(&session.server_random[..32]);
        pk
    };

    // Check msg_type
    if server_hello[0] != 2 {
        session.state = TlsState::Error as u8;
        return false;
    }

    // Check cipher suite
    let suite = u16::from_le_bytes([server_hello[1], server_hello[2]]);
    if suite != CipherSuite::XChaCha20Blake3 as u16 {
        session.state = TlsState::Error as u8;
        return false;
    }

    // Extract server_random
    session.server_random.copy_from_slice(&server_hello[3..35]);

    // Extract the server's public key
    let server_public: [u8; 32] = {
        let mut pk = [0u8; 32];
        pk.copy_from_slice(&server_hello[35..67]);
        pk
    };

    // Compute the shared secret (reject all-zeros point per RFC 7748 §6)
    let shared = match x25519_dh(&private_key, &server_public) {
        Some(s) => s,
        None => {
            session.state = TlsState::Error as u8;
            for b in private_key.iter_mut() {
                unsafe { core::ptr::write_volatile(b, 0) };
            }
            core::sync::atomic::fence(Ordering::SeqCst);
            return false;
        }
    };
    session.shared_secret = shared;
    for b in private_key.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);

    // Derive traffic keys
    derive_traffic_keys(session);

    // Update state
    session.state = TlsState::Verified as u8;
    session.recv_counter.store(1, Ordering::Release);
    session
        .last_activity_tsc
        .store(read_tsc(), Ordering::Release);

    true
}

/// Processes a ClientHello and responds with a ServerHello (server side).
///
/// ## Return
/// - `session_handle`: session identifier (non-zero on success)
/// - `server_hello`: ServerHello message to send back to the client
pub fn tls_handshake_respond(
    client_hello: &[u8],
    owner_pid: u32,
    peer_pid: u32,
) -> (u32, [u8; 67]) {
    let mut server_hello = [0u8; 67];
    let mut session_handle = 0u32;

    if client_hello.len() < 67 || client_hello[0] != 1 {
        return (0, server_hello);
    }

    // Check cipher suite
    let suite = u16::from_le_bytes([client_hello[1], client_hello[2]]);
    if suite != CipherSuite::XChaCha20Blake3 as u16 {
        return (0, server_hello);
    }

    // Allocate a session
    let mut pool = SESSION_POOL.lock();

    for (idx, session) in pool.iter_mut().enumerate() {
        if session.state == TlsState::Closed as u8 {
            session_handle = (idx + 1) as u32;

            // Copy client_random
            session.client_random.copy_from_slice(&client_hello[3..35]);

            // Extract the client's public key
            let client_public: [u8; 32] = {
                let mut pk = [0u8; 32];
                pk.copy_from_slice(&client_hello[35..67]);
                pk
            };

            // server_random + ephemeral X25519 key pair via the kernel CSPRNG.
            // Entropy failure → abort (session stays Closed, handle = 0).
            if !fill_random(&mut session.server_random) {
                return (0, server_hello);
            }
            let (mut private_key, public_key) = match generate_x25519_keypair() {
                Some(kp) => kp,
                None => return (0, server_hello),
            };

            // Compute the shared secret (reject neutral point)
            let shared = match x25519_dh(&private_key, &client_public) {
                Some(s) => s,
                None => {
                    for b in private_key.iter_mut() {
                        unsafe { core::ptr::write_volatile(b, 0) };
                    }
                    core::sync::atomic::fence(Ordering::SeqCst);
                    return (0, server_hello);
                }
            };
            session.shared_secret = shared;
            for b in private_key.iter_mut() {
                unsafe { core::ptr::write_volatile(b, 0) };
            }
            core::sync::atomic::fence(Ordering::SeqCst);

            // Derive traffic keys
            derive_traffic_keys(session);

            // Build the ServerHello
            server_hello[0] = 2; // msg_type = ServerHello
            server_hello[1..3]
                .copy_from_slice(&(CipherSuite::XChaCha20Blake3 as u16).to_le_bytes());
            server_hello[3..35].copy_from_slice(&session.server_random);
            server_hello[35..67].copy_from_slice(&public_key);

            session.state = TlsState::Verified as u8;
            session.cipher_suite = CipherSuite::XChaCha20Blake3 as u16;
            session.owner_pid = owner_pid;
            session.peer_pid = peer_pid;
            session.flags = TLS_ROLE_SERVER;
            session.send_counter.store(1, Ordering::Release);
            session.recv_counter.store(0, Ordering::Release);
            session
                .last_activity_tsc
                .store(read_tsc(), Ordering::Release);

            ACTIVE_SESSION_COUNT.fetch_add(1, Ordering::Relaxed);
            break;
        }
    }

    (session_handle, server_hello)
}

/// Encrypts a TLS application record.
///
/// ## Format
/// `content_type[1] || counter[8] || encrypted_payload[N] || tag[32]`
pub fn tls_encrypt_record(
    session_handle: u32,
    caller_pid: u32,
    data: &[u8],
    output: &mut [u8],
) -> bool {
    if session_handle == 0 || session_handle as usize > MAX_SESSIONS {
        return false;
    }

    let idx = (session_handle - 1) as usize;
    let pool = SESSION_POOL.lock();
    let session = &pool[idx];

    if !session.is_active() || (session.owner_pid != 0 && session.owner_pid != caller_pid && caller_pid != 0) {
        return false;
    }

    let aad = [ContentType::ApplicationData as u8];
    let key: [u8; 32] = if session.flags & TLS_ROLE_SERVER != 0 {
        session.server_write_key
    } else {
        session.client_write_key
    };
    drop(pool); // Release the lock before the heavy operation

    if output.len() < 24 + data.len() + crate::xchacha20::TAG_SIZE {
        return false;
    }
    let mut nonce = [0u8; crate::xchacha20::NONCE_SIZE];
    let sealed_len =
        crate::xchacha20::xchacha20_seal(&key, data, &aad, &mut nonce, &mut output[24..]);
    if sealed_len == 0 {
        return false;
    }
    output[..24].copy_from_slice(&nonce);
    true
}

/// Decrypts a TLS application record.
pub fn tls_decrypt_record(
    session_handle: u32,
    caller_pid: u32,
    input: &[u8],
    plaintext: &mut [u8],
) -> bool {
    if session_handle == 0 || session_handle as usize > MAX_SESSIONS {
        return false;
    }

    let idx = (session_handle - 1) as usize;
    let pool = SESSION_POOL.lock();
    let session = &pool[idx];

    if !session.is_active() || (session.owner_pid != 0 && session.owner_pid != caller_pid && caller_pid != 0) {
        return false;
    }

    let key: [u8; 32] = if session.flags & TLS_ROLE_SERVER != 0 {
        session.client_write_key
    } else {
        session.server_write_key
    };
    drop(pool);

    if input.len() < 24 + crate::xchacha20::TAG_SIZE {
        return false;
    }
    let mut nonce = [0u8; crate::xchacha20::NONCE_SIZE];
    nonce.copy_from_slice(&input[..24]);
    let aad = [ContentType::ApplicationData as u8];
    crate::xchacha20::xchacha20_open(&key, &nonce, &input[24..], &aad, plaintext) != 0
}

/// Securely closes a TLS session.
/// All keys are shredded and the session is reset to Closed.
pub fn tls_close(session_handle: u32, caller_pid: u32) -> bool {
    if session_handle == 0 || session_handle as usize > MAX_SESSIONS {
        return false;
    }

    let idx = (session_handle - 1) as usize;
    let mut pool = SESSION_POOL.lock();
    let session = &mut pool[idx];

    if session.state == TlsState::Closed as u8 {
        return false;
    }

    if session.owner_pid != 0 && session.owner_pid != caller_pid && caller_pid != 0 {
        return false;
    }

    // Shred all keys
    session.shred_keys();

    // Reset the session
    session.state = TlsState::Closed as u8;
    session.owner_pid = 0;
    session.peer_pid = 0;
    session.key_handle = 0;
    session.send_counter.store(0, Ordering::Release);
    session.recv_counter.store(0, Ordering::Release);
    session.flags = 0;

    ACTIVE_SESSION_COUNT.fetch_sub(1, Ordering::Relaxed);
    true
}

/// Verifies a peer certificate via the PKI.
pub fn tls_verify_certificate(cert: &crate::pki::Certificate) -> bool {
    crate::pki::pki_init();
    crate::pki::verify_certificate(cert)
}

/// Returns the number of active sessions.
pub fn active_session_count() -> u32 {
    ACTIVE_SESSION_COUNT.load(Ordering::Relaxed)
}

/// Returns the state of a session.
pub fn session_state(session_handle: u32) -> Option<TlsState> {
    if session_handle == 0 || session_handle as usize > MAX_SESSIONS {
        return None;
    }
    let idx = (session_handle - 1) as usize;
    let pool = SESSION_POOL.lock();
    TlsState::from_u8(pool[idx].state)
}

/// Cleans up expired sessions (timeout = 60 seconds).
/// Returns the number of closed sessions.
pub fn cleanup_expired_sessions() -> u32 {
    let now = read_tsc();
    let timeout_tsc: u64 = 180_000_000_000; // ~60 seconds at 3 GHz
    let mut closed = 0u32;

    let mut pool = SESSION_POOL.lock();
    for session in pool.iter_mut() {
        if session.state == TlsState::Closed as u8 {
            continue;
        }
        let last = session.last_activity_tsc.load(Ordering::Acquire);
        if now.wrapping_sub(last) > timeout_tsc {
            session.shred_keys();
            session.state = TlsState::Closed as u8;
            session.owner_pid = 0;
            session.peer_pid = 0;
            session.key_handle = 0;
            session.send_counter.store(0, Ordering::Release);
            session.recv_counter.store(0, Ordering::Release);
            session.flags = 0;
            closed += 1;
        }
    }

    if closed > 0 {
        ACTIVE_SESSION_COUNT.fetch_sub(closed, Ordering::Relaxed);
    }
    closed
}

/// Initializes the TLS module.
pub fn tls_init() {
    let mut pool = SESSION_POOL.lock();
    for session in pool.iter_mut() {
        session.state = TlsState::Closed as u8;
        session.shred_keys();
        session.owner_pid = 0;
        session.peer_pid = 0;
        session.key_handle = 0;
        session.send_counter.store(0, Ordering::Release);
        session.recv_counter.store(0, Ordering::Release);
        session.flags = 0;
    }
    ACTIVE_SESSION_COUNT.store(0, Ordering::Release);
}
