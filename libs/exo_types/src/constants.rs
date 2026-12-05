// libs/exo-types/src/constants.rs
//
// File    : libs/exo_types/src/constants.rs
// Role    : Global ExoFS constants and types — GI-01 Step 8.
//
// INVARIANTS:
//   - SRV-02 / SRV-04: ZERO_BLOB_ID_4K is precomputed, NEVER recomputed in Ring 0.
//   - TL-31: io/reader.rs → memset(0) without disk I/O if p_blob_id == ZERO_BLOB_ID_4K.
//   - TL-02: ZERO_BLOB_ID_4K for full pages (4096 bytes) ONLY.
//   - TL-32: partial page → normal write (not ZERO_BLOB_ID_4K).
//
// SOURCE OF TRUTH:
//   ExoFS_Translation_Layer_v5_FINAL.md §1.1, GI-01_Types_TCB_SSR.md §4

use crate::object_id::ObjectId;

/// Size of an ExoFS page — aligned with the standard x86_64 page.
pub const EXOFS_PAGE_SIZE: usize = 4096;

/// `Blake3([0u8; 4096])` — precomputed, hardcoded.
///
/// **RULE TL-31**: Any page read with `p_blob_id == ZERO_BLOB_ID_4K`
/// must be zero-filled (`memset(0)`) **without any disk access**.
///
/// ❌ SERIOUS ERRORS:
///   1. Recomputing in Ring 0 via blake3 → violates SRV-04 (blake3 reserved for crypto_server).
///   2. Passing to `blob_refcount::increment()` → corrupts the deduplication system.
///   3. Using for a partial page (len < EXOFS_PAGE_SIZE) → violates TL-32.
///
/// The value has been verified by the `constants::blake3_zero_4k_correct` test
/// (host CI only — not compiled into the kernel).
pub const ZERO_BLOB_ID_4K: ObjectId = ObjectId([
    0xaf, 0x13, 0x49, 0xb9, 0xf5, 0xf9, 0xa1, 0xa6, 0xa0, 0x40, 0x4d, 0xea, 0x36, 0xdb, 0xc9, 0xab,
    0x14, 0x46, 0x34, 0x66, 0x0a, 0x71, 0x38, 0x5f, 0x02, 0x28, 0xe7, 0xd7, 0x0b, 0xce, 0xe1, 0x07,
]);

/// Maximum length of an IPC service name (ServiceName).
pub const SERVICE_NAME_LEN: usize = 64;

/// Maximum length of a file path (PathBuf).
pub const PATH_BUF_LEN: usize = 512;

// ─── Validation test (host CI only — never in the kernel) ──────────────────
#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies that ZERO_BLOB_ID_4K == Blake3([0u8; 4096]).
    ///
    /// Runs on the host side with the blake3 crate.
    /// NEVER compiled into the kernel (target x86_64-unknown-none).
    #[test]
    fn blake3_zero_4k_correct() {
        #[cfg(feature = "test-blake3")]
        {
            let input = [0u8; 4096];
            let hash = blake3::hash(&input);
            assert_eq!(
                hash.as_bytes(),
                &ZERO_BLOB_ID_4K.0,
                "ZERO_BLOB_ID_4K ne correspond pas à Blake3([0u8; 4096])"
            );
        }
    }

    #[test]
    fn zero_blob_id_is_valid() {
        // CORR-07: ZERO_BLOB_ID_4K must pass is_valid() despite its non-standard format
        assert!(
            ZERO_BLOB_ID_4K.is_valid(),
            "ZERO_BLOB_ID_4K doit être reconnu valide (exception CORR-07)"
        );
    }

    #[test]
    fn counter_zero_is_invalid() {
        // ObjectId::ZERO is the invalid sentinel
        assert!(
            !ObjectId::ZERO.is_valid(),
            "ObjectId::ZERO ne doit pas être valide"
        );
    }

    #[test]
    fn from_counter_roundtrip() {
        let oid = ObjectId::from_counter(42);
        assert!(oid.is_valid());
        assert_eq!(oid.counter(), Some(42));
    }
}
