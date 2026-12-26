//! # keystore — Cryptographic Key Manager (`crypto_server`, endpoint `4`)
//!
//! Secure in-memory storage for derived keys. Keys NEVER leave this process.
//! Only an opaque generation-tagged handle (`u32`, non-zero) is returned to clients.
//!
//! ## Rules
//! - SRV-02: only opaque handles are returned, never raw key bytes
//! - LAC-06: DoD 5220.22-M (3-pass) shredding on revocation or expiration
//! - NS-01: only `core::sync::atomic` + `spin`, zero heap allocation
//! - CAP-01: strict owner-principal isolation and ABA-safe generation checking

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use spin::Mutex;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of simultaneous keys in the keystore.
const MAX_KEYS: usize = 64;
/// Per-principal quota to prevent global keystore exhaustion.
const MAX_KEYS_PER_OWNER: usize = 8;

/// Key size in bytes (256 bits).
pub const KEY_SIZE: usize = 32;

/// Maximum key lifetime: ~300 seconds in TSC cycles (at 3 GHz ~= 900 billion).
const KEY_MAX_LIFETIME_TSC: u64 = 900_000_000_000;

/// Handle layout: `(generation_24bit << 8) | (slot_index + 1)`.
/// `generation_24bit` is strictly in `1..=HANDLE_GEN_MASK`, eliminating ABA reuse.
const HANDLE_SLOT_MASK: u32 = 0xFF;
const HANDLE_GEN_MASK: u32 = 0x00FF_FFFF;

/// Supported key types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KeyType {
    /// Key derived via keyed BLAKE3 KDF (generic).
    Derived = 0,
    /// XChaCha20-Poly1305 encryption key.
    Encryption = 1,
    /// BLAKE3 MAC key.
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

// ── Handle helpers ───────────────────────────────────────────────────────────

#[inline]
fn next_generation(current: u32) -> u32 {
    let next = (current.wrapping_add(1)) & HANDLE_GEN_MASK;
    if next == 0 {
        1
    } else {
        next
    }
}

#[inline]
fn encode_handle(idx: usize, gen: u32) -> u32 {
    debug_assert!(idx < MAX_KEYS);
    debug_assert!(gen != 0 && gen <= HANDLE_GEN_MASK);
    (gen << 8) | ((idx + 1) as u32)
}

#[inline]
fn decode_handle(handle: u32) -> Option<(usize, u32)> {
    let slot_num = (handle & HANDLE_SLOT_MASK) as usize;
    let gen = (handle >> 8) & HANDLE_GEN_MASK;
    if slot_num == 0 || slot_num > MAX_KEYS || gen == 0 {
        return None;
    }
    Some((slot_num - 1, gen))
}

#[inline]
fn dec_active_count(delta: u32) {
    if delta == 0 {
        return;
    }
    let _ = ACTIVE_KEY_COUNT.fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
        Some(cur.saturating_sub(delta))
    });
}

// ── Key entry ────────────────────────────────────────────────────────────────

/// A single entry in the keystore.
#[repr(C)]
struct KeyEntry {
    /// The 32 bytes of the key.
    key: [u8; KEY_SIZE],
    /// Key type.
    key_type: u8,
    /// Key state (`KeyFlags`).
    flags: AtomicU8,
    /// TSC at creation or last rotation.
    creation_tsc: AtomicU64,
    /// Usage counter (monotonic per key generation).
    usage_count: AtomicU32,
    /// Owning principal (authenticated PID for userspace, or Ring 0 capability token ObjectId).
    owner_principal: AtomicU64,
    /// 24-bit slot generation encoded into opaque handles (1..=0x00FF_FFFF).
    generation: AtomicU32,
    /// Monotonic in-place rotation counter mixed into rotation KDF info.
    rotation_count: AtomicU32,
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
            rotation_count: AtomicU32::new(0),
        }
    }

    fn is_active(&self) -> bool {
        self.flags.load(Ordering::Acquire) == KeyFlags::Active as u8
    }

    fn bump_generation(&self) -> u32 {
        let cur = self.generation.load(Ordering::Acquire);
        let next = next_generation(cur);
        self.generation.store(next, Ordering::Release);
        next
    }
}

// ── Keystore ─────────────────────────────────────────────────────────────────

/// Static key table. No heap, no dynamic allocation.
static KEY_TABLE: Mutex<[KeyEntry; MAX_KEYS]> = Mutex::new([const { KeyEntry::new() }; MAX_KEYS]);

/// Hint counter for the next available slot (linear search).
static NEXT_SLOT_HINT: AtomicU32 = AtomicU32::new(0);

/// Total number of active keys.
static ACTIVE_KEY_COUNT: AtomicU32 = AtomicU32::new(0);

// ── TSC Reading ──────────────────────────────────────────────────────────────

#[inline(always)]
fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: `rdtsc` is a read-only unprivileged x86_64 instruction with no memory side effects.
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
///   Pass 2: write pseudo-random bytes
///   Pass 3: write zeros again
///
/// Each pass uses `core::ptr::write_volatile` + `SeqCst` fence to prevent dead-store elimination.
fn crypto_shred(buf: &mut [u8; KEY_SIZE]) {
    // Pass 1: zeros
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, uniquely borrowed byte reference inside `buf`.
        unsafe { core::ptr::write_volatile(b, 0x00) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);

    // Pass 2: pseudo-random overwrite
    let mut seed: u64 = read_tsc();
    for b in buf.iter_mut() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let val = (seed ^ (seed >> 25)) as u8;
        // SAFETY: `b` is a valid, aligned, uniquely borrowed byte reference inside `buf`.
        unsafe { core::ptr::write_volatile(b, val) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);

    // Pass 3: zeros
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, uniquely borrowed byte reference inside `buf`.
        unsafe { core::ptr::write_volatile(b, 0x00) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Inserts a key into the keystore and returns an opaque generation-tagged handle
/// (`non-zero` on success, `0` if quota or capacity is exhausted).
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
            entry.owner_principal.store(0, Ordering::Release);
            entry.bump_generation();
            expired_count += 1;
            continue;
        }
        if entry.owner_principal.load(Ordering::Acquire) == owner_principal {
            owner_active += 1;
        }
    }

    dec_active_count(expired_count);
    if owner_active >= MAX_KEYS_PER_OWNER {
        return 0;
    }

    let hint = NEXT_SLOT_HINT.load(Ordering::Relaxed) as usize;
    for offset in 0..MAX_KEYS {
        let idx = (hint + offset) % MAX_KEYS;
        let entry = &mut table[idx];
        let flags = entry.flags.load(Ordering::Acquire);
        if flags == KeyFlags::Free as u8
            || flags == KeyFlags::Revoked as u8
            || flags == KeyFlags::Expired as u8
        {
            if flags != KeyFlags::Free as u8 {
                crypto_shred(&mut entry.key);
            }
            entry.key.copy_from_slice(key);
            entry.key_type = key_type as u8;
            entry.creation_tsc.store(now, Ordering::Release);
            entry.usage_count.store(0, Ordering::Release);
            entry.rotation_count.store(0, Ordering::Release);
            entry
                .owner_principal
                .store(owner_principal, Ordering::Release);
            let gen = entry.bump_generation();
            entry.flags.store(KeyFlags::Active as u8, Ordering::Release);

            let handle = encode_handle(idx, gen);
            NEXT_SLOT_HINT.store(((idx + 1) % MAX_KEYS) as u32, Ordering::Release);
            ACTIVE_KEY_COUNT.fetch_add(1, Ordering::AcqRel);
            return handle;
        }
    }

    0
}

/// Retrieves a copy of the key associated with `handle` iff it is active, unexpired,
/// matches the handle generation, and belongs strictly to `caller_principal`.
///
/// The caller MUST wipe the returned `[u8; KEY_SIZE]` immediately after use.
pub fn get_key(handle: u32, caller_principal: u64) -> Option<([u8; KEY_SIZE], KeyType)> {
    let (idx, expected_gen) = decode_handle(handle)?;
    let mut table = KEY_TABLE.lock();
    let entry = &mut table[idx];

    if !entry.is_active() || entry.generation.load(Ordering::Acquire) != expected_gen {
        return None;
    }

    // Strict owner isolation (no wildcard owner 0 bypass).
    let owner = entry.owner_principal.load(Ordering::Acquire);
    if owner != caller_principal {
        return None;
    }

    // Check expiration in place under the lock (eliminates unlock/relock TOCTOU).
    let creation = entry.creation_tsc.load(Ordering::Acquire);
    let now = read_tsc();
    if now.wrapping_sub(creation) > KEY_MAX_LIFETIME_TSC {
        crypto_shred(&mut entry.key);
        entry
            .flags
            .store(KeyFlags::Expired as u8, Ordering::Release);
        entry.owner_principal.store(0, Ordering::Release);
        entry.bump_generation();
        dec_active_count(1);
        return None;
    }

    entry.usage_count.fetch_add(1, Ordering::Relaxed);
    let key_copy = entry.key;
    let kt = KeyType::from_u8(entry.key_type).unwrap_or(KeyType::Derived);
    Some((key_copy, kt))
}

/// The owner of an active key. A program never meets the handle of a key that is not its own by accident: the
/// generation in the handle would have to be right.
pub fn owner_of(handle: u32) -> Option<u64> {
    let (idx, expected_gen) = decode_handle(handle)?;
    let table = KEY_TABLE.lock();
    let entry = &table[idx];
    let is_there = entry.is_active() && entry.generation.load(Ordering::Acquire) == expected_gen;
    is_there.then(|| entry.owner_principal.load(Ordering::Acquire))
}

/// Atomically revokes and shreds `handle` iff it is active, matches the handle generation,
/// and belongs strictly to `caller_principal`. Never copies secret key material onto the stack.
pub fn revoke_key_for_owner(handle: u32, caller_principal: u64) -> bool {
    let Some((idx, expected_gen)) = decode_handle(handle) else {
        return false;
    };
    let mut table = KEY_TABLE.lock();
    let entry = &mut table[idx];

    if !entry.is_active() || entry.generation.load(Ordering::Acquire) != expected_gen {
        return false;
    }
    if entry.owner_principal.load(Ordering::Acquire) != caller_principal {
        return false;
    }

    crypto_shred(&mut entry.key);
    entry
        .flags
        .store(KeyFlags::Revoked as u8, Ordering::Release);
    entry.owner_principal.store(0, Ordering::Release);
    entry.bump_generation();
    dec_active_count(1);
    true
}

/// Revokes a key unconditionally by generation-tagged handle (administrative / internal use).
pub fn revoke_key(handle: u32) -> bool {
    let Some((idx, expected_gen)) = decode_handle(handle) else {
        return false;
    };
    let mut table = KEY_TABLE.lock();
    let entry = &mut table[idx];

    if !entry.is_active() || entry.generation.load(Ordering::Acquire) != expected_gen {
        return false;
    }

    crypto_shred(&mut entry.key);
    entry
        .flags
        .store(KeyFlags::Revoked as u8, Ordering::Release);
    entry.owner_principal.store(0, Ordering::Release);
    entry.bump_generation();
    dec_active_count(1);
    true
}

/// In-place key rotation: derives a fresh key via keyed BLAKE3 from the old key,
/// kernel CSPRNG entropy, TSC, usage counter, and rotation counter.
///
/// Preserves the opaque handle while shredding the old key material in place.
/// Returns `handle` on success or `0` on failure (including CSPRNG failure).
pub fn rotate_key(handle: u32, caller_principal: u64) -> u32 {
    let Some((idx, expected_gen)) = decode_handle(handle) else {
        return 0;
    };

    let mut fresh_rand = [0u8; 32];
    if !crate::secure_random(&mut fresh_rand) {
        crate::wire::wipe_bytes(&mut fresh_rand);
        return 0;
    }

    let mut table = KEY_TABLE.lock();
    let entry = &mut table[idx];

    if !entry.is_active() || entry.generation.load(Ordering::Acquire) != expected_gen {
        crate::wire::wipe_bytes(&mut fresh_rand);
        return 0;
    }

    // Strict owner isolation (no wildcard owner 0 bypass).
    if entry.owner_principal.load(Ordering::Acquire) != caller_principal {
        crate::wire::wipe_bytes(&mut fresh_rand);
        return 0;
    }

    let now = read_tsc();
    let creation = entry.creation_tsc.load(Ordering::Acquire);
    if now.wrapping_sub(creation) > KEY_MAX_LIFETIME_TSC {
        crypto_shred(&mut entry.key);
        entry
            .flags
            .store(KeyFlags::Expired as u8, Ordering::Release);
        entry.owner_principal.store(0, Ordering::Release);
        entry.bump_generation();
        dec_active_count(1);
        crate::wire::wipe_bytes(&mut fresh_rand);
        return 0;
    }

    let mut old_key = entry.key;
    let usage = entry.usage_count.load(Ordering::Acquire);
    let rot = entry.rotation_count.fetch_add(1, Ordering::AcqRel);

    let mut info = [0u8; 64];
    info[0..32].copy_from_slice(&fresh_rand);
    info[32..40].copy_from_slice(&now.to_le_bytes());
    info[40..48].copy_from_slice(&(usage as u64).to_le_bytes());
    info[48..56].copy_from_slice(&(rot as u64).to_le_bytes());
    info[56..64].copy_from_slice(&(handle as u64).to_le_bytes());

    let mut prk = *blake3::keyed_hash(&old_key, &info).as_bytes();
    let mut new_key = blake3::derive_key("Exo-OS SRV-04 key-rotation v2", &prk);

    crypto_shred(&mut old_key);
    crypto_shred(&mut prk);
    crate::wire::wipe_bytes(&mut fresh_rand);
    crate::wire::wipe_bytes(&mut info);

    crypto_shred(&mut entry.key);
    entry.key.copy_from_slice(&new_key);
    entry.creation_tsc.store(read_tsc(), Ordering::Release);
    entry.usage_count.store(0, Ordering::Release);

    crypto_shred(&mut new_key);
    handle
}

/// Checks expiration of all active keys and shreds expired entries.
pub fn expire_check() -> u32 {
    let now = read_tsc();
    let mut expired_count = 0u32;
    let mut table = KEY_TABLE.lock();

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
            entry.owner_principal.store(0, Ordering::Release);
            entry.bump_generation();
            expired_count += 1;
        }
    }

    dec_active_count(expired_count);
    expired_count
}

/// Returns the number of active keys.
pub fn active_key_count() -> u32 {
    ACTIVE_KEY_COUNT.load(Ordering::Acquire)
}

/// Keystore slot statistics.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeystoreStats {
    pub active: u32,
    pub expired: u32,
    pub revoked: u32,
    pub free: u32,
}

/// Collects keystore statistics under lock.
pub fn get_stats() -> KeystoreStats {
    let table = KEY_TABLE.lock();
    let mut active = 0u32;
    let mut expired = 0u32;
    let mut revoked = 0u32;
    let mut free = 0u32;

    for entry in table.iter() {
        match KeyFlags::from_u8(entry.flags.load(Ordering::Acquire)) {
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

/// Verifies that a generation-tagged handle refers to an active slot.
pub fn is_valid_handle(handle: u32) -> bool {
    let Some((idx, expected_gen)) = decode_handle(handle) else {
        return false;
    };
    let table = KEY_TABLE.lock();
    let entry = &table[idx];
    entry.is_active() && entry.generation.load(Ordering::Acquire) == expected_gen
}

/// Revokes all active keys owned by `owner_principal`.
pub fn revoke_all_for_owner(owner_principal: u64) -> u32 {
    revoke_owners(&|owner| owner == owner_principal)
}

/// Revokes all active keys of these owners.
pub fn revoke_owners(is_theirs: &dyn Fn(u64) -> bool) -> u32 {
    let mut count = 0u32;
    let mut table = KEY_TABLE.lock();

    for entry in table.iter_mut() {
        if entry.is_active() && is_theirs(entry.owner_principal.load(Ordering::Acquire)) {
            crypto_shred(&mut entry.key);
            entry
                .flags
                .store(KeyFlags::Revoked as u8, Ordering::Release);
            entry.owner_principal.store(0, Ordering::Release);
            entry.bump_generation();
            count += 1;
        }
    }

    dec_active_count(count);
    count
}

/// Revokes and shreds all active keys during ExoPhoenix recovery (`PHOENIX_WAKE_ENTROPY`).
pub fn revoke_all_pre_phoenix() -> u32 {
    let mut count = 0u32;
    let mut table = KEY_TABLE.lock();

    for entry in table.iter_mut() {
        if !entry.is_active() {
            continue;
        }
        crypto_shred(&mut entry.key);
        entry
            .flags
            .store(KeyFlags::Revoked as u8, Ordering::Release);
        entry.owner_principal.store(0, Ordering::Release);
        entry.bump_generation();
        count += 1;
    }

    dec_active_count(count);
    count
}

/// Initializes or resets the keystore (called at `crypto_server` startup).
pub fn keystore_init() {
    let mut table = KEY_TABLE.lock();
    for entry in table.iter_mut() {
        if entry.flags.load(Ordering::Acquire) != KeyFlags::Free as u8 {
            crypto_shred(&mut entry.key);
            entry.flags.store(KeyFlags::Free as u8, Ordering::Release);
        }
        entry.key_type = 0;
        entry.creation_tsc.store(0, Ordering::Release);
        entry.usage_count.store(0, Ordering::Release);
        entry.rotation_count.store(0, Ordering::Release);
        entry.owner_principal.store(0, Ordering::Release);
        entry.generation.store(0, Ordering::Release);
    }
    NEXT_SLOT_HINT.store(0, Ordering::Release);
    ACTIVE_KEY_COUNT.store(0, Ordering::Release);
}
