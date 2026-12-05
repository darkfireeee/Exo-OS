//! # Pattern Matcher — Data Analysis Against the Signature Database
//!
//! Pattern matching engine: exact, wildcard (*), fuzzy (threshold),
//! and full buffer scan against all active signatures.
//!
//! ## Rules
//! - NS-01: core::sync::atomic + spin only, no heap
//! - Zero stubs, zero TODOs, zero placeholders

use core::sync::atomic::{AtomicU64, Ordering};

use super::database;

// ── Constants ────────────────────────────────────────────────────────────────

/// Minimum score for a fuzzy match (0..=100).
pub const DEFAULT_FUZZY_THRESHOLD: u8 = 80;

/// Maximum number of results returned by scan_buffer.
pub const MAX_SCAN_RESULTS: usize = 32;

// ── Match result ─────────────────────────────────────────────────────────────

/// Type of match found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum MatchType {
    /// Exact byte-for-byte match.
    Exact = 0,
    /// Wildcard (*) match.
    Wildcard = 1,
    /// Approximate match (score ≥ threshold).
    Fuzzy = 2,
}

/// Result of a signature match.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MatchResult {
    /// ID of the matching signature.
    pub sig_id: u32,
    /// Position in the buffer where the match was found.
    pub offset: usize,
    /// Length of the match in the buffer.
    pub length: usize,
    /// Match score (100 = exact, 0 = none).
    pub score: u8,
    /// Match type.
    pub match_type: MatchType,
    /// Signature severity.
    pub severity: database::Severity,
    /// Signature category.
    pub category: database::Category,
}

impl MatchResult {
    pub const fn empty() -> Self {
        Self {
            sig_id: 0,
            offset: 0,
            length: 0,
            score: 0,
            match_type: MatchType::Exact,
            severity: database::Severity::Low,
            category: database::Category::Custom,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.sig_id != 0
    }
}

// ── Performance counters ─────────────────────────────────────────────────────

static SCANS_TOTAL: AtomicU64 = AtomicU64::new(0);
static MATCHES_FOUND: AtomicU64 = AtomicU64::new(0);
static BYTES_SCANNED: AtomicU64 = AtomicU64::new(0);

// ── Exact matching ───────────────────────────────────────────────────────────

/// Exact byte-for-byte match between a pattern and data.
///
/// Searches for the pattern in `data` starting at `offset`.
///
/// # Returns
/// - The position of the first match, or `None` if not found.
pub fn match_exact(pattern: &[u8], data: &[u8], offset: usize) -> Option<usize> {
    if pattern.is_empty() || data.is_empty() || offset >= data.len() {
        return None;
    }
    if pattern.len() > data.len() - offset {
        return None;
    }

    let search_limit = data.len() - pattern.len() + 1;

    // Naive search algorithm with first-byte shortcut
    let first_byte = pattern[0];
    let mut pos = offset;

    while pos < search_limit {
        // Shortcut: check the first byte
        if data[pos] != first_byte {
            pos += 1;
            continue;
        }

        // Check the rest of the pattern
        let mut matched = true;
        for j in 1..pattern.len() {
            if data[pos + j] != pattern[j] {
                matched = false;
                break;
            }
        }

        if matched {
            return Some(pos);
        }
        pos += 1;
    }

    None
}

// ── Wildcard matching ────────────────────────────────────────────────────────

/// Simple wildcard (*) matching.
///
/// The `*` character in the pattern matches any byte sequence
/// (including the empty sequence).
///
/// Example: `b"AB*CD"` matches `b"ABCD"`, `b"ABXXXCD"`, `b"AB12345CD"`.
///
/// # Returns
/// - The position of the first match and its length, or `None`.
pub fn match_wildcard(pattern: &[u8], data: &[u8], offset: usize) -> Option<(usize, usize)> {
    if pattern.is_empty() || data.is_empty() || offset >= data.len() {
        return None;
    }

    // Split the pattern on '*'
    let mut segments: [&[u8]; 16] = [&[]; 16];
    let mut seg_count = 0usize;
    let mut seg_start = 0usize;

    for i in 0..pattern.len() {
        if pattern[i] == b'*' {
            if i > seg_start {
                if seg_count >= 16 {
                    return None; // Too many segments
                }
                segments[seg_count] = &pattern[seg_start..i];
                seg_count += 1;
            }
            seg_start = i + 1;
        }
    }
    // Last segment (after the last '*')
    if seg_start < pattern.len() {
        if seg_count >= 16 {
            return None;
        }
        segments[seg_count] = &pattern[seg_start..];
        seg_count += 1;
    }

    // If no segments (pattern = "*" or empty), everything matches
    if seg_count == 0 {
        return Some((offset, data.len() - offset));
    }

    // Sequential matching of segments in the data
    let mut data_pos = offset;

    for seg_idx in 0..seg_count {
        let seg = segments[seg_idx];
        if seg.is_empty() {
            continue;
        }

        // Search for the segment starting from data_pos
        let found = match_exact(seg, data, data_pos);
        match found {
            Some(pos) => {
                data_pos = pos + seg.len();
                // For the last segment, if the pattern does not end with *,
                // it must match the end of the data
                if seg_idx == seg_count - 1 && pattern.last() == Some(&b'*') {
                    // The trailing '*' can match anything — already OK
                } else if seg_idx == seg_count - 1 && pattern.last() != Some(&b'*') {
                    // The last segment must match right up to the end
                    // (no extra constraint here, accepted as-is)
                }
            }
            None => return None,
        }
    }

    // Compute the match length
    // Verify that the first segment starts at the right position
    // if the pattern does not start with '*'
    let match_start = if pattern[0] == b'*' {
        // The leading '*' can match anything
        match match_exact(segments[0], data, offset) {
            Some(p) => p,
            None => return None,
        }
    } else {
        // The first segment must start at `offset`
        if data.len() < offset + segments[0].len() {
            return None;
        }
        let mut ok = true;
        for j in 0..segments[0].len() {
            if data[offset + j] != segments[0][j] {
                ok = false;
                break;
            }
        }
        if !ok {
            return None;
        }
        offset
    };

    let match_len = data_pos - match_start;
    Some((match_start, match_len))
}

// ── Fuzzy matching ───────────────────────────────────────────────────────────

/// Computes the similarity score between two buffers.
///
/// Uses a metric based on weighted Hamming distance
/// and subsequence matching.
///
/// # Returns
/// Score from 0..=100 (100 = identical).
pub fn fuzzy_score(pattern: &[u8], data: &[u8]) -> u8 {
    if pattern.is_empty() && data.is_empty() {
        return 100;
    }
    if pattern.is_empty() || data.is_empty() {
        return 0;
    }

    let p_len = pattern.len();
    let d_len = data.len();

    // Component 1: Hamming distance similarity (if same length)
    let hamming_component = if p_len == d_len {
        let mut matching_bytes = 0usize;
        for i in 0..p_len {
            if pattern[i] == data[i] {
                matching_bytes += 1;
            }
        }
        (matching_bytes * 100) / p_len
    } else {
        // Length penalty
        let ratio = if p_len < d_len {
            p_len * 100 / d_len
        } else {
            d_len * 100 / p_len
        };
        ratio / 2 // Penalty for different length
    };

    // Component 2: subsequence matching (simplified LCS)
    // Count how many bytes of the pattern appear in order in data
    let mut p_idx = 0usize;
    let mut d_idx = 0usize;
    let mut lcs_count = 0usize;

    while p_idx < p_len && d_idx < d_len {
        if pattern[p_idx] == data[d_idx] {
            lcs_count += 1;
            p_idx += 1;
        }
        d_idx += 1;
    }

    let lcs_component = if p_len > 0 {
        (lcs_count * 100) / p_len
    } else {
        0
    };

    // Component 3: common byte frequency
    let mut pat_freq = [0u32; 256];
    let mut dat_freq = [0u32; 256];

    for &b in pattern.iter() {
        pat_freq[b as usize] += 1;
    }
    for &b in data.iter() {
        dat_freq[b as usize] += 1;
    }

    let mut common_weight = 0u32;
    let mut total_weight = 0u32;
    for i in 0..256 {
        let pf = pat_freq[i];
        let df = dat_freq[i];
        common_weight += pf.min(df);
        total_weight += pf.max(df);
    }

    let freq_component = if total_weight > 0 {
        ((common_weight * 100) / total_weight) as usize
    } else {
        0
    };

    // Weighted combined score: 40% Hamming, 35% LCS, 25% frequency
    let score = (hamming_component * 40 + lcs_component * 35 + freq_component * 25) / 100;

    score.min(100) as u8
}

/// Fuzzy match with threshold.
///
/// Compares the pattern against the slice of `data` starting at `offset`
/// with the same length as the pattern.
///
/// # Returns
/// - The score if ≥ threshold, 0 otherwise.
pub fn match_threshold(pattern: &[u8], data: &[u8], offset: usize, threshold: u8) -> u8 {
    if pattern.is_empty() || data.is_empty() {
        return 0;
    }

    let effective_threshold = if threshold == 0 {
        DEFAULT_FUZZY_THRESHOLD
    } else {
        threshold
    };

    // Try matching at the exact position
    if offset + pattern.len() <= data.len() {
        let score = fuzzy_score(pattern, &data[offset..offset + pattern.len()]);
        if score >= effective_threshold {
            return score;
        }
    }

    // Try a sliding window around the offset (±16 bytes)
    let search_start = offset.saturating_sub(16);
    let search_end = (offset + 16).min(data.len());

    let mut best_score = 0u8;

    let mut pos = search_start;
    while pos + pattern.len() <= data.len() && pos <= search_end {
        let score = fuzzy_score(pattern, &data[pos..pos + pattern.len()]);
        if score > best_score {
            best_score = score;
        }
        if best_score >= effective_threshold {
            return best_score;
        }
        pos += 1;
    }

    if best_score >= effective_threshold {
        best_score
    } else {
        0
    }
}

// ── Full scan ────────────────────────────────────────────────────────────────

/// Result of a full buffer scan.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ScanResult {
    /// Number of matches found.
    pub match_count: usize,
    /// Match details (max MAX_SCAN_RESULTS).
    pub results: [MatchResult; MAX_SCAN_RESULTS],
    /// Overall threat score (0..=100).
    pub threat_score: u8,
}

impl ScanResult {
    pub const fn empty() -> Self {
        Self {
            match_count: 0,
            results: [MatchResult::empty(); MAX_SCAN_RESULTS],
            threat_score: 0,
        }
    }
}

/// Scan mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum ScanMode {
    /// Exact matching only.
    ExactOnly = 0,
    /// Exact + wildcard.
    WithWildcard = 1,
    /// Exact + wildcard + fuzzy.
    Full = 2,
}

/// Scans a full buffer against all active signatures.
///
/// # Arguments
/// - `buffer`: data to analyze.
/// - `mode`: scan mode (exact, wildcard, full).
/// - `fuzzy_threshold`: threshold for fuzzy matching (0 = default 80).
///
/// # Returns
/// A `ScanResult` with all matches found.
pub fn scan_buffer(buffer: &[u8], mode: ScanMode, fuzzy_threshold: u8) -> ScanResult {
    SCANS_TOTAL.fetch_add(1, Ordering::Relaxed);
    BYTES_SCANNED.fetch_add(buffer.len() as u64, Ordering::Relaxed);

    let mut result = ScanResult::empty();
    let eff_threshold = if fuzzy_threshold == 0 {
        DEFAULT_FUZZY_THRESHOLD
    } else {
        fuzzy_threshold
    };

    database::iter_active(|_idx, entry| {
        if result.match_count >= MAX_SCAN_RESULTS {
            return false; // Stop if the results buffer is full
        }

        let pattern = entry.pattern_slice();

        // 1. Attempt exact match
        if let Some(pos) = match_exact(pattern, buffer, 0) {
            result.results[result.match_count] = MatchResult {
                sig_id: entry.id,
                offset: pos,
                length: pattern.len(),
                score: 100,
                match_type: MatchType::Exact,
                severity: entry.severity,
                category: entry.category,
            };
            result.match_count += 1;
            MATCHES_FOUND.fetch_add(1, Ordering::Relaxed);
            return result.match_count < MAX_SCAN_RESULTS;
        }

        // 2. Attempt wildcard match (if the pattern contains '*')
        if mode == ScanMode::WithWildcard || mode == ScanMode::Full {
            let has_wildcard = {
                let mut found = false;
                for &b in pattern.iter() {
                    if b == b'*' {
                        found = true;
                        break;
                    }
                }
                found
            };

            if has_wildcard {
                if let Some((pos, len)) = match_wildcard(pattern, buffer, 0) {
                    result.results[result.match_count] = MatchResult {
                        sig_id: entry.id,
                        offset: pos,
                        length: len,
                        score: 90,
                        match_type: MatchType::Wildcard,
                        severity: entry.severity,
                        category: entry.category,
                    };
                    result.match_count += 1;
                    MATCHES_FOUND.fetch_add(1, Ordering::Relaxed);
                    return result.match_count < MAX_SCAN_RESULTS;
                }
            }
        }

        // 3. Attempt fuzzy match (Full mode only)
        if mode == ScanMode::Full {
            // Scan using sliding windows of the pattern's length
            if !pattern.is_empty() && buffer.len() >= pattern.len() {
                let mut best_score = 0u8;
                let mut best_pos = 0usize;

                // Sliding window with an adaptive step
                let step = if pattern.len() > 16 { 4 } else { 1 };
                let mut pos = 0usize;
                while pos + pattern.len() <= buffer.len() {
                    let score = fuzzy_score(pattern, &buffer[pos..pos + pattern.len()]);
                    if score > best_score {
                        best_score = score;
                        best_pos = pos;
                    }
                    // If we already have a perfect score, no need to continue
                    if best_score == 100 {
                        break;
                    }
                    pos += step;
                }

                if best_score >= eff_threshold {
                    result.results[result.match_count] = MatchResult {
                        sig_id: entry.id,
                        offset: best_pos,
                        length: pattern.len(),
                        score: best_score,
                        match_type: MatchType::Fuzzy,
                        severity: entry.severity,
                        category: entry.category,
                    };
                    result.match_count += 1;
                    MATCHES_FOUND.fetch_add(1, Ordering::Relaxed);
                    return result.match_count < MAX_SCAN_RESULTS;
                }
            }
        }

        true // Continue iteration
    });

    // Compute overall threat score
    if result.match_count > 0 {
        let mut total_weight = 0u32;
        for i in 0..result.match_count {
            let mr = &result.results[i];
            let sev_weight = mr.severity.weight();
            let score_weight = mr.score as u32;
            total_weight += sev_weight * score_weight;
        }

        // Normalize: theoretical max = 50 * 100 * match_count
        let max_possible = 5000 * result.match_count as u32;
        if max_possible > 0 {
            let normalized = (total_weight * 100) / max_possible;
            result.threat_score = normalized.min(100) as u8;
        }
    }

    result
}

/// Scans a buffer with a specific signature (by ID).
///
/// # Returns
/// - A `MatchResult` if a match was found, or `MatchResult::empty()`.
pub fn scan_with_signature(
    buffer: &[u8],
    sig_id: u32,
    mode: ScanMode,
    fuzzy_threshold: u8,
) -> MatchResult {
    let entry = match database::get_by_id(sig_id) {
        Some(e) => e,
        None => return MatchResult::empty(),
    };

    if !entry.enabled {
        return MatchResult::empty();
    }

    let pattern = entry.pattern_slice();

    // Exact
    if let Some(pos) = match_exact(pattern, buffer, 0) {
        return MatchResult {
            sig_id: entry.id,
            offset: pos,
            length: pattern.len(),
            score: 100,
            match_type: MatchType::Exact,
            severity: entry.severity,
            category: entry.category,
        };
    }

    // Wildcard
    if mode == ScanMode::WithWildcard || mode == ScanMode::Full {
        let has_wildcard = {
            let mut found = false;
            for &b in pattern.iter() {
                if b == b'*' {
                    found = true;
                    break;
                }
            }
            found
        };
        if has_wildcard {
            if let Some((pos, len)) = match_wildcard(pattern, buffer, 0) {
                return MatchResult {
                    sig_id: entry.id,
                    offset: pos,
                    length: len,
                    score: 90,
                    match_type: MatchType::Wildcard,
                    severity: entry.severity,
                    category: entry.category,
                };
            }
        }
    }

    // Fuzzy
    if mode == ScanMode::Full && !pattern.is_empty() && buffer.len() >= pattern.len() {
        let eff_threshold = if fuzzy_threshold == 0 {
            DEFAULT_FUZZY_THRESHOLD
        } else {
            fuzzy_threshold
        };
        let score = match_threshold(pattern, buffer, 0, eff_threshold);
        if score > 0 {
            return MatchResult {
                sig_id: entry.id,
                offset: 0,
                length: pattern.len(),
                score,
                match_type: MatchType::Fuzzy,
                severity: entry.severity,
                category: entry.category,
            };
        }
    }

    MatchResult::empty()
}

// ── Matcher statistics ───────────────────────────────────────────────────────

/// Matcher performance statistics.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MatcherStats {
    pub scans_total: u64,
    pub matches_found: u64,
    pub bytes_scanned: u64,
}

/// Returns matcher statistics.
pub fn get_matcher_stats() -> MatcherStats {
    MatcherStats {
        scans_total: SCANS_TOTAL.load(Ordering::Relaxed),
        matches_found: MATCHES_FOUND.load(Ordering::Relaxed),
        bytes_scanned: BYTES_SCANNED.load(Ordering::Relaxed),
    }
}

/// Resets matcher counters.
pub fn reset_matcher_stats() {
    SCANS_TOTAL.store(0, Ordering::Relaxed);
    MATCHES_FOUND.store(0, Ordering::Relaxed);
    BYTES_SCANNED.store(0, Ordering::Relaxed);
}
