// kernel/src/fs/exofs/core/constants.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS constants — Magic numbers, fixed disk offsets, operational limits
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════

// ─────────────────────────────────────────────────────────────────────────────
// Magic numbers
// ─────────────────────────────────────────────────────────────────────────────

/// On-disk ExoFS magic: "EXOF" in little-endian u32.
pub const EXOFS_MAGIC: u32 = 0x45584F46;

/// On-disk EpochRoot magic: "EPOC" in little-endian u32.
pub const EPOCH_ROOT_MAGIC: u32 = 0x45504F43;

// ─────────────────────────────────────────────────────────────────────────────
// Operational limits
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of objects modifiable in a single Epoch (rule EPOCH-05).
pub const EPOCH_MAX_OBJECTS: usize = 500;

/// ExoFS format major version.
pub const FORMAT_VERSION_MAJOR: u16 = 1;
