// libs/exo-types/src/iovec.rs
//
// File    : libs/exo_types/src/iovec.rs
// Role    : IoVec — I/O vector for readv/writev — GI-01 Step 7.
//
// INVARIANTS:
//   - CORR-45: #[repr(C, align(8))] + compile-time size/alignment assert.
//   - IoVec.base = Ring 3 address → copy_from_user() MANDATORY before use.
//   - validate_iovec_array() must be called on any array coming from Ring 3.
//
// SOURCE OF TRUTH:
//   ExoFS_Translation_Layer_v5_FINAL.md §1.1, ExoOS_Corrections_08 CORR-45

/// I/O vector for `readv`/`writev` — exact Linux ABI.
///
/// **CORR-45**: 8-byte aligned with compile-time assertions.
///
/// ❌ CRITICAL ERROR: Using `base` directly without `copy_from_user()`.
///    `base` is a Ring 3 (userspace) address — dereferencing it directly
///    from Ring 0 = unchecked access, potential privilege escalation.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Default)]
pub struct IoVec {
    /// Ring 3 address — MUST be validated by `copy_from_user()` before use.
    pub base: u64,
    /// Length in bytes.
    pub len: u64,
}

// Compile-time ABI assertions (CORR-45)
const _: () = assert!(core::mem::size_of::<IoVec>() == 16);
const _: () = assert!(core::mem::align_of::<IoVec>() == 8);

impl IoVec {
    /// Maximum vectors allowed in a readv/writev call (POSIX-compatible limit).
    pub const MAX_COUNT: usize = 1024;

    /// Maximum total bytes in a readv/writev call.
    pub const MAX_TOTAL_BYTES: u64 = 0x7FFF_FFFF; // 2GB - 1

    /// Validates an `IoVec` slice coming from userspace.
    ///
    /// Checks:
    /// - `count <= MAX_COUNT`
    /// - Each `len` does not cause overflow on `base + len`
    /// - Sum of `len` does not exceed `MAX_TOTAL_BYTES`
    /// - `base` is in canonical Ring 3 space (< 0x8000_0000_0000)
    ///
    /// **Does NOT check** actual page accessibility (done by `copy_from_user()`).
    pub fn validate_array(iov: &[IoVec]) -> Result<u64, IoVecError> {
        if iov.len() > Self::MAX_COUNT {
            return Err(IoVecError::TooManyVectors);
        }

        let mut total: u64 = 0;
        for (i, v) in iov.iter().enumerate() {
            // Base address in canonical Ring 3 space (x86_64 userspace limit)
            if v.base > 0x0000_7FFF_FFFF_FFFF {
                return Err(IoVecError::InvalidAddress { index: i });
            }
            // No arithmetic overflow on base + len
            v.base
                .checked_add(v.len)
                .ok_or(IoVecError::AddressOverflow { index: i })?;
            // Total accumulation
            total = total.saturating_add(v.len);
            if total > Self::MAX_TOTAL_BYTES {
                return Err(IoVecError::TotalLengthExceeded);
            }
        }
        Ok(total)
    }
}

/// IoVec validation errors.
#[derive(Debug)]
pub enum IoVecError {
    /// Array exceeds `IOV_MAX` (1024 entries).
    TooManyVectors,
    /// Base address of vector `index` is null or unaligned.
    InvalidAddress {
        /// Index of the invalid vector.
        index: usize,
    },
    /// Addition `base + len` overflows a `u64`.
    AddressOverflow {
        /// Index of the overflowing vector.
        index: usize,
    },
    /// Sum of `len` exceeds `usize::MAX`.
    TotalLengthExceeded,
}
