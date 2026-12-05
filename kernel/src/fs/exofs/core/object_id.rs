// kernel/src/fs/exofs/core/object_id.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ObjectId — constructors, Class2 counter, detection, serialization, validation
// ObjectIdPool (batch allocation), ObjectIdBuilder, formatting utilities
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULES:
//   LOBJ-05: ct_eq() comparison ONLY (timing-safe, no == operator).
//   LOBJ-06: Class1 ObjectId = Blake3(blob_id || owner_cap) — computed ONCE ONLY.
//   LOBJ-07: Class2 ObjectId — stable for life, NEVER modified after issuance.
//   CLASS-02: Class2 ObjectId = [counter_u64_le | zeros | 0x02].
//   ONDISK-01: Little-endian on-disk format validated before use.
//
// ON-DISK ObjectId FORMAT:
//   Class1: bytes[0..32] = Blake3(blob_id[0..32] || owner_cap[0..32])
//           -> byte[31] != 0x02 (true in the vast majority of hashed cases)
//
//   Class2: bytes[0..8]  = counter u64 LE
//           bytes[8..31] = 0x00 × 23
//           bytes[31]    = 0x02  <- class marker
//
//   INVALID: bytes[0..32] = 0xFF × 32 (ObjectId::INVALID sentinel in types.rs)
//   ZERO:    bytes[0..32] = 0x00 × 32 (never allocated, on-disk error)

use crate::fs::exofs::core::error::ExofsError;
use crate::fs::exofs::core::object_class::ObjectClass;
use crate::fs::exofs::core::types::{BlobId, ObjectId};
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Class marker in byte[31] of a Class2 ObjectId.
pub const CLASS2_MARKER: u8 = 0x02;
/// Minimum valid Class2 counter value (0 = invalid).
pub const CLASS2_COUNTER_MIN: u64 = 1;
/// Byte index holding the class marker in an ObjectId.
pub const CLASS_MARKER_BYTE_IDX: usize = 31;
/// Length of an ObjectId in ASCII hexadecimal representation.
pub const OBJECT_ID_HEX_LEN: usize = 64;
/// Length of the short preview (16 hex chars = 8 bytes) for logs.
pub const OBJECT_ID_SHORT_HEX_LEN: usize = 16;

// ─────────────────────────────────────────────────────────────────────────────
// Global monotonic counter for Class2 ObjectIds
// ─────────────────────────────────────────────────────────────────────────────

/// Global monotonic counter for Class 2 ObjectIds.
///
/// Starts at 1 (0 = invalid per CLASS2_COUNTER_MIN).
/// Persisted on disk at each epoch commit for recovery.
static CLASS2_COUNTER: AtomicU64 = AtomicU64::new(1);

// ─────────────────────────────────────────────────────────────────────────────
// Primary constructors
// ─────────────────────────────────────────────────────────────────────────────

/// Creates a Class 1 ObjectId: Blake3(blob_id || owner_cap_bytes).
///
/// The ObjectId is computed ONCE ONLY at creation (rule LOBJ-06).
/// It is immutable for the entire lifetime of the object.
///
/// # Parameters
/// - `blob_id`         : hash of the raw blob content (before compression).
/// - `owner_cap_bytes` : 32 bytes of the owning CapToken.
///
/// # Returns
/// Class1 ObjectId deterministically derived from the (blob, cap) pair.
pub fn new_class1(blob_id: &BlobId, owner_cap_bytes: &[u8; 32]) -> ObjectId {
    let mut input = [0u8; 64];
    input[..32].copy_from_slice(&blob_id.0);
    input[32..].copy_from_slice(owner_cap_bytes);
    let hash = crate::fs::exofs::core::blob_id::blake3_hash(&input);
    ObjectId(hash)
}

/// Creates a Class 2 ObjectId with the next available counter.
///
/// Format — bytes:
///   [0..8]  = counter u64 LE
///   [8..31] = 0x00 × 23
///   [31]    = CLASS2_MARKER (0x02)
///
/// The ObjectId is STABLE FOR LIFE (rule LOBJ-07): no future mutation.
pub fn new_class2() -> ObjectId {
    let counter = CLASS2_COUNTER.fetch_add(1, Ordering::Relaxed);
    build_class2_id(counter)
}

/// Creates a Class 2 ObjectId with an explicit counter (recovery / replay).
///
/// Used during epoch replay to reconstruct historical ObjectIds.
/// Does NOT modify the global CLASS2_COUNTER.
#[inline]
pub fn new_class2_with_counter(counter: u64) -> ObjectId {
    build_class2_id(counter)
}

/// Builds the Class2 ObjectId from a counter (internal helper).
#[inline]
fn build_class2_id(counter: u64) -> ObjectId {
    let mut bytes = [0u8; 32];
    let c = counter.to_le_bytes();
    bytes[0] = c[0];
    bytes[1] = c[1];
    bytes[2] = c[2];
    bytes[3] = c[3];
    bytes[4] = c[4];
    bytes[5] = c[5];
    bytes[6] = c[6];
    bytes[7] = c[7];
    bytes[CLASS_MARKER_BYTE_IDX] = CLASS2_MARKER;
    ObjectId(bytes)
}

// ─────────────────────────────────────────────────────────────────────────────
// Class2 counter management
// ─────────────────────────────────────────────────────────────────────────────

/// Restores the Class2 counter from the value persisted on disk at boot.
///
/// Ensures new ObjectIds will not collide with those existing on disk.
/// This function is idempotent and thread-safe.
///
/// # Rule
/// If `last_counter` >= current counter, the counter is updated to
/// `last_counter + 1`.
pub fn restore_class2_counter(last_counter: u64) {
    let next = last_counter.saturating_add(1).max(CLASS2_COUNTER_MIN);
    loop {
        let cur = CLASS2_COUNTER.load(Ordering::Relaxed);
        if next <= cur {
            break;
        }
        if CLASS2_COUNTER
            .compare_exchange(cur, next, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }
}

/// Returns the current value of the Class2 counter for persistence.
///
/// Called on each epoch commit to persist the watermark.
#[inline]
pub fn current_class2_counter() -> u64 {
    CLASS2_COUNTER.load(Ordering::Relaxed)
}

/// Detects a potential gap in Class2 counters (recovery).
///
/// A gap is detected if `last_persisted` < `actual_max` - 1.
/// This may indicate data loss or a mid-commit crash.
///
/// Returns (expected_next, found_next, gap_detected).
pub fn detect_class2_counter_gap(last_persisted: u64, actual_max_on_disk: u64) -> (u64, u64, bool) {
    let expected = last_persisted.saturating_add(1);
    let gap = actual_max_on_disk > last_persisted.saturating_add(1);
    (expected, actual_max_on_disk, gap)
}

// ─────────────────────────────────────────────────────────────────────────────
// Class detection
// ─────────────────────────────────────────────────────────────────────────────

/// True if the ObjectId appears to be Class 2 (byte[31] heuristic).
///
/// WARNING: not guaranteed on corrupted data.
/// Use `detect_class()` for business logic.
#[inline]
pub fn is_class2_heuristic(oid: &ObjectId) -> bool {
    oid.0[CLASS_MARKER_BYTE_IDX] == CLASS2_MARKER
}

/// True if the ObjectId appears to be Class 1 (heuristic).
#[inline]
pub fn is_class1_heuristic(oid: &ObjectId) -> bool {
    !is_class2_heuristic(oid)
}

/// Returns the probable class from the ObjectId's on-disk marker.
///
/// Used when loading ObjectHeaders to verify consistency.
/// Result should be confirmed via `validate_class_invariants()` with the Kind.
#[inline]
pub fn detect_class(oid: &ObjectId) -> ObjectClass {
    if is_class2_heuristic(oid) {
        ObjectClass::Class2
    } else {
        ObjectClass::Class1
    }
}

/// Extracts the u64 counter from a Class2 ObjectId.
///
/// Returns None if the ObjectId is not Class2 (heuristic).
/// Used during recovery to restore CLASS2_COUNTER.
#[inline]
pub fn extract_class2_counter(oid: &ObjectId) -> Option<u64> {
    if !is_class2_heuristic(oid) {
        return None;
    }
    Some(u64::from_le_bytes([
        oid.0[0], oid.0[1], oid.0[2], oid.0[3], oid.0[4], oid.0[5], oid.0[6], oid.0[7],
    ]))
}

// ─────────────────────────────────────────────────────────────────────────────
// Serialization / formatting
// ─────────────────────────────────────────────────────────────────────────────

/// Formats an ObjectId as a 64-character ASCII hex representation.
///
/// Returns a 64-byte ASCII array. Zero allocation (no_std safe).
/// Used for kernel log messages.
pub fn object_id_to_hex(oid: &ObjectId) -> [u8; OBJECT_ID_HEX_LEN] {
    let mut out = [0u8; OBJECT_ID_HEX_LEN];
    const D: &[u8] = b"0123456789abcdef";
    for (i, &b) in oid.0.iter().enumerate() {
        out[i * 2] = D[(b >> 4) as usize];
        out[i * 2 + 1] = D[(b & 0xf) as usize];
    }
    out
}

/// Short preview of an ObjectId (16 hex chars = first 8 bytes).
///
/// Format sufficient for kernel logs or fast deduplication.
pub fn object_id_short_hex(oid: &ObjectId) -> [u8; OBJECT_ID_SHORT_HEX_LEN] {
    let mut out = [0u8; OBJECT_ID_SHORT_HEX_LEN];
    const D: &[u8] = b"0123456789abcdef";
    for (i, &b) in oid.0[..8].iter().enumerate() {
        out[i * 2] = D[(b >> 4) as usize];
        out[i * 2 + 1] = D[(b & 0xf) as usize];
    }
    out
}

/// Parses an ObjectId from a 64-character hex string.
///
/// Returns `ExofsError::InvalidArgument` if the string is invalid.
pub fn object_id_from_hex(hex: &[u8; OBJECT_ID_HEX_LEN]) -> Result<ObjectId, ExofsError> {
    let mut bytes = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(hex[i * 2])?;
        let lo = hex_nibble(hex[i * 2 + 1])?;
        bytes[i] = (hi << 4) | lo;
    }
    Ok(ObjectId(bytes))
}

/// Converts an ASCII nibble to a hexadecimal value.
#[inline]
fn hex_nibble(c: u8) -> Result<u8, ExofsError> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(ExofsError::InvalidArgument),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// On-disk validation
// ─────────────────────────────────────────────────────────────────────────────

/// Checks that an on-disk ObjectId is not manifestly corrupted.
///
/// Validity criteria:
///   - Not INVALID (0xFF × 32).
///   - Not ZERO (0x00 × 32 = never allocated).
///   - If Class2: counter > 0.
pub fn validate_object_id_ondisk(oid: &ObjectId) -> Result<(), ExofsError> {
    if oid.is_invalid() {
        return Err(ExofsError::CorruptedStructure);
    }
    if oid.0 == [0u8; 32] {
        return Err(ExofsError::CorruptedStructure);
    }
    if is_class2_heuristic(oid) {
        if extract_class2_counter(oid).unwrap_or(0) == 0 {
            return Err(ExofsError::CorruptedStructure);
        }
    }
    Ok(())
}

/// Backward-compatible alias (legacy spelling without double-d).
#[inline]
pub fn validate_object_id_ondi(oid: &ObjectId) -> Result<(), ExofsError> {
    validate_object_id_ondisk(oid)
}

/// Validates a batch of ObjectIds, stopping at the first invalid one.
///
/// Returns the index of the first invalid ObjectId, or None if all are valid.
pub fn validate_batch(oids: &[ObjectId]) -> Option<usize> {
    for (i, oid) in oids.iter().enumerate() {
        if validate_object_id_ondisk(oid).is_err() {
            return Some(i);
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// ObjectIdBuilder — fluent construction of an ObjectId
// ─────────────────────────────────────────────────────────────────────────────

/// Builder for ObjectId creation with explicit parameter validation.
///
/// Ensures invariants LOBJ-05/06/07 are satisfied before issuance.
#[derive(Default)]
pub struct ObjectIdBuilder {
    blob_id_set: bool,
    blob_id: [u8; 32],
    owner_cap_set: bool,
    owner_cap: [u8; 32],
    target_class2: bool,
    force_counter: Option<u64>,
}

impl ObjectIdBuilder {
    /// New builder (starts empty).
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures the BlobId for a Class1 ObjectId.
    pub fn blob_id(mut self, bid: &BlobId) -> Self {
        self.blob_id.copy_from_slice(&bid.0);
        self.blob_id_set = true;
        self
    }

    /// Configures the CapToken for a Class1 ObjectId.
    pub fn owner_cap(mut self, cap: &[u8; 32]) -> Self {
        self.owner_cap.copy_from_slice(cap);
        self.owner_cap_set = true;
        self
    }

    /// Selects Class 2 (monotonic counter).
    pub fn class2(mut self) -> Self {
        self.target_class2 = true;
        self
    }

    /// Sets a specific Class2 counter (recovery only).
    pub fn with_counter(mut self, c: u64) -> Self {
        self.force_counter = Some(c);
        self.target_class2 = true;
        self
    }

    /// Builds the ObjectId from the provided parameters.
    ///
    /// Returns an error if parameters are inconsistent.
    pub fn build(self) -> Result<ObjectId, ExofsError> {
        if self.target_class2 {
            let counter = match self.force_counter {
                Some(c) => {
                    if c == 0 {
                        return Err(ExofsError::InvalidArgument);
                    }
                    c
                }
                None => CLASS2_COUNTER.fetch_add(1, Ordering::Relaxed),
            };
            return Ok(build_class2_id(counter));
        }
        // Class1: blob_id and owner_cap required.
        if !self.blob_id_set {
            return Err(ExofsError::InvalidArgument);
        }
        if !self.owner_cap_set {
            return Err(ExofsError::InvalidArgument);
        }
        let mut input = [0u8; 64];
        input[..32].copy_from_slice(&self.blob_id);
        input[32..].copy_from_slice(&self.owner_cap);
        let hash = crate::fs::exofs::core::blob_id::blake3_hash(&input);
        Ok(ObjectId(hash))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ObjectIdPool — alloc-free batch allocation (fixed capacity)
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum size of a static ObjectIdPool (no heap allocation).
pub const OBJECT_ID_POOL_CAP: usize = 64;

/// Pool of pre-allocated Class2 ObjectIds, for batched epoch commits.
///
/// Avoids repeated atomic calls on hot paths.
/// The pool is filled in a single fetch_add operation, reducing
/// pressure on the shared cache line.
pub struct ObjectIdPool {
    ids: [ObjectId; OBJECT_ID_POOL_CAP],
    count: usize,
    next: usize,
}

impl ObjectIdPool {
    /// Creates an empty pool.
    pub const fn empty() -> Self {
        Self {
            ids: [ObjectId::INVALID; OBJECT_ID_POOL_CAP],
            count: 0,
            next: 0,
        }
    }

    /// Fills the pool with `n` new Class2 ObjectIds.
    ///
    /// A single atomic fetch_add operation for `n` IDs.
    /// Returns an error if `n` > OBJECT_ID_POOL_CAP.
    pub fn fill(&mut self, n: usize) -> Result<(), ExofsError> {
        if n == 0 || n > OBJECT_ID_POOL_CAP {
            return Err(ExofsError::InvalidArgument);
        }
        // Batch allocation: a single atomic operation.
        let base = CLASS2_COUNTER.fetch_add(n as u64, Ordering::Relaxed);
        for i in 0..n {
            self.ids[i] = build_class2_id(base + i as u64);
        }
        self.count = n;
        self.next = 0;
        Ok(())
    }

    /// Takes the next available ObjectId from the pool.
    ///
    /// Returns None if the pool is exhausted.
    pub fn take(&mut self) -> Option<ObjectId> {
        if self.next >= self.count {
            return None;
        }
        let id = self.ids[self.next];
        self.next += 1;
        Some(id)
    }

    /// Number of remaining ObjectIds in the pool.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.count.saturating_sub(self.next)
    }

    /// Empties the pool (all untaken IDs are released / discarded).
    ///
    /// Call on epoch rollback to release reserved IDs.
    /// Note: atomic counters are not rolled back (strictly monotonic).
    pub fn flush(&mut self) {
        self.count = 0;
        self.next = 0;
    }

    /// True if the pool is exhausted.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Comparison utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Timing-safe comparison of two ObjectIds (rule LOBJ-05).
///
/// DO NOT use == to compare ObjectIds. Always returns in
/// constant time regardless of content to avoid timing leaks.
///
/// Prefer crate::fs::exofs::core::types::ObjectId::ct_eq().
/// This function is a convenience alias.
#[inline]
pub fn object_id_ct_eq(a: &ObjectId, b: &ObjectId) -> bool {
    a.ct_eq(b)
}

/// Sorts a slice of ObjectIds in-place in lexicographical order.
///
/// Used to build deterministic deduplication structures.
pub fn sort_object_ids(ids: &mut [ObjectId]) {
    // Insertion sort — suited for small slices (< 100 elements) in Ring 0.
    let n = ids.len();
    for i in 1..n {
        let key = ids[i];
        let mut j = i;
        while j > 0 && ids[j - 1].0 > key.0 {
            ids[j] = ids[j - 1];
            j -= 1;
        }
        ids[j] = key;
    }
}

/// Searches for an ObjectId in a sorted slice (binary search).
///
/// Returns Some(index) if found, None otherwise.
pub fn search_sorted_object_ids(ids: &[ObjectId], target: &ObjectId) -> Option<usize> {
    let mut lo = 0usize;
    let mut hi = ids.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if ids[mid].0 == target.0 {
            return Some(mid);
        } else if ids[mid].0 < target.0 {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Namespace utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Constructs a namespace Class1 ObjectId (without BlobId, with namespace tag).
///
/// Used for a volume's root PathIndex objects.
/// Format: Blake3(namespace_tag[0..16] || pad[0..16] || owner_cap[0..32])
pub fn new_namespace_id(namespace_tag: &[u8; 16], owner_cap: &[u8; 32]) -> ObjectId {
    let mut blob_input = [0u8; 32];
    blob_input[..16].copy_from_slice(namespace_tag);
    // bytes[16..32] = 0 (namespace padding)
    let pseudo_blob = BlobId(crate::fs::exofs::core::blob_id::blake3_hash(&blob_input));
    new_class1(&pseudo_blob, owner_cap)
}

/// Extracts the namespace prefix (first 8 bytes) of an ObjectId.
///
/// Only meaningful for ObjectIds generated by `new_namespace_id`.
pub fn extract_namespace_prefix(oid: &ObjectId) -> [u8; 8] {
    let mut out = [0u8; 8];
    out.copy_from_slice(&oid.0[..8]);
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

/// Resets the Class2 counter for tests.
///
/// # Safety
/// Call ONLY before any concurrent access.
/// No additional synchronization after the call.
#[cfg(test)]
pub unsafe fn reset_class2_counter_for_test() {
    CLASS2_COUNTER.store(1, Ordering::SeqCst);
}
