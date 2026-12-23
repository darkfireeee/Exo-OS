//! Randomness source shared by `SecureRandom` and the key-exchange groups.

use rustls::crypto::GetRandomFailed;

/// Fills `buf` from the kernel CSPRNG, refusing a seed without hardware entropy.
#[cfg(not(any(test, feature = "host-test-rng")))]
pub(crate) fn fill(buf: &mut [u8]) -> Result<(), GetRandomFailed> {
    exo_tls::entropy::fill_secure(buf).map_err(|_| GetRandomFailed)
}

/// Host tests and measurements run on Linux, where the Exo-only
/// `GRND_EXO_REQUIRE_HW` flag is `EINVAL`: they draw from the host OS instead.
#[cfg(any(test, feature = "host-test-rng"))]
pub(crate) fn fill(buf: &mut [u8]) -> Result<(), GetRandomFailed> {
    getrandom::getrandom(buf).map_err(|_| GetRandomFailed)
}

#[cfg(all(feature = "host-test-rng", any(target_os = "none", target_os = "exo")))]
compile_error!("exo-tls-provider: `host-test-rng` bypasses the hardware-entropy gate and is host-only");
