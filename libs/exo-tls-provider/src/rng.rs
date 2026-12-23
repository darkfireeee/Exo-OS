//! Randomness source shared by `SecureRandom` and the key-exchange groups.

use rustls::crypto::GetRandomFailed;

/// Fills `buf` from the kernel CSPRNG, refusing a seed without hardware entropy.
#[cfg(not(test))]
pub(crate) fn fill(buf: &mut [u8]) -> Result<(), GetRandomFailed> {
    exo_tls::entropy::fill_secure(buf).map_err(|_| GetRandomFailed)
}

/// Host unit tests run on Linux, where the Exo-only `GRND_EXO_REQUIRE_HW` flag is
/// `EINVAL`: they draw from the host OS instead. Only this crate's own tests use it.
#[cfg(test)]
pub(crate) fn fill(buf: &mut [u8]) -> Result<(), GetRandomFailed> {
    getrandom::getrandom(buf).map_err(|_| GetRandomFailed)
}
