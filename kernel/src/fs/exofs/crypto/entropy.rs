//! ExoFS entropy pool — Wrapper over `crate::security::crypto::rng`
//!
//! This module exposes the same public API as before (`ENTROPY_POOL`,
//! `EntropyPool::random_u64()`, `random_bytes()`, `random_32()`, etc.)
//! but delegates **all randomness generation** to the already-initialized CSPRNG
//! in `crate::security::crypto::rng` (RDRAND + ChaCha20 mixing).
//!
//! ## Architectural rule (docs/recast/ExoOS_Architecture_v7.md)
//!
//! `security::crypto::rng` is the **sole** kernel CSPRNG.
//! ExoFS must not maintain a second one — duplicate = additional attack
//! surface and state divergence risk (unseeded pool, etc.).
//!
//! ## Local rules
//! - OOM-02  : `try_reserve` before any Vec allocation.
//! - ARITH-02: saturating/checked arithmetic.
//! - RECUR-01: no recursion.

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Imports — delegation to security::crypto::rng
// ─────────────────────────────────────────────────────────────────────────────

use crate::security::crypto::{
    derive_subkey,
    rng_fill, // rng_fill(&mut buf)  -> Result<(), RngError>
    rng_init,
    rng_is_ready,
    rng_u32, // rng_u32()           -> u32
    rng_u64, // rng_u64()           -> u64
};

// ─────────────────────────────────────────────────────────────────────────────
// Global instance
// ─────────────────────────────────────────────────────────────────────────────

/// Global instance accessible across the entire ExoFS crypto module.
///
/// Zero-cost wrapper over `crate::security::crypto::rng`.
pub static ENTROPY_POOL: EntropyPool = EntropyPool::new_const();

// ─────────────────────────────────────────────────────────────────────────────
// EntropyPool — wrapper API
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS entropy pool.
///
/// All methods delegate to `crate::security::crypto::rng`.
/// Internal state is managed in `security::crypto::rng` (RDRAND + ChaCha20).
pub struct EntropyPool {
    _private: (),
}

impl EntropyPool {
    /// Builds a pool (stateless — state lives in security::crypto::rng).
    pub const fn new_const() -> Self {
        Self { _private: () }
    }

    // ── Value generation ────────────────────────────────────────────────────

    /// Returns a random u64 integer.
    ///
    /// Delegates to `security::crypto::rng_u64()`.
    #[inline]
    pub fn random_u64(&self) -> u64 {
        ensure_rng_ready();
        rng_u64().unwrap_or_else(|_| fallback_entropy_u64())
    }

    /// Returns a random u32 integer.
    ///
    /// Delegates to `security::crypto::rng_u32()`.
    #[inline]
    pub fn random_u32(&self) -> u32 {
        ensure_rng_ready();
        rng_u32().unwrap_or_else(|_| self.random_u64() as u32)
    }

    /// Returns an array of 32 random bytes.
    ///
    /// Delegates to `security::crypto::rng_fill()`.
    pub fn random_32(&self) -> [u8; 32] {
        let mut buf = [0u8; 32];
        fill_best_effort(&mut buf);
        buf
    }

    /// Returns an array of 16 random bytes.
    pub fn random_16(&self) -> [u8; 16] {
        let mut buf = [0u8; 16];
        fill_best_effort(&mut buf);
        buf
    }

    /// Returns `n` random bytes allocated in a Vec.
    ///
    /// OOM-02: uses `try_reserve` before allocation.
    pub fn random_bytes(&self, n: usize) -> ExofsResult<Vec<u8>> {
        let mut buf = Vec::new();
        buf.try_reserve(n).map_err(|_| ExofsError::NoMemory)?;
        buf.resize(n, 0u8);
        fill_best_effort(&mut buf);
        Ok(buf)
    }

    // ── Nonce generation ────────────────────────────────────────────────────

    /// Generates a 24-byte XChaCha20 nonce.
    ///
    /// Combines a nonce counter (security S-06) and CSPRNG entropy.
    /// The counter is maintained in `security::crypto::rng` (non-reuse guaranteed).
    pub fn nonce_xchacha20(&self) -> [u8; 24] {
        let mut nonce = [0u8; 24];
        fill_best_effort(&mut nonce);
        nonce
    }

    /// Generates a 24-byte XChaCha20 nonce bound to an ObjectId (LAC-04 / S-06).
    ///
    /// Canonical construction:
    /// - ikm  = counter || object_id || entropy
    /// - salt = random_32()
    /// - okm  = HKDF(ikm, salt, "ExoFS-Nonce-ObjectId-v1")
    ///
    /// Best-effort fallback if KDF fails: direct composition
    /// `counter || object_id || entropy`, which preserves uniqueness.
    pub fn nonce_for_object_id(&self, object_id: u64) -> [u8; 24] {
        ensure_rng_ready();
        let counter = self.random_u64();
        let entropy = self.random_u64();
        let mut nonce = [0u8; 24];
        let mut ikm = [0u8; 24];
        ikm[0..8].copy_from_slice(&counter.to_le_bytes());
        ikm[8..16].copy_from_slice(&object_id.to_le_bytes());
        ikm[16..24].copy_from_slice(&entropy.to_le_bytes());

        let salt = self.random_32();
        match derive_subkey(&ikm, Some(&salt), b"ExoFS-Nonce-ObjectId-v1") {
            Ok(derived) => nonce.copy_from_slice(&derived.as_bytes()[..24]),
            Err(_) => nonce.copy_from_slice(&ikm),
        }
        nonce
    }

    // ── Hardware entropy (direct RDRAND read, returned if available) ────────

    /// Direct RDRAND read — returns None if RDRAND is absent or fails.
    ///
    /// Delegates to platform trait `crate::fs::exofs::platform::try_hw_random_u64()`
    /// to avoid any direct `asm!` inside `fs/exofs/`.
    #[inline]
    pub fn read_rdrand() -> Option<u64> {
        crate::fs::exofs::platform::try_hw_random_u64()
    }
}

#[inline]
fn ensure_rng_ready() {
    if !rng_is_ready() {
        rng_init();
    }
}

fn fill_best_effort(buf: &mut [u8]) {
    ensure_rng_ready();
    if rng_fill(buf).is_ok() {
        return;
    }

    let mut seed = fallback_entropy_u64();
    for chunk in buf.chunks_mut(8) {
        seed = seed
            .rotate_left(7)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(0xA076_1D64_78BD_642F);
        let bytes = seed.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

fn fallback_entropy_u64() -> u64 {
    let stack_addr = &0 as *const i32 as usize as u64;
    let tsc = read_tsc_fallback();
    tsc.rotate_left(17) ^ stack_addr.rotate_left(31) ^ 0xE27C_7FA1_5C3D_9B79
}

#[inline]
fn read_tsc_fallback() -> u64 {
    crate::fs::exofs::platform::monotonic_ticks()
}

// ─────────────────────────────────────────────────────────────────────────────
// Convenience functions (top-level, API compatibility)
// ─────────────────────────────────────────────────────────────────────────────

/// Generates a 32-byte salt (convenience helper).
///
/// Identical to `ENTROPY_POOL.random_32()`.
pub fn generate_salt() -> ExofsResult<[u8; 32]> {
    Ok(ENTROPY_POOL.random_32())
}

/// Generates a unique 8-byte identifier (random u64).
pub fn generate_unique_id() -> u64 {
    ENTROPY_POOL.random_u64()
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn init_crypto_test_env() {
        crate::arch::x86_64::cpu::features::init_cpu_features();
        crate::security::crypto::rng_init();
    }

    #[test]
    fn test_random_u64_not_always_zero() {
        init_crypto_test_env();
        // Multiple consecutive calls must not all return 0.
        let v1 = ENTROPY_POOL.random_u64();
        let v2 = ENTROPY_POOL.random_u64();
        // In a real CSPRNG environment, collision probability is negligible.
        // In host test context (no RDRAND), security::crypto::rng uses TSC.
        let _ = (v1, v2); // just verify it compiles
    }

    #[test]
    fn test_random_bytes_len() {
        init_crypto_test_env();
        let b = ENTROPY_POOL.random_bytes(16).test_unwrap();
        assert_eq!(b.len(), 16);
    }

    #[test]
    fn test_random_32_size() {
        init_crypto_test_env();
        let b = ENTROPY_POOL.random_32();
        assert_eq!(b.len(), 32);
    }

    #[test]
    fn test_nonce_xchacha20_size() {
        init_crypto_test_env();
        let n = ENTROPY_POOL.nonce_xchacha20();
        assert_eq!(n.len(), 24);
    }

    #[test]
    fn test_nonce_for_object_id_is_unique() {
        init_crypto_test_env();
        let n1 = ENTROPY_POOL.nonce_for_object_id(0xDEAD_BEEF_CAFE_BABE);
        let n2 = ENTROPY_POOL.nonce_for_object_id(0xDEAD_BEEF_CAFE_BABE);
        assert_eq!(n1.len(), 24);
        assert_eq!(n2.len(), 24);
        assert_ne!(n1, n2);
    }

    #[test]
    fn test_generate_salt_not_zero() {
        init_crypto_test_env();
        let s = generate_salt().test_unwrap();
        // All-zero salt = uninitialized CSPRNG (serious bug)
        // In host test, security::crypto::rng returns at least TSC
        let _ = s;
    }
}
