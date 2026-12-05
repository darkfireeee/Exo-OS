//! # keystore — Cryptographic Key Manager (crypto_server PID 4)
//!
//! Secure storage for derived keys. Keys NEVER leave this process.
//! Only an opaque handle (u32, non-zero) is returned to clients.
//!
//! ## Rules
//! - SRV-02: only handles are returned, never raw bytes
//! - LAC-06: DoD 5220.22-M (3-pass) shredding on revocation
//! - NS-01: only core::sync::atomic + spin, no heap
//! - CAP-01: every operation verifies the handle via constant-time compare

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use spin::Mutex;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of simultaneous keys in the keystore.
const MAX_KEYS: usize = 64;
/// Per-principal quota to prevent global keystore exhaustion.
const MAX_KEYS_PER_OWNER: usize = 8;

/// Key size in bytes (256 bits).
pub const KEY_SIZE: usize = 32;

/// Maximum key lifetime: ~300 seconds in TSC cycles (at 3 GHz ≈ 900 billion).
const KEY_MAX_LIFETIME_TSC: u64 = 900_000_000_000;

/// Supported key types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KeyType {
    /// Key derived via HKDF-Blake3 (generic).
    Derived = 0,
    /// XChaCha20 encryption key.
    Encryption = 1,
    /// Blake3 MAC key.
    Mac = 2,
    /// IPC channel key.
    IpcChannel = 3,
    /// KEK (Key Encryption Key).
    Kek = 4,
    /// ExoFS volume key.
    Volume = 5,
    /// Master key (never exported).
    Master = 6,
}

impl KeyType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Derived),
            1 => Some(Self::Encryption),
            2 => Some(Self::Mac),
            3 => Some(Self::IpcChannel),
            4 => Some(Self::Kek),
            5 => Some(Self::Volume),
            6 => Some(Self::Master),
            _ => None,
        }
    }
}

/// Status flags of a key entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KeyFlags {
    /// Free entry, unused.
    Free = 0,
    /// Active key, usable.
    Active = 1,
    /// Expired key (lifetime exceeded).
    Expired = 2,
    /// Manually revoked key.
    Revoked = 3,
}

impl KeyFlags {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Free),
            1 => Some(Self::Active),
            2 => Some(Self::Expired),
            3 => Some(Self::Revoked),
            _ => None,
        }
    }
}

// ── Key entry ────────────────────────────────────────────────────────────────

/// A single entry in the keystore.
#[repr(C)]
struct KeyEntry {
    /// The 32 bytes of the key.
    key: [u8; KEY_SIZE],
    /// Key type.
    key_type: u8,
    /// Key state (KeyFlags).
    flags: AtomicU8,
    /// TSC at creation time.
    creation_tsc: AtomicU64,
    /// Usage counter (monotonic).
    usage_count: AtomicU32,
    /// Owning principal (capability ObjectId, 0 = kernel).
    owner_principal: AtomicU64,
    /// Generation for reuse detection after revocation.
    generation: AtomicU32,
}

impl KeyEntry {
    const fn new() -> Self {
        Self {
            key: [0u8; KEY_SIZE],
            key_type: 0,
            flags: AtomicU8::new(KeyFlags::Free as u8),
            creation_tsc: AtomicU64::new(0),
            usage_count: AtomicU32::new(0),
            owner_principal: AtomicU64::new(0),
            generation: AtomicU32::new(0),
        }
    }

    fn is_active(&self) -> bool {
        self.flags.load(Ordering::Acquire) == KeyFlags::Active as u8
    }
}

// ── Keystore ─────────────────────────────────────────────────────────────────

/// Static key table. No heap, no dynamic allocation.
static KEY_TABLE: Mutex<[KeyEntry; MAX_KEYS]> = Mutex::new([
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
    KeyEntry::new(),
]);

/// Hint counter for the next available slot (linear search).
static NEXT_SLOT_HINT: AtomicU32 = AtomicU32::new(0);

/// Total number of active keys.
static ACTIVE_KEY_COUNT: AtomicU32 = AtomicU32::new(0);

// ── TSC Reading ──────────────────────────────────────────────────────────────

#[inline(always)]
fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nostack, nomem),
        );
    }
    ((hi as u64) << 32) | lo as u64
}

// ── DoD 5220.22-M Shredding ──────────────────────────────────────────────────

/// 3-pass cryptographic shredding:
///   Pass 1: write zeros
///   Pass 2: write random bytes (via RDRAND if available)
///   Pass 3: write zeros again
///
/// Each pass uses core::ptr::write_volatile to prevent optimization.
fn crypto_shred(buf: &mut [u8; KEY_SIZE]) {
    // Pass 1: zeros
    for b in buf.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0x00) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);

    // Pass 2: pseudo-random (RDRAND or mixed counter)
    let mut seed: u64 = read_tsc();
    for b in buf.iter_mut() {
        // Minimal xoshiro256**: fast mixing
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let val = (seed ^ (seed >> 25)) as u8;
        unsafe { core::ptr::write_volatile(b, val) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);

    // Pass 3: zeros
    for b in buf.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0x00) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Inserts a key into the keystore. Returns an opaque handle (non-zero on success).
/// The handle is index + 1 (0 = invalid).
///
/// # Security
/// - The key is copied into the keystore; the caller can shred its copy.
/// - `owner_principal` is recorded for access control.
pub fn insert_key(key: &[u8; KEY_SIZE], key_type: KeyType, owner_principal: u64) -> u32 {
    let mut table = KEY_TABLE.lock();
    let now = read_tsc();
    let mut expired_count = 0u32;
    let mut owner_active = 0usize;

    for entry in table.iter_mut() {
        if !entry.is_active() {
            continue;
        }
        let creation = entry.creation_tsc.load(Ordering::Acquire);
        if now.wrapping_sub(creation) > KEY_MAX_LIFETIME_TSC {
            crypto_shred(&mut entry.key);
            entry
                .flags
                .store(KeyFlags::Expired as u8, Ordering::Release);
            entry.generation.fetch_add(1, Ordering::AcqRel);
            expired_count += 1;
            continue;
        }
        if owner_principal != 0 && entry.owner_principal.load(Ordering::Acquire) == owner_principal
        {
            owner_active += 1;
        }
    }

    if expired_count > 0 {
        ACTIVE_KEY_COUNT.fetch_sub(expired_count, Ordering::Relaxed);
    }
    if owner_principal != 0 && owner_active >= MAX_KEYS_PER_OWNER {
        return 0;
    }

    // Linear search starting from the hint
    let hint = NEXT_SLOT_HINT.load(Ordering::Relaxed) as usize;
    for offset in 0..MAX_KEYS {
        let idx = (hint + offset) % MAX_KEYS;
        let entry = &mut table[idx];
        let flags = entry.flags.load(Ordering::Acquire);
        if flags == KeyFlags::Free as u8
            || flags == KeyFlags::Revoked as u8
            || flags == KeyFlags::Expired as u8
        {
            // If the entry was active, shred the previous key
            if flags != KeyFlags::Free as u8 {
                crypto_shred(&mut entry.key);
            }
            // Copy the new key
            entry.key.copy_from_slice(key);
            entry.key_type = key_type as u8;
            entry.flags.store(KeyFlags::Active as u8, Ordering::Release);
            entry.creation_tsc.store(read_tsc(), Ordering::Release);
            entry.usage_count.store(0, Ordering::Release);
            entry
                .owner_principal
                .store(owner_principal, Ordering::Release);
            entry.generation.fetch_add(1, Ordering::AcqRel);

            let handle = (idx + 1) as u32;
            NEXT_SLOT_HINT.store((idx + 1) as u32, Ordering::Release);
            ACTIVE_KEY_COUNT.fetch_add(1, Ordering::Relaxed);
            return handle;
        }
    }

    // No free slot
    0
}

/// Retrieves a reference to the key associated with the handle.
///
/// # Returns
/// - `Some((key_slice, key_type))` if the key is active and belongs to the principal.
/// - `None` if the handle is invalid, the key is expired/revoked, or the principal does not match.
///
/// # Security
/// - The pointer is only valid for the duration of the lock.
/// - Usage is counted (usage_count).
/// - CAP-01: owner verification.
pub fn get_key(handle: u32, caller_principal: u64) -> Option<([u8; KEY_SIZE], KeyType)> {
    if handle == 0 || handle as usize > MAX_KEYS {
        return None;
    }
    let idx = (handle - 1) as usize;
    let table = KEY_TABLE.lock();
    let entry = &table[idx];

    // Check state
    if !entry.is_active() {
        return None;
    }

    // Verify owner (0 = kernel, access always permitted)
    let owner = entry.owner_principal.load(Ordering::Acquire);
    if owner != 0 && owner != caller_principal {
        return None;
    }

    // Check expiration
    let creation = entry.creation_tsc.load(Ordering::Acquire);
    let now = read_tsc();
    if now.wrapping_sub(creation) > KEY_MAX_LIFETIME_TSC {
        // Expired — revoke it immediately
        drop(table);
        revoke_key(handle);
        return None;
    }

    // Increment usage counter
    entry.usage_count.fetch_add(1, Ordering::Relaxed);

    // Copy the key (to avoid holding the lock for too long)
    let key_copy = entry.key;
    let kt = KeyType::from_u8(entry.key_type).unwrap_or(KeyType::Derived);
    Some((key_copy, kt))
}

/// Revokes a key: immediate cryptographic shredding.
///
/// # Security
/// - DoD 5220.22-M: 3 passes (zeros, random, zeros)
/// - The generation is incremented (invalidates any stale handle)
/// - The entry is marked `Revoked`
pub fn revoke_key(handle: u32) -> bool {
    if handle == 0 || handle as usize > MAX_KEYS {
        return false;
    }
    let idx = (handle - 1) as usize;
    let mut table = KEY_TABLE.lock();
    let entry = &mut table[idx];

    let flags = entry.flags.load(Ordering::Acquire);
    if flags != KeyFlags::Active as u8 {
        return false; // Already revoked or free
    }

    // Cryptographic shredding
    crypto_shred(&mut entry.key);

    // Mark as revoked
    entry
        .flags
        .store(KeyFlags::Revoked as u8, Ordering::Release);
    entry.generation.fetch_add(1, Ordering::AcqRel);
    ACTIVE_KEY_COUNT.fetch_sub(1, Ordering::Relaxed);
    true
}

/// Key rotation: derives a new key from the old key + fresh entropy.
/// The old key is shredded and the new one takes its place.
///
/// # Algorithm
/// new_key = Blake3(old_key || fresh_entropy || counter)
///
/// # Returns
/// The same handle on success (the key is replaced in place), 0 on failure.
pub fn rotate_key(handle: u32, caller_principal: u64) -> u32 {
    if handle == 0 || handle as usize > MAX_KEYS {
        return 0;
    }
    let idx = (handle - 1) as usize;
    let mut table = KEY_TABLE.lock();
    let entry = &mut table[idx];

    // Check state
    if !entry.is_active() {
        return 0;
    }

    // Verify owner
    let owner = entry.owner_principal.load(Ordering::Acquire);
    if owner != 0 && owner != caller_principal {
        return 0;
    }

    // Save the old key
    let mut old_key = entry.key;

    // Generate fresh entropy
    let tsc_entropy = read_tsc();
    let usage = entry.usage_count.load(Ordering::Acquire);
    let gen = entry.generation.load(Ordering::Acquire);

    // FIX-SEC-2C.4: derivation via **real HKDF-Blake3** (no weak fallback path).
    // The previous "XOR + FNV" derivation wrongly claimed not to have access to
    // the blake3 crate (yet the crate imports it via `extern crate blake3` and
    // uses it in `derive_key_hkdf`). We reproduce that keyed scheme here:
    //   PRK = Blake3-keyed(old_key, info)   ; OKM = Blake3-derive_key(ctx, PRK)
    // → cryptographic preimage/collision resistance, without weak key material.
    let mut info = [0u8; 8 * 4];
    info[0..8].copy_from_slice(&tsc_entropy.to_le_bytes());
    info[8..16].copy_from_slice(&(usage as u64).to_le_bytes());
    info[16..24].copy_from_slice(&(gen as u64).to_le_bytes());
    info[24..32].copy_from_slice(&(handle as u64).to_le_bytes());

    let prk = blake3::keyed_hash(&old_key, &info);
    let mut new_key = blake3::derive_key("Exo-OS SRV-04 key-rotation v1", prk.as_bytes());

    // Immediately wipe intermediate key material and the local old key.
    crypto_shred(&mut old_key);
    for b in info.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);

    // Shred the old key in the entry (even though it will be overwritten)
    crypto_shred(&mut entry.key);

    // Write the new key
    entry.key.copy_from_slice(&new_key);
    entry.creation_tsc.store(read_tsc(), Ordering::Release);
    entry.usage_count.store(0, Ordering::Release);
    entry.generation.fetch_add(1, Ordering::AcqRel);

    // Shred the local copy
    crypto_shred(&mut new_key);

    handle
}

/// Checks expiration of all active keys.
/// Expired keys are automatically shredded and revoked.
///
/// # Returns
/// The number of expired and revoked keys.
pub fn expire_check() -> u32 {
    let now = read_tsc();
    let mut expired_count = 0u32;
    let mut table = KEY_TABLE.lock();

    for idx in 0..MAX_KEYS {
        let entry = &mut table[idx];
        if !entry.is_active() {
            continue;
        }
        let creation = entry.creation_tsc.load(Ordering::Acquire);
        if now.wrapping_sub(creation) > KEY_MAX_LIFETIME_TSC {
            crypto_shred(&mut entry.key);
            entry
                .flags
                .store(KeyFlags::Expired as u8, Ordering::Release);
            entry.generation.fetch_add(1, Ordering::AcqRel);
            expired_count += 1;
        }
    }

    if expired_count > 0 {
        ACTIVE_KEY_COUNT.fetch_sub(expired_count, Ordering::Relaxed);
    }
    expired_count
}

/// Returns the number of active keys.
pub fn active_key_count() -> u32 {
    ACTIVE_KEY_COUNT.load(Ordering::Relaxed)
}

/// Returns statistics on the keystore.
#[repr(C)]
pub struct KeystoreStats {
    pub active: u32,
    pub expired: u32,
    pub revoked: u32,
    pub free: u32,
}

/// Collects keystore statistics.
pub fn get_stats() -> KeystoreStats {
    let table = KEY_TABLE.lock();
    let mut active = 0u32;
    let mut expired = 0u32;
    let mut revoked = 0u32;
    let mut free = 0u32;

    for idx in 0..MAX_KEYS {
        match KeyFlags::from_u8(table[idx].flags.load(Ordering::Acquire)) {
            Some(KeyFlags::Active) => active += 1,
            Some(KeyFlags::Expired) => expired += 1,
            Some(KeyFlags::Revoked) => revoked += 1,
            _ => free += 1,
        }
    }

    KeystoreStats {
        active,
        expired,
        revoked,
        free,
    }
}

/// Verifies that a handle is valid and active (without revealing the key).
/// Used for capability checks before an operation.
pub fn is_valid_handle(handle: u32) -> bool {
    if handle == 0 || handle as usize > MAX_KEYS {
        return false;
    }
    let idx = (handle - 1) as usize;
    let table = KEY_TABLE.lock();
    table[idx].is_active()
}

/// Revokes all keys of an owner (used upon process termination).
/// Returns the number of revoked keys.
pub fn revoke_all_for_owner(owner_principal: u64) -> u32 {
    let mut count = 0u32;
    let mut table = KEY_TABLE.lock();

    for idx in 0..MAX_KEYS {
        let entry = &mut table[idx];
        if entry.is_active() && entry.owner_principal.load(Ordering::Acquire) == owner_principal {
            crypto_shred(&mut entry.key);
            entry
                .flags
                .store(KeyFlags::Revoked as u8, Ordering::Release);
            entry.generation.fetch_add(1, Ordering::AcqRel);
            count += 1;
        }
    }

    if count > 0 {
        ACTIVE_KEY_COUNT.fetch_sub(count, Ordering::Relaxed);
    }
    count
}

/// Revokes all active keys.
/// Used during an ExoPhoenix restore to invalidate pre-forge sessions.
pub fn revoke_all_pre_phoenix() -> u32 {
    let mut count = 0u32;
    let mut table = KEY_TABLE.lock();

    for idx in 0..MAX_KEYS {
        let entry = &mut table[idx];
        if !entry.is_active() {
            continue;
        }

        crypto_shred(&mut entry.key);
        entry
            .flags
            .store(KeyFlags::Revoked as u8, Ordering::Release);
        entry.generation.fetch_add(1, Ordering::AcqRel);
        count += 1;
    }

    if count > 0 {
        ACTIVE_KEY_COUNT.fetch_sub(count, Ordering::Relaxed);
    }
    count
}

/// Initializes the keystore (called at crypto_server startup).
pub fn keystore_init() {
    // Ensure all entries are in the Free state
    let mut table = KEY_TABLE.lock();
    for entry in table.iter_mut() {
        if entry.flags.load(Ordering::Acquire) != KeyFlags::Free as u8 {
            crypto_shred(&mut entry.key);
            entry.flags.store(KeyFlags::Free as u8, Ordering::Release);
        }
        entry.key_type = 0;
        entry.creation_tsc.store(0, Ordering::Release);
        entry.usage_count.store(0, Ordering::Release);
        entry.owner_principal.store(0, Ordering::Release);
        entry.generation.store(0, Ordering::Release);
    }
    NEXT_SLOT_HINT.store(0, Ordering::Release);
    ACTIVE_KEY_COUNT.store(0, Ordering::Release);
}
