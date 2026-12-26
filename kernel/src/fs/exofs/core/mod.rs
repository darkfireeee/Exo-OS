// kernel/src/fs/exofs/core/mod.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// core/ — Fundamental ExoFS types — ZERO external dependencies
// ═══════════════════════════════════════════════════════════════════════════════
//
// This module contains ONLY pure types with no dependencies on the rest of the
// kernel (except core:: and alloc::). It is imported by all other ExoFS
// modules.

pub mod blob_id;
pub mod constants;
pub mod error;
pub mod flags;
pub mod rights;
pub mod types;
pub mod version;
// DAG-01: internal timestamping abstraction (replaces arch::time)

// ── Fundamental re-exports ────────────────────────────────────────────────────

pub use blob_id::{
    blake3_hash};

pub use constants::{
    EPOCH_MAX_OBJECTS,
    EPOCH_ROOT_MAGIC,
    EXOFS_MAGIC,
    FORMAT_VERSION_MAJOR};

pub use error::{ExofsError, ExofsResult};
pub use types::{
    BlobId, DiskOffset, EpochId, ObjectId};

// CRC32C module integrated in blob_id.rs

pub use flags::EpochFlags;
