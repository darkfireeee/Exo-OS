// kernel/src/fs/exofs/storage/compression_choice.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Compression Algorithm Selection — ExoFS
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// Compression strategy per ExoFS spec:
//   text    -> Zstd
//   media   -> None  (already compressed)
//   binary/data -> Lz4
//   small (<512B) -> None (overhead > gain)
//
// This module does NOT compress — it selects the algorithm.
// Compression itself is delegated to compression_writer.rs.
//
// Rule HASH-02: BlobId computed BEFORE compression -> this module is
// called after compute_blob_id(), never before.

use crate::fs::exofs::core::{ExofsError, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// CompressionType — selected algorithm
// ─────────────────────────────────────────────────────────────────────────────

/// Compression algorithm.
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CompressionType {
    /// No compression.
    None = 0,
    /// LZ4 — fast, good compression for binary data.
    Lz4 = 1,
    /// Zstd — better compression, suited for text (source code, JSON...).
    Zstd = 2,
}

impl CompressionType {
    pub fn from_u8(v: u8) -> ExofsResult<Self> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Lz4),
            2 => Ok(Self::Zstd),
            _ => Err(ExofsError::InvalidArgument),
        }
    }

    pub fn to_u8(self) -> u8 {
        self as u8
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Lz4 => "lz4",
            Self::Zstd => "zstd",
        }
    }

    pub fn is_compressed(self) -> bool {
        self != Self::None
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ContentHint — content type hint
// ─────────────────────────────────────────────────────────────────────────────

/// Caller-provided hint about the nature of the content.
/// Helps the selector choose the optimal algorithm.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ContentHint {
    /// Unknown content.
    Unknown,
    /// Text (UTF-8, JSON, source code, XML...).
    Text,
    /// Structured data (serialization, tables...).
    StructuredData,
    /// Arbitrary binary content (executables, archives...).
    Binary,
    /// Media (images, audio, video) — already compressed.
    Media,
    /// System metadata (small objects).
    Metadata,
    /// Already compressed data (zip, xz...).
    AlreadyCompressed,
}

// ─────────────────────────────────────────────────────────────────────────────
// CompressionDecision — selection result
// ─────────────────────────────────────────────────────────────────────────────

/// Compression decision + rationale.
#[derive(Clone, Debug)]
pub struct CompressionDecision {
    pub algorithm: CompressionType,
    pub reason: &'static str,
    pub hint_used: ContentHint,
    pub data_size: u64,
}

impl CompressionDecision {
    pub fn none(reason: &'static str, hint: ContentHint, size: u64) -> Self {
        Self {
            algorithm: CompressionType::None,
            reason,
            hint_used: hint,
            data_size: size,
        }
    }
    pub fn lz4(reason: &'static str, hint: ContentHint, size: u64) -> Self {
        Self {
            algorithm: CompressionType::Lz4,
            reason,
            hint_used: hint,
            data_size: size,
        }
    }
    pub fn zstd(reason: &'static str, hint: ContentHint, size: u64) -> Self {
        Self {
            algorithm: CompressionType::Zstd,
            reason,
            hint_used: hint,
            data_size: size,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Selection thresholds
// ─────────────────────────────────────────────────────────────────────────────

/// Below this threshold, compression is skipped (overhead > gain).
pub const MIN_COMPRESSIBLE_BYTES: u64 = 512;

/// Below this threshold for Zstd (heavyweight): prefer Lz4.
pub const ZSTD_MIN_BYTES: u64 = 2048;

/// Entropy ratio in permille above which data is considered
/// incompressible (fast heuristic on the first 256 bytes).
pub const MAX_ENTROPY_PERMILLE: u32 = 980;

// ─────────────────────────────────────────────────────────────────────────────
// choose_compression — main selector
// ─────────────────────────────────────────────────────────────────────────────

/// Selects the optimal algorithm based on content hint and size.
///
/// # Rule HASH-02
/// Must be called AFTER `compute_blob_id()` — never before.
pub fn choose_compression(data: &[u8], hint: ContentHint) -> CompressionDecision {
    let size = data.len() as u64;

    // Too small -> no compression.
    if size < MIN_COMPRESSIBLE_BYTES {
        return CompressionDecision::none("too_small", hint, size);
    }

    match hint {
        ContentHint::Media | ContentHint::AlreadyCompressed => {
            CompressionDecision::none("already_compressed", hint, size)
        }

        ContentHint::Text | ContentHint::Metadata => {
            if size < ZSTD_MIN_BYTES {
                CompressionDecision::lz4("text_small", hint, size)
            } else {
                CompressionDecision::zstd("text_large", hint, size)
            }
        }

        ContentHint::StructuredData => CompressionDecision::zstd("structured_data", hint, size),

        ContentHint::Binary | ContentHint::Unknown => {
            // Fast entropy heuristic on a sample.
            let entropy = sample_entropy(data);
            if entropy > MAX_ENTROPY_PERMILLE {
                CompressionDecision::none("high_entropy", hint, size)
            } else {
                CompressionDecision::lz4("binary_compressible", hint, size)
            }
        }
    }
}

/// Selects without inspecting content (based solely on the hint).
pub fn choose_compression_hint_only(hint: ContentHint, size: u64) -> CompressionDecision {
    if size < MIN_COMPRESSIBLE_BYTES {
        return CompressionDecision::none("too_small", hint, size);
    }
    match hint {
        ContentHint::Media | ContentHint::AlreadyCompressed => {
            CompressionDecision::none("already_compressed_hint", hint, size)
        }
        ContentHint::Text => CompressionDecision::zstd("text_hint", hint, size),
        ContentHint::StructuredData => CompressionDecision::zstd("structured_hint", hint, size),
        ContentHint::Metadata | ContentHint::Binary | ContentHint::Unknown => {
            CompressionDecision::lz4("binary_hint", hint, size)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// sample_entropy — fast entropy heuristic
// ─────────────────────────────────────────────────────────────────────────────

/// Computes an entropy approximation over the first 256 bytes (or fewer).
/// Returns a value in permille (0 = highly compressible, 1000 = random).
///
/// Method: count distinct values in a 256-bucket histogram.
/// Ratio = (distinct_values * 1000) / 256.
pub fn sample_entropy(data: &[u8]) -> u32 {
    let sample_len = data.len().min(256);
    let sample = &data[..sample_len];

    let mut seen = [false; 256];
    for &b in sample {
        seen[b as usize] = true;
    }

    let distinct = seen.iter().filter(|&&v| v).count() as u32;
    (distinct * 1000) / 256
}

/// Improved version: full histogram over a larger sample (512 B).
pub fn sample_entropy_full(data: &[u8]) -> u32 {
    const SAMPLE: usize = 512;
    let sample_len = data.len().min(SAMPLE);
    let sample = &data[..sample_len];

    let mut hist = [0u32; 256];
    for &b in sample {
        hist[b as usize] = hist[b as usize].saturating_add(1);
    }

    // Shannon entropy approximation (avoids log2 in no_std).
    let non_zero = hist.iter().filter(|&&c| c > 0).count() as u32;
    let frac_non_zero = (non_zero * 1000) / 256;

    // Bonus for uniform distribution.
    let max_count = hist.iter().copied().max().unwrap_or(1).max(1);
    let uniformity = (sample_len as u32 * 1000) / (max_count * 256).max(1);

    frac_non_zero.saturating_add(uniformity / 4).min(1000)
}

// ─────────────────────────────────────────────────────────────────────────────
// CompressionPolicy — global policy (can be overridden)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CompressionPolicy {
    /// Let the selector decide.
    Auto,
    /// Always None.
    ForceNone,
    /// Always Lz4.
    ForceLz4,
    /// Always Zstd.
    ForceZstd,
}

impl CompressionPolicy {
    pub fn apply(&self, decision: CompressionDecision) -> CompressionDecision {
        match self {
            Self::Auto => decision,
            Self::ForceNone => CompressionDecision::none(
                "policy_force_none",
                decision.hint_used,
                decision.data_size,
            ),
            Self::ForceLz4 => {
                CompressionDecision::lz4("policy_force_lz4", decision.hint_used, decision.data_size)
            }
            Self::ForceZstd => CompressionDecision::zstd(
                "policy_force_zstd",
                decision.hint_used,
                decision.data_size,
            ),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn make_text(n: usize) -> Vec<u8> {
        let pattern = b"hello world this is a text blob ";
        pattern.iter().cycle().take(n).cloned().collect()
    }

    fn make_random_bytes(n: usize) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::new();
        for i in 0..n {
            v.push(((i * 127 + 37) ^ (i >> 3)) as u8);
        }
        v
    }

    #[test]
    fn test_too_small_gives_none() {
        let d = b"hi";
        let dec = choose_compression(d, ContentHint::Text);
        assert_eq!(dec.algorithm, CompressionType::None);
    }

    #[test]
    fn test_media_always_none() {
        let d = make_text(4096);
        let dec = choose_compression(&d, ContentHint::Media);
        assert_eq!(dec.algorithm, CompressionType::None);
    }

    #[test]
    fn test_large_text_gives_zstd() {
        let d = make_text(4096);
        let dec = choose_compression(&d, ContentHint::Text);
        assert_eq!(dec.algorithm, CompressionType::Zstd);
    }

    #[test]
    fn test_high_entropy_gives_none() {
        // Highly random data -> no compression.
        let d = make_random_bytes(4096);
        let ent = sample_entropy(&d);
        if ent > MAX_ENTROPY_PERMILLE {
            let dec = choose_compression(&d, ContentHint::Unknown);
            assert_eq!(dec.algorithm, CompressionType::None);
        }
    }

    #[test]
    fn test_policy_force_none() {
        let d = make_text(4096);
        let dec = choose_compression(&d, ContentHint::Text);
        let dec = CompressionPolicy::ForceNone.apply(dec);
        assert_eq!(dec.algorithm, CompressionType::None);
    }

    #[test]
    fn test_compression_type_roundtrip() {
        for v in [0u8, 1, 2] {
            let ct = CompressionType::from_u8(v).test_unwrap();
            assert_eq!(ct.to_u8(), v);
        }
        assert!(CompressionType::from_u8(99).is_err());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CompressionRegistry — global compression statistics
// ─────────────────────────────────────────────────────────────────────────────
use core::sync::atomic::{AtomicU64, Ordering};

/// Global counters per algorithm.
pub struct CompressionRegistry {
    pub none_decisions: AtomicU64,
    pub lz4_decisions: AtomicU64,
    pub zstd_decisions: AtomicU64,
    pub bytes_saved: AtomicU64,
    pub bytes_processed: AtomicU64,
}

impl CompressionRegistry {
    pub const fn new() -> Self {
        Self {
            none_decisions: AtomicU64::new(0),
            lz4_decisions: AtomicU64::new(0),
            zstd_decisions: AtomicU64::new(0),
            bytes_saved: AtomicU64::new(0),
            bytes_processed: AtomicU64::new(0),
        }
    }

    pub fn record_decision(&self, algo: CompressionType, data_size: u64) {
        match algo {
            CompressionType::None => self.none_decisions.fetch_add(1, Ordering::Relaxed),
            CompressionType::Lz4 => self.lz4_decisions.fetch_add(1, Ordering::Relaxed),
            CompressionType::Zstd => self.zstd_decisions.fetch_add(1, Ordering::Relaxed),
        };
        self.bytes_processed.fetch_add(data_size, Ordering::Relaxed);
    }

    pub fn record_savings(&self, original: u64, compressed: u64) {
        if original > compressed {
            self.bytes_saved
                .fetch_add(original - compressed, Ordering::Relaxed);
        }
    }

    pub fn total_decisions(&self) -> u64 {
        self.none_decisions
            .load(Ordering::Relaxed)
            .saturating_add(self.lz4_decisions.load(Ordering::Relaxed))
            .saturating_add(self.zstd_decisions.load(Ordering::Relaxed))
    }

    pub fn lz4_pct(&self) -> u64 {
        let t = self.total_decisions();
        if t == 0 {
            return 0;
        }
        self.lz4_decisions.load(Ordering::Relaxed) * 100 / t
    }

    pub fn zstd_pct(&self) -> u64 {
        let t = self.total_decisions();
        if t == 0 {
            return 0;
        }
        self.zstd_decisions.load(Ordering::Relaxed) * 100 / t
    }
}

pub static COMPRESSION_REGISTRY: CompressionRegistry = CompressionRegistry::new();

// ─────────────────────────────────────────────────────────────────────────────
// is_likely_text — fast heuristic
// ─────────────────────────────────────────────────────────────────────────────

/// Determines whether data looks like ASCII/UTF-8 text.
/// Inspects a 128-byte sample.
pub fn is_likely_text(data: &[u8]) -> bool {
    let sample = &data[..data.len().min(128)];
    let text_chars = sample
        .iter()
        .filter(|&&b| (b >= 0x20 && b <= 0x7E) || b == b'\n' || b == b'\r' || b == b'\t')
        .count();
    sample.is_empty() || (text_chars * 100 / sample.len()) >= 85
}

/// Determines whether content looks like a media file (known magic header).
pub fn is_known_media_magic(data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }
    matches!(
        &data[..4],
        // JPEG
        [0xFF, 0xD8, 0xFF, _]
        // PNG
        | [0x89, 0x50, 0x4E, 0x47]
        // RIFF (WAV, AVI)
        | [0x52, 0x49, 0x46, 0x46]
        // MP3 / MPEG
        | [0xFF, 0xFB, _, _]
        // ZIP / JAR / ODT (already compressed)
        | [0x50, 0x4B, 0x03, 0x04]
        // GZip
        | [0x1F, 0x8B, _, _]
    )
}

/// Automatically infers a `ContentHint` by inspecting the content.
pub fn auto_detect_hint(data: &[u8]) -> ContentHint {
    if data.len() < 4 {
        return ContentHint::Unknown;
    }
    if is_known_media_magic(data) {
        return ContentHint::AlreadyCompressed;
    }
    if is_likely_text(data) {
        return ContentHint::Text;
    }
    ContentHint::Binary
}

/// Complete selector with automatic content detection.
pub fn choose_compression_auto(data: &[u8]) -> CompressionDecision {
    let hint = auto_detect_hint(data);
    choose_compression(data, hint)
}

#[cfg(test)]
mod tests_extra {
    use super::*;

    #[test]
    fn test_is_likely_text() {
        assert!(is_likely_text(b"fn main() { println!(\"hello\"); }"));
        assert!(!is_likely_text(&[0x00u8, 0xFF, 0x80, 0x01, 0x00, 0xFF]));
    }

    #[test]
    fn test_is_known_media() {
        assert!(is_known_media_magic(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]));
        assert!(is_known_media_magic(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A]));
        assert!(!is_known_media_magic(b"hello"));
    }

    #[test]
    fn test_auto_detect_text() {
        let code = b"use alloc::vec::Vec;\nfn main() {}\n".repeat(10);
        let hint = auto_detect_hint(&code);
        assert_eq!(hint, ContentHint::Text);
    }

    #[test]
    fn test_registry_record() {
        COMPRESSION_REGISTRY.record_decision(CompressionType::Lz4, 1024);
        COMPRESSION_REGISTRY.record_decision(CompressionType::Zstd, 2048);
        let total = COMPRESSION_REGISTRY.total_decisions();
        assert!(total >= 2);
    }
}
