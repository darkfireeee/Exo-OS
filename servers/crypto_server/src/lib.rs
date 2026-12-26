#![no_std]

//! `exo-crypto-server` — Stratum 1 Cryptography Service (`SRV-04`, endpoint `4`).
//!
//! Exposes both the bare-metal `#![no_std]` runtime surface used by `src/main.rs`
//! and the host-testable modules exercised by `tests/ring1-unit`.

extern crate blake3;

pub mod dispatch;
pub mod keystore;
pub mod owners;
pub mod pki;
pub mod tls;
pub mod tls_handler;
pub mod tls_server_key;
pub mod verify;
pub mod wire;
pub mod xchacha20;

/// Cryptographic entropy source backed by the kernel CSPRNG (`SYS_GETRANDOM`) on bare-metal
/// Exo-OS (`target_os = "none"`), and a BLAKE3-conditioned host test generator when compiled
/// as a host unit-test library (`not(target_os = "none")`).
pub fn secure_random(buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    #[cfg(target_os = "none")]
    {
        for _ in 0..16 {
            // SAFETY: `buf` is a valid mutable byte slice of length `buf.len()` passed to `SYS_GETRANDOM`.
            let r = unsafe {
                exo_syscall_abi::syscall3(
                    exo_syscall_abi::SYS_GETRANDOM,
                    buf.as_mut_ptr() as u64,
                    buf.len() as u64,
                    0,
                )
            };
            if r >= 0 && (r as usize) == buf.len() {
                return true;
            }
        }
        false
    }
    #[cfg(not(target_os = "none"))]
    {
        use core::sync::atomic::{AtomicU64, Ordering};
        static HOST_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);
        let seq = HOST_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut seed = [0u8; 24];
        seed[0..8].copy_from_slice(&seq.to_le_bytes());
        seed[8..16].copy_from_slice(&(buf.as_ptr() as usize as u64).to_le_bytes());
        seed[16..24].copy_from_slice(&(buf.len() as u64).to_le_bytes());
        let mut hasher = blake3::Hasher::new_derive_key("Exo-OS SRV-04 host-test-csprng v1");
        hasher.update(&seed);
        hasher.finalize_xof().fill(buf);
        true
    }
}

/// `getrandom` flag that fails with `EIO` unless the kernel CSPRNG was seeded from a hardware
/// source (`exo_abi::posix_consts::GRND_EXO_REQUIRE_HW`, network phase 0).
#[cfg(target_os = "none")]
const GRND_EXO_REQUIRE_HW: u64 = 0x8000_0000;

/// Like [`secure_random`], but only succeeds when the kernel CSPRNG was seeded from hardware
/// entropy (RDSEED/RDRAND). Used for long-lived secrets such as the TLS server identity key.
pub fn secure_random_hw(buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    #[cfg(target_os = "none")]
    {
        // SAFETY: `buf` is a valid mutable byte slice of length `buf.len()` passed to `SYS_GETRANDOM`.
        let r = unsafe {
            exo_syscall_abi::syscall3(
                exo_syscall_abi::SYS_GETRANDOM,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
                GRND_EXO_REQUIRE_HW,
            )
        };
        r >= 0 && (r as usize) == buf.len()
    }
    #[cfg(not(target_os = "none"))]
    {
        secure_random(buf)
    }
}
