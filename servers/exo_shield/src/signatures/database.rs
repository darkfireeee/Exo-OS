//! # Signature Database — Static Threat Signature Storage
//!
//! no_std database with a static array of up to 256 entries.
//! Operations: add, pattern lookup, enable/disable, statistics.
//!
//! ## Rules
//! - NS-01: core::sync::atomic + spin only, no heap
//! - CAP-01: capacity check before any modification
//! - Zero stubs, zero TODOs, zero placeholders

use core::sync::atomic::{AtomicU32, Ordering};
use spin::Mutex;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of signatures in the database.
pub const MAX_SIGNATURES: usize = 256;

/// Maximum pattern size in bytes.
pub const PATTERN_SIZE: usize = 32;

// ── Severity ─────────────────────────────────────────────────────────────────

/// Severity level of a signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum Severity {
    Low = 0,
    Medium = 1,
    High = 2,
    Critical = 3,
}

impl Severity {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Severity::Low),
            1 => Some(Severity::Medium),
            2 => Some(Severity::High),
            3 => Some(Severity::Critical),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn weight(self) -> u32 {
        match self {
            Severity::Low => 1,
            Severity::Medium => 5,
            Severity::High => 15,
            Severity::Critical => 50,
        }
    }
}

// ── Category ─────────────────────────────────────────────────────────────────

/// Threat category associated with a signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum Category {
    Malware = 0,
    Exploit = 1,
    Backdoor = 2,
    Ransomware = 3,
    Spyware = 4,
    Rootkit = 5,
    Network = 6,
    Filesystem = 7,
    Memory = 8,
    Custom = 9,
}

impl Category {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Category::Malware),
            1 => Some(Category::Exploit),
            2 => Some(Category::Backdoor),
            3 => Some(Category::Ransomware),
            4 => Some(Category::Spyware),
            5 => Some(Category::Rootkit),
            6 => Some(Category::Network),
            7 => Some(Category::Filesystem),
            8 => Some(Category::Memory),
            9 => Some(Category::Custom),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Number of distinct categories.
pub const CATEGORY_COUNT: usize = 10;

// ── Signature entry ──────────────────────────────────────────────────────────

/// A signature in the database.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SignatureEntry {
    /// Unique signature identifier.
    pub id: u32,
    /// Binary signature pattern (zero-padded beyond pattern_len).
    pub pattern: [u8; PATTERN_SIZE],
    /// Actual pattern length (1..=32).
    pub pattern_len: u8,
    /// Severity level.
    pub severity: Severity,
    /// Threat category.
    pub category: Category,
    /// Whether the signature is enabled.
    pub enabled: bool,
    /// Reserved for alignment.
    _reserved: [u8; 2],
}

impl SignatureEntry {
    /// Creates an empty entry (disabled, null pattern).
    pub const fn empty() -> Self {
        Self {
            id: 0,
            pattern: [0u8; PATTERN_SIZE],
            pattern_len: 0,
            severity: Severity::Low,
            category: Category::Custom,
            enabled: false,
            _reserved: [0; 2],
        }
    }

    /// Creates a new entry with the given parameters.
    pub fn new(id: u32, pattern: &[u8], severity: Severity, category: Category) -> Self {
        let len = pattern.len().min(PATTERN_SIZE);
        let mut pat = [0u8; PATTERN_SIZE];
        pat[..len].copy_from_slice(&pattern[..len]);
        Self {
            id,
            pattern: pat,
            pattern_len: len as u8,
            severity,
            category,
            enabled: true,
            _reserved: [0; 2],
        }
    }

    /// Returns the slice of the actual pattern.
    pub fn pattern_slice(&self) -> &[u8] {
        let len = self.pattern_len as usize;
        if len == 0 || len > PATTERN_SIZE {
            &[]
        } else {
            &self.pattern[..len]
        }
    }

    /// Checks whether the entry is valid (pattern_len > 0 and id != 0).
    pub fn is_valid(&self) -> bool {
        self.id != 0 && self.pattern_len > 0 && (self.pattern_len as usize) <= PATTERN_SIZE
    }
}

// ── Statistics ───────────────────────────────────────────────────────────────

/// Statistics for the signature database.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SignatureStats {
    /// Total number of (valid) signatures.
    pub total: usize,
    /// Number of active signatures (valid + enabled).
    pub active: usize,
    /// Distribution by severity (index = Severity as usize).
    pub by_severity: [usize; 4],
    /// Distribution by category (index = Category as usize).
    pub by_category: [usize; CATEGORY_COUNT],
}

impl SignatureStats {
    pub const fn empty() -> Self {
        Self {
            total: 0,
            active: 0,
            by_severity: [0; 4],
            by_category: [0; CATEGORY_COUNT],
        }
    }
}

// ── Database ─────────────────────────────────────────────────────────────────

/// Signature database stored in a Mutex-protected static array.
static SIG_DB: Mutex<SignatureDatabaseInner> = Mutex::new(SignatureDatabaseInner::new());

/// Counter for the next signature ID.
static NEXT_SIG_ID: AtomicU32 = AtomicU32::new(1);

/// Number of active signatures (atomic cache).
static ACTIVE_SIG_COUNT: AtomicU32 = AtomicU32::new(0);

/// Internal database (without Mutex, accessed via SIG_DB).
#[repr(C)]
struct SignatureDatabaseInner {
    entries: [SignatureEntry; MAX_SIGNATURES],
    count: usize,
}

impl SignatureDatabaseInner {
    const fn new() -> Self {
        Self {
            entries: [SignatureEntry::empty(); MAX_SIGNATURES],
            count: 0,
        }
    }

    fn recompute_active_count(&self) {
        let mut active = 0u32;
        for i in 0..self.count.min(MAX_SIGNATURES) {
            if self.entries[i].is_valid() && self.entries[i].enabled {
                active += 1;
            }
        }
        ACTIVE_SIG_COUNT.store(active, Ordering::Release);
    }
}

/// Allocates a non-zero signature ID without wrapping to 0.
fn next_sig_id() -> u32 {
    loop {
        let cur = NEXT_SIG_ID.load(Ordering::Acquire);
        let id = if cur == 0 { 1 } else { cur };
        let next = if id == u32::MAX { 1 } else { id + 1 };
        if NEXT_SIG_ID
            .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return id;
        }
    }
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Adds a signature to the database.
///
/// # Returns
/// - The signature ID on success (non-zero).
/// - 0 if the database is full or the pattern is empty.
pub fn add_signature(pattern: &[u8], severity: Severity, category: Category) -> u32 {
    if pattern.is_empty() || pattern.len() > PATTERN_SIZE {
        return 0;
    }

    let mut db = SIG_DB.lock();

    // Check if the pattern already exists (duplicate) and track first freed slot.
    let plen = pattern.len();
    let mut free_slot: Option<usize> = None;
    for i in 0..db.count {
        let entry = &db.entries[i];
        if !entry.is_valid() {
            if free_slot.is_none() {
                free_slot = Some(i);
            }
            continue;
        }
        if entry.pattern_len as usize == plen && entry.pattern[..plen] == *pattern {
            return 0; // Duplicate rejected
        }
    }

    let slot = if let Some(s) = free_slot {
        s
    } else if db.count < MAX_SIGNATURES {
        let s = db.count;
        db.count += 1;
        s
    } else {
        return 0; // Truly full
    };

    let id = next_sig_id();
    db.entries[slot] = SignatureEntry::new(id, pattern, severity, category);
    db.recompute_active_count();
    id
}

/// Adds a signature with a specified ID (for restore/rollback).
///
/// # Returns
/// - The ID on success, 0 on failure.
pub fn add_signature_with_id(
    id: u32,
    pattern: &[u8],
    severity: Severity,
    category: Category,
    enabled: bool,
) -> u32 {
    if id == 0 || pattern.is_empty() || pattern.len() > PATTERN_SIZE {
        return 0;
    }

    let mut db = SIG_DB.lock();

    // Update existing entry with the same ID, or claim a free slot.
    let mut free_slot: Option<usize> = None;
    for i in 0..db.count {
        if db.entries[i].id == id {
            let mut entry = SignatureEntry::new(id, pattern, severity, category);
            entry.enabled = enabled;
            db.entries[i] = entry;
            db.recompute_active_count();
            return id;
        }
        if !db.entries[i].is_valid() && free_slot.is_none() {
            free_slot = Some(i);
        }
    }

    let slot = if let Some(s) = free_slot {
        s
    } else if db.count < MAX_SIGNATURES {
        let s = db.count;
        db.count += 1;
        s
    } else {
        return 0;
    };

    let mut entry = SignatureEntry::new(id, pattern, severity, category);
    entry.enabled = enabled;
    db.entries[slot] = entry;
    db.recompute_active_count();

    // Advance NEXT_SIG_ID past `id` without overflowing u32::MAX.
    if id < u32::MAX {
        loop {
            let current = NEXT_SIG_ID.load(Ordering::Acquire);
            if id >= current {
                if NEXT_SIG_ID
                    .compare_exchange(current, id + 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    break;
                }
            } else {
                break;
            }
        }
    }

    id
}

/// Searches for a signature by exact pattern.
///
/// # Returns
/// - The signature ID if found, 0 otherwise.
pub fn find_by_pattern(pattern: &[u8]) -> u32 {
    if pattern.is_empty() {
        return 0;
    }

    let db = SIG_DB.lock();
    let plen = pattern.len();

    for i in 0..db.count {
        let entry = &db.entries[i];
        if !entry.is_valid() {
            continue;
        }
        if entry.pattern_len as usize != plen {
            continue;
        }
        let mut match_found = true;
        for j in 0..plen {
            if entry.pattern[j] != pattern[j] {
                match_found = false;
                break;
            }
        }
        if match_found {
            return entry.id;
        }
    }

    0
}

/// Searches for a signature by its ID.
///
/// # Returns
/// - Some(SignatureEntry) if found, None otherwise.
pub fn get_by_id(id: u32) -> Option<SignatureEntry> {
    if id == 0 {
        return None;
    }

    let db = SIG_DB.lock();
    for i in 0..db.count {
        if db.entries[i].id == id {
            return Some(db.entries[i]);
        }
    }
    None
}

/// Enables a signature by its ID.
///
/// # Returns
/// - true if the signature was enabled, false if not found.
pub fn enable(id: u32) -> bool {
    if id == 0 {
        return false;
    }
    let mut db = SIG_DB.lock();
    for i in 0..db.count {
        if db.entries[i].id == id && db.entries[i].is_valid() {
            if !db.entries[i].enabled {
                db.entries[i].enabled = true;
                db.recompute_active_count();
            }
            return true;
        }
    }
    false
}

/// Disables a signature by its ID.
///
/// # Returns
/// - true if the signature was disabled, false if not found.
pub fn disable(id: u32) -> bool {
    if id == 0 {
        return false;
    }
    let mut db = SIG_DB.lock();
    for i in 0..db.count {
        if db.entries[i].id == id && db.entries[i].is_valid() {
            if db.entries[i].enabled {
                db.entries[i].enabled = false;
                db.recompute_active_count();
            }
            return true;
        }
    }
    false
}

/// Removes a signature by its ID (marks it as empty).
///
/// # Returns
/// - true if the signature was removed, false if not found.
pub fn remove_signature(id: u32) -> bool {
    if id == 0 {
        return false;
    }
    let mut db = SIG_DB.lock();
    for i in 0..db.count {
        if db.entries[i].id == id {
            db.entries[i] = SignatureEntry::empty();
            db.recompute_active_count();
            return true;
        }
    }
    false
}

/// Returns the signature database statistics.
pub fn get_stats() -> SignatureStats {
    let db = SIG_DB.lock();
    let mut stats = SignatureStats::empty();

    for i in 0..db.count {
        let entry = &db.entries[i];
        if !entry.is_valid() {
            continue;
        }
        stats.total += 1;
        if entry.enabled {
            stats.active += 1;
        }
        let sev_idx = entry.severity.as_u8() as usize;
        if sev_idx < 4 {
            stats.by_severity[sev_idx] += 1;
        }
        let cat_idx = entry.category.as_u8() as usize;
        if cat_idx < CATEGORY_COUNT {
            stats.by_category[cat_idx] += 1;
        }
    }

    stats
}

/// Returns the number of active signatures.
pub fn active_count() -> u32 {
    ACTIVE_SIG_COUNT.load(Ordering::Relaxed)
}

/// Iterates over all active signatures and applies the callback function.
///
/// The callback receives (index, &SignatureEntry). If the callback returns false,
/// iteration stops.
pub fn iter_active<F>(mut f: F)
where
    F: FnMut(usize, &SignatureEntry) -> bool,
{
    let db = SIG_DB.lock();
    let mut visited = 0usize;
    for i in 0..db.count {
        let entry = &db.entries[i];
        if entry.is_valid() && entry.enabled {
            if !f(i, entry) {
                return;
            }
            visited += 1;
        }
    }
    let _ = visited;
}

/// Iterates over ALL signatures (active or not) and applies the callback function.
pub fn iter_all<F>(mut f: F)
where
    F: FnMut(usize, &SignatureEntry) -> bool,
{
    let db = SIG_DB.lock();
    for i in 0..db.count {
        let entry = &db.entries[i];
        if entry.is_valid() {
            if !f(i, entry) {
                return;
            }
        }
    }
}

/// Captures a snapshot of all signatures (for rollback).
///
/// # Arguments
/// - `buffer`: destination array (must be at least MAX_SIGNATURES in size).
/// - `max_out`: maximum number of signatures to copy.
///
/// # Returns
/// The number of signatures copied.
pub fn snapshot(buffer: &mut [SignatureEntry], max_out: usize) -> usize {
    let db = SIG_DB.lock();
    let max_copy = max_out.min(buffer.len());
    let mut copied = 0usize;
    for i in 0..db.count.min(MAX_SIGNATURES) {
        if copied >= max_copy {
            break;
        }
        if db.entries[i].is_valid() {
            buffer[copied] = db.entries[i];
            copied += 1;
        }
    }
    copied
}

/// Restores a snapshot (replaces the entire database).
///
/// # Returns
/// The number of signatures restored.
pub fn restore(entries: &[SignatureEntry]) -> usize {
    let mut db = SIG_DB.lock();

    // Clear the database
    for i in 0..MAX_SIGNATURES {
        db.entries[i] = SignatureEntry::empty();
    }
    db.count = 0;

    let mut restored = 0usize;
    let mut max_id = 0u32;
    for entry in entries.iter() {
        if !entry.is_valid() {
            continue;
        }
        if db.count >= MAX_SIGNATURES {
            break;
        }
        let idx = db.count;
        db.entries[idx] = *entry;
        db.count += 1;
        restored += 1;
        if entry.id > max_id {
            max_id = entry.id;
        }
    }

    db.recompute_active_count();
    let next_id = if max_id == u32::MAX { 1 } else { max_id + 1 };
    NEXT_SIG_ID.store(next_id, Ordering::Release);
    restored
}

/// Initializes the signature database (called at startup).
pub fn database_init() {
    let mut db = SIG_DB.lock();
    for i in 0..MAX_SIGNATURES {
        db.entries[i] = SignatureEntry::empty();
    }
    db.count = 0;
    NEXT_SIG_ID.store(1, Ordering::Release);
    ACTIVE_SIG_COUNT.store(0, Ordering::Release);
}
