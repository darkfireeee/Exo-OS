//! # xchacha20 — XChaCha20-Poly1305 AEAD for crypto_server (SRV-04)
//!
//! Wrapper around the `chacha20poly1305` crate (RustCrypto, IETF-validated).
//!
//! ## Rule SRV-CRYPTO-01
//! No from-scratch cryptographic implementations in Ring 1 servers.
//! All primitives are delegated to validated RustCrypto crates.
//!
//! ## AEAD Format: XChaCha20-Poly1305 (RFC 8439 + 192-bit nonce extension)
//! `encrypt(key[32], nonce[24], plaintext, aad) → ciphertext || tag[16]`
//! `decrypt(key[32], nonce[24], ciphertext || tag[16], aad) → plaintext | Err`
//!
//! ## Nonce Management
//! An AtomicU64 counter is incremented on every encryption.
//! The first 8 bytes of nonce[24] come from this counter (LE),
//! the next 8 bytes come from a random salt fixed at init (via SYS_GETRANDOM),
//! and the last 8 bytes are zero.
//! This construction guarantees nonce uniqueness per session.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    XChaCha20Poly1305,
};
use exo_syscall_abi as syscall;

// ── Constants ────────────────────────────────────────────────────────────────

/// XChaCha20-Poly1305 key size (256 bits).
pub const KEY_SIZE: usize = 32;
/// XChaCha20 nonce size (192 bits).
pub const NONCE_SIZE: usize = 24;
/// Poly1305 authentication tag size (128 bits).
pub const TAG_SIZE: usize = 16;

// ── Nonce counter ─────────────────────────────────────────────────────────────

/// Monotonic nonce counter (first 8 bytes of nonce[24]).
/// Each call to `xchacha20_seal` increments it atomically.
static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Salt fixed at init (bytes [8..16] of nonce[24]).
/// Initialized via SYS_GETRANDOM at startup. Zero before init.
static NONCE_SALT_LO: AtomicU64 = AtomicU64::new(0);
static NONCE_SALT_HI: AtomicU64 = AtomicU64::new(0);
static XCHACHA_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Reads 8 random bytes via SYS_GETRANDOM (OS CSPRNG — primary source).
///
/// SECURITY: SYS_GETRANDOM is retried (rare transient failure) BEFORE any
/// fallback degradation. The fallback is NOT a "random source" presented as such
/// (that would be security theater): it is an explicit degraded mixing of
/// multiple spaced TSC reads + stack address, used solely as a **nonce salt**.
/// INTRA-session nonce uniqueness is guaranteed regardless by the monotonic
/// `NONCE_COUNTER` (this salt only adds inter-session uniqueness). No key or
/// secret is derived from this value.
fn getrandom_u64() -> u64 {
    for _ in 0..16 {
        let mut buf = [0u8; 8];
        let ret: i64;
        unsafe {
            core::arch::asm!(
                "syscall",
                in("rax")  syscall::SYS_GETRANDOM,
                in("rdi")  buf.as_mut_ptr() as u64,
                in("rsi")  8u64,
                in("rdx")  0u64,             // flags = 0 (GRND_DEFAULT)
                lateout("rax") ret,
                out("rcx") _, out("r11") _,
                options(nostack),
            );
        }
        if ret == 8 {
            return u64::from_le_bytes(buf);
        }
    }

    // DEGRADED fallback (should never happen): multiple TSC reads spaced by
    // PAUSE (clock jitter) mixed together + stack address.
    let mut acc: u64 = 0;
    let mut probe = [0u8; 8];
    for _ in 0..8 {
        let lo: u32;
        let hi: u32;
        unsafe {
            core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nostack, nomem));
            core::arch::asm!("pause", options(nostack, nomem));
        }
        acc = acc.rotate_left(13) ^ (((hi as u64) << 32) | lo as u64);
    }
    acc ^ ((&mut probe as *mut [u8; 8] as usize) as u64).rotate_left(17)
}

/// Initializes the XChaCha20-Poly1305 subsystem.
/// Must be called once from `_start()`.
pub fn xchacha20_init() {
    // Load the salt from RDRAND via SYS_GETRANDOM
    let salt_lo = getrandom_u64();
    let salt_hi = getrandom_u64();
    NONCE_SALT_LO.store(salt_lo, Ordering::Release);
    NONCE_SALT_HI.store(salt_hi, Ordering::Release);
    XCHACHA_INITIALIZED.store(true, Ordering::Release);
}

/// Post-Phoenix reseed: mixes fresh entropy into the nonce salt without ever
/// reusing an already-exposed counter space.
pub fn xchacha20_reseed(entropy: u64) {
    if !XCHACHA_INITIALIZED.load(Ordering::Acquire) {
        xchacha20_init();
    }

    let counter = NONCE_COUNTER.fetch_add(1_000_000, Ordering::AcqRel);
    let old_lo = NONCE_SALT_LO.load(Ordering::Acquire);
    let old_hi = NONCE_SALT_HI.load(Ordering::Acquire);

    let mixed_lo = old_lo ^ entropy ^ counter;
    let mixed_hi = old_hi ^ entropy.rotate_left(17) ^ counter.rotate_left(31);

    NONCE_SALT_LO.store(mixed_lo, Ordering::Release);
    NONCE_SALT_HI.store(mixed_hi, Ordering::Release);
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Builds nonce[24] from the counter and salt.
fn build_nonce() -> [u8; NONCE_SIZE] {
    let counter = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let salt_lo = NONCE_SALT_LO.load(Ordering::Relaxed);
    let salt_hi = NONCE_SALT_HI.load(Ordering::Relaxed);

    let mut nonce = [0u8; NONCE_SIZE];
    nonce[0..8].copy_from_slice(&counter.to_le_bytes());
    nonce[8..16].copy_from_slice(&salt_lo.to_le_bytes());
    nonce[16..24].copy_from_slice(&salt_hi.to_le_bytes());
    nonce
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Encrypts `plaintext` with XChaCha20-Poly1305.
///
/// # Arguments
/// * `key`       — 32-byte encryption key.
/// * `plaintext` — Data to encrypt.
/// * `aad`       — Additional Authenticated Data (may be empty).
/// * `out_nonce` — Buffer [24] to receive the nonce used.
/// * `out_buf`   — Output buffer for `ciphertext || tag` (size ≥ plaintext.len() + 16).
///
/// # Returns
/// Length of the encrypted buffer (plaintext.len() + TAG_SIZE), or 0 on error.
pub fn xchacha20_seal(
    key: &[u8; KEY_SIZE],
    plaintext: &[u8],
    aad: &[u8],
    out_nonce: &mut [u8; NONCE_SIZE],
    out_buf: &mut [u8],
) -> usize {
    let needed = plaintext.len() + TAG_SIZE;
    if out_buf.len() < needed {
        return 0;
    }

    let cipher = match XChaCha20Poly1305::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return 0,
    };

    let nonce_bytes = build_nonce();
    *out_nonce = nonce_bytes;

    // Copy plaintext into the output buffer
    out_buf[..plaintext.len()].copy_from_slice(plaintext);

    let nonce = chacha20poly1305::XNonce::from_slice(&nonce_bytes);
    match cipher.encrypt_in_place_detached(nonce, aad, &mut out_buf[..plaintext.len()]) {
        Ok(tag) => {
            out_buf[plaintext.len()..needed].copy_from_slice(tag.as_slice());
            needed
        }
        Err(_) => 0,
    }
}

/// Decrypts `ciphertext || tag` with XChaCha20-Poly1305.
///
/// # Arguments
/// * `key`        — 32-byte decryption key.
/// * `nonce`      — 24-byte nonce (received with the message).
/// * `ciphertext` — Buffer `ciphertext || tag[16]` (size ≥ TAG_SIZE).
/// * `aad`        — Additional Authenticated Data (must match the seal's AAD).
/// * `out_buf`    — Output buffer for plaintext (size ≥ ciphertext.len() - TAG_SIZE).
///
/// # Returns
/// Length of plaintext, or 0 if authentication fails.
pub fn xchacha20_open(
    key: &[u8; KEY_SIZE],
    nonce: &[u8; NONCE_SIZE],
    ciphertext: &[u8],
    aad: &[u8],
    out_buf: &mut [u8],
) -> usize {
    if ciphertext.len() < TAG_SIZE {
        return 0;
    }
    let pt_len = ciphertext.len() - TAG_SIZE;
    if out_buf.len() < pt_len {
        return 0;
    }

    let cipher = match XChaCha20Poly1305::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return 0,
    };

    // Copy ciphertext (without tag) into the output buffer
    out_buf[..pt_len].copy_from_slice(&ciphertext[..pt_len]);

    let tag = chacha20poly1305::Tag::from_slice(&ciphertext[pt_len..]);
    let nonce_obj = chacha20poly1305::XNonce::from_slice(nonce);

    match cipher.decrypt_in_place_detached(nonce_obj, aad, &mut out_buf[..pt_len], tag) {
        Ok(()) => pt_len,
        Err(_) => {
            // Clear the buffer on authentication failure (defense in depth)
            out_buf[..pt_len].fill(0);
            0
        }
    }
}
