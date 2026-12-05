// kernel/src/fs/exofs/core/object_class.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ObjectClass — Class 1 (immutable) vs Class 2 (CoW mutable)
// Transitions, invariants, CoW policy, CoW context, class matrix
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// COMPLETE RULES:
//   CLASS-01: Class1 -> NEVER modified. ObjectId = Blake3(blob_id || owner_cap).
//             The ObjectId is computed ONCE ONLY at creation.
//   CLASS-02: Class2 -> CoW mutation ONLY. ObjectId = monotonic counter.
//             The previous blob remains valid until GC of the previous epoch.
//   CLASS-03: PathIndex is ALWAYS Class2. Any mutation requires atomic CoW.
//   CLASS-04: Secret is ALWAYS Class1. Immutability of encrypted content
//             is a non-negotiable security property.
//   CLASS-05: A Class1->Class2 promotion creates a NEW Class2 ObjectId.
//             The original Class1 ObjectId is updated in the PathIndex.
//   CLASS-06: BlobId exposed only for non-Secrets (rule SEC-07).
//   CLASS-07: Relation is ALWAYS Class1 (immutable once created).
//   CLASS-08: Every CoW must generate a new BlobId BEFORE compression
//             and BEFORE encryption (prevailing rule HASH-01).
//   CLASS-09: The epoch_id of a Class2 object is updated on every CoW commit.
//   CLASS-10: A Class2 object can revert to Class1 via "freeze" (snapshot).

use crate::fs::exofs::core::error::ExofsError;
use crate::fs::exofs::core::object_kind::ObjectKind;
use crate::fs::exofs::core::types::{BlobId, EpochId, Extent};
use core::fmt;

// ─────────────────────────────────────────────────────────────────────────────
// ObjectClass
// ─────────────────────────────────────────────────────────────────────────────

// ─────────────────────────────────────────────────────────────────────────────
// ObjectClass
// ─────────────────────────────────────────────────────────────────────────────

/// Class of an ExoFS logical object.
///
/// Class1: immutable, content-addressed, ObjectId derived from content.
/// Class2: mutable via Copy-on-Write, ObjectId stable for life.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ObjectClass {
    /// Immutable content-addressed object (ObjectId = Blake3(blob_id||cap)).
    /// - Never modifiable after creation.
    /// - Stable and unique BlobId for this exact content.
    /// - Reused via deduplication if an identical BlobId is detected.
    Class1 = 1,
    /// Mutable object via Copy-on-Write (ObjectId = stable monotonic counter).
    /// - Each write produces a new BlobId (the previous blob remains valid
    ///   until epoch GC).
    /// - The ObjectId stays constant across all mutations.
    Class2 = 2,
}

impl ObjectClass {
    /// Returns true if the object is immutable (Class 1).
    #[inline]
    pub fn is_immutable(self) -> bool {
        matches!(self, Self::Class1)
    }

    /// Returns true if the object supports CoW mutation (Class 2).
    #[inline]
    pub fn is_mutable(self) -> bool {
        matches!(self, Self::Class2)
    }

    /// Converts from on-disk byte. Returns None if unknown value.
    #[inline]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Class1),
            2 => Some(Self::Class2),
            _ => None,
        }
    }

    /// u8 representation for on-disk writes (rule ONDISK-01).
    #[inline]
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Default class for a given ObjectKind.
    ///
    /// | Kind      | Default class     | Reason                       |
    /// |-----------|-------------------|------------------------------|
    /// | PathIndex | Class2            | Rule CLASS-03                |
    /// | Secret    | Class1            | Rule CLASS-04                |
    /// | Relation  | Class1            | Rule CLASS-07                |
    /// | Others    | Class1            | Content-addressed by default |
    #[inline]
    pub fn default_for_kind(kind: ObjectKind) -> Self {
        match kind {
            ObjectKind::PathIndex => Self::Class2,
            _ => Self::Class1,
        }
    }

    /// True if the class is fixed for this kind (can never change).
    ///
    /// PathIndex -> always Class2.
    /// Secret, Relation -> always Class1.
    pub fn is_forced_for_kind(kind: ObjectKind) -> bool {
        matches!(
            kind,
            ObjectKind::PathIndex | ObjectKind::Secret | ObjectKind::Relation
        )
    }

    /// True if the BlobId can be exposed in this class + kind.
    ///
    /// Rule CLASS-06 + SEC-07: BlobId never exposed for Secrets.
    #[inline]
    pub fn blob_id_visible(self, kind: ObjectKind) -> bool {
        !kind.is_secret()
    }

    /// Checks whether this class is compatible with the requested operation.
    pub fn check_operation(self, op: ClassOperation) -> Result<(), ExofsError> {
        match (self, op) {
            (Self::Class1, ClassOperation::Write) => Err(ExofsError::WrongObjectClass),
            (Self::Class1, ClassOperation::Truncate) => Err(ExofsError::WrongObjectClass),
            (Self::Class1, ClassOperation::Extend) => Err(ExofsError::WrongObjectClass),
            (Self::Class1, ClassOperation::SetMeta) => Err(ExofsError::WrongObjectClass),
            (Self::Class1, ClassOperation::Freeze) => Err(ExofsError::WrongObjectClass),
            _ => Ok(()),
        }
    }

    /// Returns all operations allowed for this class.
    pub fn allowed_operations(self) -> &'static [ClassOperation] {
        match self {
            Self::Class1 => &[
                ClassOperation::Read,
                ClassOperation::Snapshot,
                ClassOperation::Delete,
                ClassOperation::StatMetadata,
                ClassOperation::InspectBlobId,
            ],
            Self::Class2 => &[
                ClassOperation::Read,
                ClassOperation::Write,
                ClassOperation::Truncate,
                ClassOperation::Extend,
                ClassOperation::SetMeta,
                ClassOperation::Snapshot,
                ClassOperation::Delete,
                ClassOperation::StatMetadata,
                ClassOperation::InspectBlobId,
                ClassOperation::Freeze,
            ],
        }
    }

    /// Returns the textual name of the class (for kernel logs).
    pub fn name(self) -> &'static str {
        match self {
            Self::Class1 => "Class1",
            Self::Class2 => "Class2",
        }
    }

    /// True if a transition from this class to `target` is possible.
    pub fn can_transition_to(self, target: Self) -> bool {
        self != target
    }

    /// Validates transition consistency, taking kind into account.
    pub fn validate_transition(
        self,
        target: Self,
        kind: ObjectKind,
    ) -> Result<ClassTransition, ExofsError> {
        if self == target {
            return Err(ExofsError::InvalidArgument);
        }
        if target == Self::Class1 && kind == ObjectKind::PathIndex {
            return Err(ExofsError::WrongObjectClass);
        }
        if target == Self::Class2 && kind == ObjectKind::Secret {
            return Err(ExofsError::WrongObjectClass);
        }
        if kind == ObjectKind::Relation {
            return Err(ExofsError::WrongObjectClass);
        }
        Ok(ClassTransition {
            from: self,
            to: target,
            reason: TransitionReason::Explicit,
        })
    }
}

impl fmt::Display for ObjectClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Class1 => write!(f, "Class1(immutable)"),
            Self::Class2 => write!(f, "Class2(CoW)"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ClassOperation — operations subject to class checks
// ─────────────────────────────────────────────────────────────────────────────

/// Operations subject to class verification.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClassOperation {
    /// Content read (always allowed).
    Read,
    /// Partial or full write (requires Class2).
    Write,
    /// Content truncation (requires Class2).
    Truncate,
    /// Content extension, append (requires Class2).
    Extend,
    /// Metadata update (requires Class2).
    SetMeta,
    /// Snapshot creation (allowed on both classes).
    Snapshot,
    /// Logical deletion (soft-delete).
    Delete,
    /// Metadata read (stat, kind, epoch...).
    StatMetadata,
    /// BlobId exposure (forbidden for Secrets — CLASS-06).
    InspectBlobId,
    /// Freeze a Class2 object -> Class1 (freeze / permanent snapshot).
    Freeze,
}

impl ClassOperation {
    /// True if this operation requires Class2.
    #[inline]
    pub fn requires_class2(self) -> bool {
        matches!(
            self,
            Self::Write | Self::Truncate | Self::Extend | Self::SetMeta | Self::Freeze
        )
    }

    /// True if this operation is read-only.
    #[inline]
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Read | Self::StatMetadata | Self::InspectBlobId)
    }

    /// Short description for kernel logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Truncate => "truncate",
            Self::Extend => "extend",
            Self::SetMeta => "setmeta",
            Self::Snapshot => "snapshot",
            Self::Delete => "delete",
            Self::StatMetadata => "stat",
            Self::InspectBlobId => "inspect_blobid",
            Self::Freeze => "freeze",
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ClassTransition — record of an approved class transition
// ─────────────────────────────────────────────────────────────────────────────

/// Validated class transition, returned by `validate_transition`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ClassTransition {
    pub from: ObjectClass,
    pub to: ObjectClass,
    pub reason: TransitionReason,
}

/// Reason for a class transition.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TransitionReason {
    /// Explicit promotion requested by the process.
    Explicit,
    /// Automatic promotion by the CoW engine (first write).
    CowAutoPromote,
    /// Freeze: Class2 -> Class1 during a snapshot.
    SnapshotFreeze,
    /// Recovery: class recomputed from on-disk.
    Recovery,
}

impl fmt::Display for ClassTransition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} → {} ({})",
            self.from.name(),
            self.to.name(),
            match self.reason {
                TransitionReason::Explicit => "explicit",
                TransitionReason::CowAutoPromote => "cow-auto",
                TransitionReason::SnapshotFreeze => "freeze",
                TransitionReason::Recovery => "recovery",
            }
        )
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CowPolicy — Copy-on-Write policy for Class2 objects
// ─────────────────────────────────────────────────────────────────────────────

/// CoW policy applied during a Class2 object mutation.
///
/// Invariant guarantees of every CoW (rule CLASS-08):
///   1. New BlobId = Blake3(new raw data) BEFORE compression.
///   2. Old BlobId remains valid until GC of the previous epoch.
///   3. Update is atomic at the epoch commit level.
///   4. Class2 ObjectId NEVER changes (rule CLASS-02).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CowPolicy {
    /// Full CoW: write an entire new P-Blob.
    /// Used when > 50% of the blob is modified.
    FullCopy,
    /// Partial CoW by Extent: only modified extent(s) are copied.
    /// Reduces write amplification for localized modifications.
    PartialExtent,
    /// Inline CoW: data fits inside the object structure itself.
    /// No new P-Blob allocated.
    Inline,
    /// Deferred CoW (lazy CoW): copy planned but not yet executed.
    /// Used during a snapshot to defer copying.
    Deferred,
}

impl CowPolicy {
    /// Human-readable description of the policy.
    pub fn name(self) -> &'static str {
        match self {
            Self::FullCopy => "full-copy",
            Self::PartialExtent => "partial-extent",
            Self::Inline => "inline",
            Self::Deferred => "deferred",
        }
    }

    /// True if a new P-Blob must be allocated with this policy.
    pub fn needs_new_blob(self) -> bool {
        matches!(self, Self::FullCopy | Self::PartialExtent)
    }

    /// True if this policy is compatible with deduplication.
    pub fn dedup_eligible(self) -> bool {
        matches!(self, Self::FullCopy | Self::PartialExtent)
    }
}

/// Inline-data threshold for CoW policy selection.
const COW_INLINE_MAX: u64 = crate::fs::exofs::core::constants::INLINE_DATA_MAX as u64;
/// Partial threshold: if delta/total < 20%, perform a partial CoW.
const COW_PARTIAL_PCT: u64 = 20;

/// Determines the optimal CoW policy from mutation metrics.
///
/// Algorithm:
///   total <= INLINE_DATA_MAX         -> Inline
///   (delta * 100 / total) < 20%      -> PartialExtent
///   otherwise                        -> FullCopy
pub fn choose_cow_policy(total_bytes: u64, modified_bytes: u64) -> CowPolicy {
    if total_bytes <= COW_INLINE_MAX {
        return CowPolicy::Inline;
    }
    if total_bytes > 0 {
        let pct = modified_bytes.saturating_mul(100) / total_bytes;
        if pct < COW_PARTIAL_PCT {
            return CowPolicy::PartialExtent;
        }
    }
    CowPolicy::FullCopy
}

/// Determines whether a deferred CoW is preferable.
///
/// Deferred CoW is selected when a snapshot has just been created
/// and no write has yet occurred in this new epoch.
pub fn should_defer_cow(snapshotted_in_current_epoch: bool, write_pending: bool) -> bool {
    snapshotted_in_current_epoch && !write_pending
}

// ─────────────────────────────────────────────────────────────────────────────
// CowContext — tracking of an ongoing CoW operation
// ─────────────────────────────────────────────────────────────────────────────

/// Context of an ongoing Copy-on-Write operation.
///
/// Stored temporarily in ObjectHeader for the duration of the write.
/// Cleared after epoch commit or rollback.
#[derive(Clone, Debug)]
pub struct CowContext {
    /// Object's BlobId before the mutation.
    pub old_blob_id: BlobId,
    /// Object's BlobId after the mutation.
    pub new_blob_id: Option<BlobId>,
    /// Epoch in which this CoW operation started.
    pub started_epoch: EpochId,
    /// Selected CoW policy.
    pub policy: CowPolicy,
    /// Modified extent (Some if PartialExtent, None if FullCopy/Inline).
    pub modified_extent: Option<Extent>,
    /// Total object size before mutation.
    pub total_bytes: u64,
    /// Number of modified bytes.
    pub modified_bytes: u64,
    /// Has the CoW been committed?
    pub committed: bool,
    /// Has the CoW been aborted?
    pub aborted: bool,
}

impl CowContext {
    /// Creates a new CoW context and selects the optimal policy.
    pub fn new(
        old_blob_id: BlobId,
        started_epoch: EpochId,
        total_bytes: u64,
        modified_bytes: u64,
        modified_extent: Option<Extent>,
    ) -> Self {
        let policy = choose_cow_policy(total_bytes, modified_bytes);
        Self {
            old_blob_id,
            new_blob_id: None,
            started_epoch,
            policy,
            modified_extent,
            total_bytes,
            modified_bytes,
            committed: false,
            aborted: false,
        }
    }

    /// Finalizes the CoW with the newly computed BlobId.
    ///
    /// RULE HASH-01: `new_blob_id` MUST have been computed on raw
    /// uncompressed data before calling this function.
    pub fn commit(&mut self, new_blob_id: BlobId) -> Result<(), ExofsError> {
        if self.committed || self.aborted {
            return Err(ExofsError::InvalidArgument);
        }
        if new_blob_id.is_zero() {
            return Err(ExofsError::InvalidArgument);
        }
        // New blob must differ from the old one (otherwise CoW is redundant).
        if new_blob_id.ct_eq(&self.old_blob_id) {
            return Err(ExofsError::InvalidArgument);
        }
        self.new_blob_id = Some(new_blob_id);
        self.committed = true;
        Ok(())
    }

    /// Aborts the CoW: the old BlobId remains active.
    pub fn rollback(&mut self) {
        self.new_blob_id = None;
        self.aborted = true;
    }

    /// Active BlobId (new if committed, old otherwise).
    pub fn active_blob_id(&self) -> &BlobId {
        if self.committed {
            self.new_blob_id.as_ref().unwrap_or(&self.old_blob_id)
        } else {
            &self.old_blob_id
        }
    }

    /// True if this context is awaiting commit or rollback.
    #[inline]
    pub fn is_pending(&self) -> bool {
        !self.committed && !self.aborted
    }

    /// True if the CoW modifies enough to justify dedup.
    pub fn dedup_eligible(&self) -> bool {
        self.policy.dedup_eligible() && self.modified_bytes > 0
    }

    /// Write amplification × 100 (avoids f64, rule ARITH-01).
    ///
    /// FullCopy -> total/modified × 100.
    /// PartialExtent -> 100 (≈1×).
    /// Inline / Deferred -> 0.
    pub fn write_amplification_x100(&self) -> u64 {
        if self.modified_bytes == 0 {
            return 0;
        }
        match self.policy {
            CowPolicy::FullCopy => self.total_bytes.saturating_mul(100) / self.modified_bytes,
            CowPolicy::PartialExtent => 100,
            CowPolicy::Inline | CowPolicy::Deferred => 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ClassConstraints — set of structural constraints for an object
// ─────────────────────────────────────────────────────────────────────────────

/// Class constraints applicable to an object (kind + class combined).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ClassConstraints {
    /// The class is fixed and can never change for this kind.
    pub class_fixed: bool,
    /// Class1 -> Class2 promotion is allowed.
    pub promotion_allowed: bool,
    /// Freezing (Class2 -> Class1) is allowed.
    pub freeze_allowed: bool,
    /// CoW mutations are allowed.
    pub cow_allowed: bool,
    /// BlobId can be exposed (non-Secret).
    pub blob_id_exposable: bool,
    /// Deduplication can be applied.
    pub dedup_allowed: bool,
    /// Compression can be applied.
    pub compress_allowed: bool,
}

impl ClassConstraints {
    /// Builds the constraints for a kind + class combination.
    pub fn for_kind_class(kind: ObjectKind, class: ObjectClass) -> Self {
        Self {
            class_fixed: ObjectClass::is_forced_for_kind(kind),
            promotion_allowed: can_promote_to_class2(class, kind),
            freeze_allowed: class == ObjectClass::Class2 && kind != ObjectKind::PathIndex,
            cow_allowed: class == ObjectClass::Class2,
            blob_id_exposable: !kind.is_secret(),
            dedup_allowed: kind.dedup_applicable(),
            compress_allowed: kind.compression_applicable(),
        }
    }

    /// True if all mutations are denied.
    pub fn is_fully_restricted(self) -> bool {
        !self.cow_allowed && !self.promotion_allowed && !self.freeze_allowed
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Public validation and decision functions
// ─────────────────────────────────────────────────────────────────────────────

/// Verifies class invariants for a given object (deserialization).
///
/// Returns `ExofsError::CorruptedStructure` if an invariant is violated.
pub fn validate_class_invariants(class: ObjectClass, kind: ObjectKind) -> Result<(), ExofsError> {
    // CLASS-03: PathIndex must be Class2.
    if kind == ObjectKind::PathIndex && class != ObjectClass::Class2 {
        return Err(ExofsError::CorruptedStructure);
    }
    // CLASS-04: Secret must be Class1.
    if kind == ObjectKind::Secret && class != ObjectClass::Class1 {
        return Err(ExofsError::CorruptedStructure);
    }
    // CLASS-07: Relation must be Class1.
    if kind == ObjectKind::Relation && class != ObjectClass::Class1 {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(())
}

/// True if the class + kind combination can undergo a Class1 -> Class2 promotion.
///
/// Conditions:
///   1. Object currently Class1.
///   2. Kind != PathIndex (already Class2).
///   3. Kind != Secret (security immutability).
///   4. Kind != Relation (semantic immutability).
pub fn can_promote_to_class2(class: ObjectClass, kind: ObjectKind) -> bool {
    class == ObjectClass::Class1
        && !matches!(
            kind,
            ObjectKind::PathIndex | ObjectKind::Secret | ObjectKind::Relation
        )
}

/// True if the object must remain Class1 regardless of mutation requests.
pub fn must_remain_class1(kind: ObjectKind) -> bool {
    matches!(kind, ObjectKind::Secret | ObjectKind::Relation)
}

/// Class an object will have after snapshot creation (always Class1).
pub fn class_after_snapshot(_current: ObjectClass) -> ObjectClass {
    ObjectClass::Class1
}

/// True if two objects of different classes can share a BlobId.
///
/// - Class1 + Class1 -> ALWAYS (deduplication).
/// - Class1 + Class2 -> TEMPORARILY allowed (pending CoW).
/// - Class2 + Class2 -> NEVER (CoW isolation).
pub fn can_share_blob(class_a: ObjectClass, class_b: ObjectClass) -> bool {
    !(class_a == ObjectClass::Class2 && class_b == ObjectClass::Class2)
}

/// Single entry point for checking class + kind + operation.
///
/// Centralizes all matrix logic to avoid inconsistencies.
pub fn class_operation_check(
    class: ObjectClass,
    kind: ObjectKind,
    op: ClassOperation,
) -> Result<(), ExofsError> {
    // 1. Structural class + kind invariants.
    validate_class_invariants(class, kind)?;
    // 2. Operation vs class.
    class.check_operation(op)?;
    // 3. Combined kind + op constraints.
    match (kind, op) {
        // CLASS-06 / SEC-07: Secret BlobId never exposed.
        (ObjectKind::Secret, ClassOperation::InspectBlobId) => {
            Err(ExofsError::SecretBlobIdLeakPrevented)
        }
        // CLASS-03: PathIndex cannot be frozen.
        (ObjectKind::PathIndex, ClassOperation::Freeze) => Err(ExofsError::WrongObjectClass),
        _ => Ok(()),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ClassTransition serialization / deserialization (recovery journal)
// ─────────────────────────────────────────────────────────────────────────────

/// Serializes a ClassTransition into 3 bytes for the on-disk journal.
///
/// Format: [from_u8 | to_u8 | reason_u8]
pub fn serialize_transition(t: &ClassTransition) -> [u8; 3] {
    [
        t.from.as_u8(),
        t.to.as_u8(),
        match t.reason {
            TransitionReason::Explicit => 0,
            TransitionReason::CowAutoPromote => 1,
            TransitionReason::SnapshotFreeze => 2,
            TransitionReason::Recovery => 3,
        },
    ]
}

/// Deserializes a ClassTransition from 3 on-disk bytes.
///
/// Returns `ExofsError::CorruptedStructure` if bytes are invalid.
pub fn deserialize_transition(b: [u8; 3]) -> Result<ClassTransition, ExofsError> {
    let from = ObjectClass::from_u8(b[0]).ok_or(ExofsError::CorruptedStructure)?;
    let to = ObjectClass::from_u8(b[1]).ok_or(ExofsError::CorruptedStructure)?;
    let reason = match b[2] {
        0 => TransitionReason::Explicit,
        1 => TransitionReason::CowAutoPromote,
        2 => TransitionReason::SnapshotFreeze,
        3 => TransitionReason::Recovery,
        _ => return Err(ExofsError::CorruptedStructure),
    };
    Ok(ClassTransition { from, to, reason })
}
