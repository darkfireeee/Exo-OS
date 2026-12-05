// libs/exo-types/src/object_id.rs
//
// File    : libs/exo_types/src/object_id.rs
// Role    : Opaque ObjectId — global ExoFS identifier — GI-01 Step 3.
//
// INVARIANTS:
//   - SRV-02 : No blake3 import here. Hash is computed by crypto_server.
//   - SRV-04 : ObjectId computed only in crypto_server/hash.rs via IPC.
//   - CORR-07: is_valid() exception for ZERO_BLOB_ID_4K (Blake3 hash, non-standard format).
//
// STANDARD FORMAT:
//   bytes[0..8] = u64 little-endian counter
//   bytes[8..32] = zero (padding)
//   EXCEPTION: ZERO_BLOB_ID_4K is a Blake3 hash, not this format.
//
// ISR SAFETY: Copy — usable without allocation.
//
// SOURCE OF TRUTH:
//   ExoOS_Architecture_v7.md §1.2, ExoOS_Kernel_Types_v10.md,
//   ExoFS_Translation_Layer_v5_FINAL.md §1.1, GI-01_Types_TCB_SSR.md §4

/// ExoFS object identifier — 32 opaque bytes.
///
/// **Standard format**: `bytes[0..8]` = LE `u64` counter, `bytes[8..32]` = zero.
/// **Exception**: [`crate::constants::ZERO_BLOB_ID_4K`] is a pure Blake3 hash.
///
/// ❌ SERIOUS ERRORS:
///   1. Computing a blake3 hash here → violates SRV-02 and SRV-04.
///   2. Calling `is_valid()` on ZERO_BLOB_ID_4K without knowing the exception → false negative.
///   3. Passing ZERO_BLOB_ID_4K to `blob_refcount::increment()` → corrupts infinite virtual refcount.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ObjectId(pub [u8; 32]);

impl ObjectId {
    /// "Zero" ObjectId — invalid, used as a sentinel.
    pub const ZERO: Self = ObjectId([0u8; 32]);

    /// Creates an `ObjectId` from a monotonic counter (standard format).
    ///
    /// `bytes[0..8]` = LE counter, `bytes[8..32]` = zero guaranteed.
    #[inline]
    pub fn from_counter(counter: u64) -> Self {
        let mut bytes = [0u8; 32];
        bytes[0..8].copy_from_slice(&counter.to_le_bytes());
        ObjectId(bytes)
    }

    /// Reads the contained counter (standard format only).
    ///
    /// Returns `None` if the ObjectId does not follow the standard format.
    #[inline]
    pub fn counter(&self) -> Option<u64> {
        if self.is_valid() && *self != crate::constants::ZERO_BLOB_ID_4K {
            Some(u64::from_le_bytes(self.0[0..8].try_into().unwrap()))
        } else {
            None
        }
    }

    /// Verifies the validity of the `ObjectId`.
    ///
    /// **CORR-07**: Explicit exception for `ZERO_BLOB_ID_4K`.
    ///
    /// # Validation rule
    /// - If ObjectId == `ObjectId::ZERO` → `false` (invalid sentinel).
    /// - If ObjectId == `ZERO_BLOB_ID_4K` → `true` (valid Blake3 hash).
    /// - Otherwise: `bytes[8..32]` must all be zero (standard format).
    ///
    /// ❌ PITFALL: `is_valid()` does NOT guarantee authenticity (forgeable) —
    ///    use capabilities for authorization, not this check.
    pub fn is_valid(&self) -> bool {
        // Null sentinel: invalid.
        if *self == Self::ZERO {
            return false;
        }

        // CORR-07: ZERO_BLOB_ID_4K is a valid P-Blob (Blake3 hash, non-standard format)
        if *self == crate::constants::ZERO_BLOB_ID_4K {
            return true;
        }
        // Standard format: bytes[8..32] must be zero
        self.0[8..32].iter().all(|&b| b == 0)
    }

    /// Returns `true` if this is the zero (null) sentinel ObjectId.
    #[inline(always)]
    pub fn is_null(&self) -> bool {
        *self == Self::ZERO
    }

    /// Constructs from a raw 32-byte array.
    ///
    /// # Safety
    /// The caller is responsible for ensuring the bytes obey the ObjectId contract.
    #[inline(always)]
    pub unsafe fn from_raw(bytes: [u8; 32]) -> Self {
        ObjectId(bytes)
    }
}
