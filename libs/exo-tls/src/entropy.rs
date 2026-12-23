//! Hardware-backed entropy gate for TLS key material.

use exo_syscall::abi::GRND_EXO_REQUIRE_HW;
use exo_syscall::{process, SysError, SysResult};

/// Why [`fill_secure`] refused to produce bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntropyError {
    /// The kernel CSPRNG was seeded from the TSC + stack-pointer fallback only
    /// (no RDSEED/RDRAND). No TLS handshake may proceed.
    NoHardwareEntropy,
    /// The kernel returned 0 bytes for a non-empty request.
    ShortRead,
    /// Any other kernel error.
    Sys(SysError),
}

/// Fills `buf` with CSPRNG bytes, failing closed on a degraded seed.
///
/// Every call passes `GRND_EXO_REQUIRE_HW`: the kernel answers `EIO` instead of
/// serving bytes derived from a non-hardware seed.
pub fn fill_secure(buf: &mut [u8]) -> Result<(), EntropyError> {
    fill_with(buf, |chunk| process::getrandom(chunk, GRND_EXO_REQUIRE_HW))
}

/// Loop over `getrandom` until `buf` is full (the kernel caps one call at 256 KiB).
fn fill_with<F>(buf: &mut [u8], mut getrandom: F) -> Result<(), EntropyError>
where
    F: FnMut(&mut [u8]) -> SysResult<usize>,
{
    let mut filled = 0usize;
    while filled < buf.len() {
        match getrandom(&mut buf[filled..]) {
            Ok(0) => return Err(EntropyError::ShortRead),
            Ok(n) => filled = filled.saturating_add(n).min(buf.len()),
            Err(SysError::EINTR) => continue,
            Err(SysError::EIO) => return Err(EntropyError::NoHardwareEntropy),
            Err(e) => return Err(EntropyError::Sys(e)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_eio_means_no_hardware_entropy() {
        let mut buf = [0u8; 32];
        assert_eq!(
            fill_with(&mut buf, |_| Err(SysError::EIO)),
            Err(EntropyError::NoHardwareEntropy)
        );
    }

    #[test]
    fn partial_reads_are_completed() {
        let mut buf = [0u8; 10];
        let mut calls = 0;
        let res = fill_with(&mut buf, |chunk| {
            calls += 1;
            let n = chunk.len().min(4);
            chunk[..n].fill(0xA5);
            Ok(n)
        });
        assert_eq!(res, Ok(()));
        assert_eq!(calls, 3);
        assert_eq!(buf, [0xA5; 10]);
    }

    #[test]
    fn eintr_is_retried_and_other_errors_surface() {
        let mut buf = [0u8; 4];
        let mut first = true;
        let res = fill_with(&mut buf, |chunk| {
            if core::mem::replace(&mut first, false) {
                Err(SysError::EINTR)
            } else {
                Ok(chunk.len())
            }
        });
        assert_eq!(res, Ok(()));
        assert_eq!(
            fill_with(&mut buf, |_| Err(SysError::EINVAL)),
            Err(EntropyError::Sys(SysError::EINVAL))
        );
        assert_eq!(fill_with(&mut buf, |_| Ok(0)), Err(EntropyError::ShortRead));
    }

    #[test]
    fn empty_buffer_needs_no_syscall() {
        let mut buf = [0u8; 0];
        assert_eq!(fill_with(&mut buf, |_| panic!("no call expected")), Ok(()));
    }
}
