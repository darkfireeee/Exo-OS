//! # xchacha20 — XChaCha20-Poly1305 AEAD for `crypto_server` (`SRV-04`)
//!
//! Wrapper around the `chacha20poly1305` crate (RustCrypto, IETF-validated).
//!
//! ## Rule SRV-CRYPTO-01
//! No from-scratch cryptographic implementations in Stratum 1 servers.
//! All primitives are delegated to audited RustCrypto crates.
//!
//! ## AEAD Wire Format
//! - `xchacha20_seal`: `nonce[24] || ciphertext[N] || tag[16]` (nonce = `counter[8] || salt[16]`)
//! - `xchacha20_seal_with_nonce`: caller-supplied deterministic session nonce (`ExoIPC-KX`)
//! - `xchacha20_open`: returns `Option<usize>` so valid 0-byte plaintexts (`Some(0)`) are
//!   strictly distinct from authentication failures (`None`).

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    XChaCha20Poly1305,
};

use crate::wire::wipe_bytes;

// ── Constants ────────────────────────────────────────────────────────────────

/// XChaCha20-Poly1305 key size (256 bits).
pub const KEY_SIZE: usize = 32;
/// XChaCha20 nonce size (192 bits).
pub const NONCE_SIZE: usize = 24;
/// Poly1305 authentication tag size (128 bits).
pub const TAG_SIZE: usize = 16;

/// Reserve headroom so `NONCE_COUNTER` can never wrap back to 0 across reseeds.
const NONCE_COUNTER_LIMIT: u64 = u64::MAX - 4_000_000;
const PHOENIX_COUNTER_JUMP: u64 = 1_000_000;

// ── Nonce state ──────────────────────────────────────────────────────────────

/// Monotonic nonce counter (first 8 bytes of `nonce[24]`).
static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// 128-bit per-epoch random nonce salt (bytes `[8..24]` of `nonce[24]`).
static NONCE_SALT_LO: AtomicU64 = AtomicU64::new(0);
static NONCE_SALT_HI: AtomicU64 = AtomicU64::new(0);
static XCHACHA_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Reads 16 random bytes via `crate::secure_random` (kernel `SYS_GETRANDOM` on bare-metal).
///
/// If the kernel CSPRNG transiently fails, degrades explicitly to BLAKE3-conditioned
/// TSC-jitter + stack-address mixing for the **nonce salt only** (intra-epoch uniqueness
/// remains strictly enforced by monotonic `NONCE_COUNTER`, and no key is derived from this salt).
fn generate_nonce_salt() -> [u8; 16] {
    let mut salt = [0u8; 16];
    if crate::secure_random(&mut salt) {
        return salt;
    }

    let mut jitter = [0u8; 72];
    for i in 0..8 {
        let lo: u32;
        let hi: u32;
        // SAFETY: `rdtsc` and `pause` are unprivileged read-only x86_64 instructions with no memory side effects.
        unsafe {
            core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nostack, nomem));
            core::arch::asm!("pause", options(nostack, nomem));
        }
        let tsc = ((hi as u64) << 32) | lo as u64;
        jitter[i * 8..(i + 1) * 8].copy_from_slice(&tsc.to_le_bytes());
    }
    let stack_addr = (&jitter as *const [u8; 72] as usize) as u64;
    jitter[64..72].copy_from_slice(&stack_addr.to_le_bytes());

    let conditioned = blake3::derive_key("Exo-OS SRV-04 nonce-salt-degraded v2", &jitter);
    salt.copy_from_slice(&conditioned[..16]);
    salt
}

/// Initializes the XChaCha20-Poly1305 nonce salt (called once from `_start()`, and lazily guarded).
pub fn xchacha20_init() {
    let salt = generate_nonce_salt();
    let salt_lo = u64::from_le_bytes([
        salt[0], salt[1], salt[2], salt[3], salt[4], salt[5], salt[6], salt[7],
    ]);
    let salt_hi = u64::from_le_bytes([
        salt[8], salt[9], salt[10], salt[11], salt[12], salt[13], salt[14], salt[15],
    ]);
    NONCE_SALT_LO.store(salt_lo, Ordering::Release);
    NONCE_SALT_HI.store(salt_hi, Ordering::Release);
    XCHACHA_INITIALIZED.store(true, Ordering::Release);
}

#[inline]
fn ensure_initialized() {
    if !XCHACHA_INITIALIZED.load(Ordering::Acquire) {
        xchacha20_init();
    }
}

/// Post-ExoPhoenix reseed: mixes fresh kernel CSPRNG bytes, `entropy`, `timestamp`,
/// prior salt, and monotonic counter through BLAKE3 key derivation, and advances
/// `NONCE_COUNTER` past any pre-Phoenix counter window.
pub fn xchacha20_reseed_with_timestamp(entropy: u64, timestamp: u64) {
    ensure_initialized();

    let counter = NONCE_COUNTER
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            Some(cur.saturating_add(PHOENIX_COUNTER_JUMP).min(NONCE_COUNTER_LIMIT))
        })
        .unwrap_or(NONCE_COUNTER_LIMIT);
    let old_lo = NONCE_SALT_LO.load(Ordering::Acquire);
    let old_hi = NONCE_SALT_HI.load(Ordering::Acquire);
    let fresh = generate_nonce_salt();

    let mut material = [0u8; 56];
    material[0..8].copy_from_slice(&old_lo.to_le_bytes());
    material[8..16].copy_from_slice(&old_hi.to_le_bytes());
    material[16..24].copy_from_slice(&entropy.to_le_bytes());
    material[24..32].copy_from_slice(&timestamp.to_le_bytes());
    material[32..40].copy_from_slice(&counter.to_le_bytes());
    material[40..56].copy_from_slice(&fresh);

    let mut derived = blake3::derive_key("Exo-OS SRV-04 nonce-salt-reseed v2", &material);
    wipe_bytes(&mut material);

    let new_lo = u64::from_le_bytes([
        derived[0], derived[1], derived[2], derived[3], derived[4], derived[5], derived[6],
        derived[7],
    ]);
    let new_hi = u64::from_le_bytes([
        derived[8], derived[9], derived[10], derived[11], derived[12], derived[13], derived[14],
        derived[15],
    ]);
    wipe_bytes(&mut derived);

    NONCE_SALT_LO.store(new_lo, Ordering::Release);
    NONCE_SALT_HI.store(new_hi, Ordering::Release);
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Compatibility wrapper for single-word reseed callers.
pub fn xchacha20_reseed(entropy: u64) {
    xchacha20_reseed_with_timestamp(entropy, 0);
}

/// Builds a fresh unique 192-bit nonce from the monotonic counter and epoch salt.
/// Returns `None` if `NONCE_COUNTER` reached exhaustion headroom (fail-closed).
fn build_nonce() -> Option<[u8; NONCE_SIZE]> {
    ensure_initialized();
    let counter = NONCE_COUNTER
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            if cur >= NONCE_COUNTER_LIMIT {
                None
            } else {
                Some(cur + 1)
            }
        })
        .ok()?;
    let salt_lo = NONCE_SALT_LO.load(Ordering::Acquire);
    let salt_hi = NONCE_SALT_HI.load(Ordering::Acquire);

    let mut nonce = [0u8; NONCE_SIZE];
    nonce[0..8].copy_from_slice(&counter.to_le_bytes());
    nonce[8..16].copy_from_slice(&salt_lo.to_le_bytes());
    nonce[16..24].copy_from_slice(&salt_hi.to_le_bytes());
    Some(nonce)
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Encrypts `plaintext` with an explicit caller-supplied 24-byte `nonce`.
/// Used by `ExoIPC-KX` (`tls.rs`) for deterministic sequence-bound session nonces.
pub fn xchacha20_seal_with_nonce(
    key: &[u8; KEY_SIZE],
    nonce_bytes: &[u8; NONCE_SIZE],
    plaintext: &[u8],
    aad: &[u8],
    out_buf: &mut [u8],
) -> Option<usize> {
    let needed = plaintext.len().checked_add(TAG_SIZE)?;
    if out_buf.len() < needed {
        return None;
    }

    let cipher = XChaCha20Poly1305::new_from_slice(key).ok()?;
    out_buf[..plaintext.len()].copy_from_slice(plaintext);

    let nonce = chacha20poly1305::XNonce::from_slice(nonce_bytes);
    match cipher.encrypt_in_place_detached(nonce, aad, &mut out_buf[..plaintext.len()]) {
        Ok(tag) => {
            out_buf[plaintext.len()..needed].copy_from_slice(tag.as_slice());
            Some(needed)
        }
        Err(_) => {
            wipe_bytes(&mut out_buf[..needed]);
            None
        }
    }
}

/// Encrypts `plaintext` with XChaCha20-Poly1305 using a fresh monotonic 192-bit nonce.
///
/// Returns `plaintext.len() + TAG_SIZE` (`>= 16`) on success, or `0` on error.
pub fn xchacha20_seal(
    key: &[u8; KEY_SIZE],
    plaintext: &[u8],
    aad: &[u8],
    out_nonce: &mut [u8; NONCE_SIZE],
    out_buf: &mut [u8],
) -> usize {
    let Some(nonce_bytes) = build_nonce() else {
        return 0;
    };
    *out_nonce = nonce_bytes;
    xchacha20_seal_with_nonce(key, &nonce_bytes, plaintext, aad, out_buf).unwrap_or(0)
}

/// Decrypts `ciphertext || tag[16]` with XChaCha20-Poly1305.
///
/// Returns `Some(pt_len)` (including `Some(0)` for authenticated empty plaintexts)
/// on success, or `None` on invalid inputs or authentication failure.
pub fn xchacha20_open(
    key: &[u8; KEY_SIZE],
    nonce: &[u8; NONCE_SIZE],
    ciphertext: &[u8],
    aad: &[u8],
    out_buf: &mut [u8],
) -> Option<usize> {
    if ciphertext.len() < TAG_SIZE {
        return None;
    }
    let pt_len = ciphertext.len() - TAG_SIZE;
    if out_buf.len() < pt_len {
        return None;
    }

    let cipher = XChaCha20Poly1305::new_from_slice(key).ok()?;
    out_buf[..pt_len].copy_from_slice(&ciphertext[..pt_len]);

    let tag = chacha20poly1305::Tag::from_slice(&ciphertext[pt_len..]);
    let nonce_obj = chacha20poly1305::XNonce::from_slice(nonce);

    match cipher.decrypt_in_place_detached(nonce_obj, aad, &mut out_buf[..pt_len], tag) {
        Ok(()) => Some(pt_len),
        Err(_) => {
            wipe_bytes(&mut out_buf[..pt_len]);
            None
        }
    }
}
