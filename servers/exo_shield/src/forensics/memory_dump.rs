//! # memory_dump — Memory region dump storage & checksum verification
//!
//! Captures and stores memory region dumps for forensic analysis.
//! The dump storage is a static 64 KB buffer that holds up to 16
//! dump regions. Each region is tracked with its address, size,
//! PID, and a CRC-32 checksum for integrity verification.
//!
//! ## Constraints
//! - `#![no_std]` compatible: only `core::sync::atomic` + `spin`
//! - Static 64 KB storage buffer — no heap allocation
//! - CRC-32 checksum for tamper detection
//! - Maximum 16 dump regions tracked simultaneously

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

// ── Constants ─────────────────────────────────────────────────────────────────

/// Total size of the dump storage buffer in bytes.
pub const DUMP_STORAGE_SIZE: usize = 65536;

/// Maximum number of dump region descriptors.
const MAX_DUMP_REGIONS: usize = 16;

/// Maximum size of a single dump region (4 KB).
const MAX_REGION_SIZE: usize = 4096;

// ── Types ─────────────────────────────────────────────────────────────────────

/// Descriptor for a single memory dump region.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DumpRegion {
    /// PID of the process that owns the memory.
    pub pid: u32,
    /// Starting virtual address of the dump.
    pub addr: u64,
    /// Size of the dump in bytes.
    pub size: u32,
    /// Offset into the dump storage buffer.
    pub storage_offset: u32,
    /// CRC-32 checksum of the dump data.
    pub checksum: u32,
    /// Flags: bit 0 = valid, bit 1 = compressed (reserved).
    pub flags: u8,
    /// Dump reason: 0=manual, 1=overflow, 2=crash, 3=anomaly.
    pub reason: u8,
    /// Padding.
    pub _pad: [u8; 2],
    /// TSC timestamp of the dump.
    pub timestamp: u64,
}

impl Default for DumpRegion {
    fn default() -> Self {
        Self::empty()
    }
}

impl DumpRegion {
    pub const fn empty() -> Self {
        Self {
            pid: 0,
            addr: 0,
            size: 0,
            storage_offset: 0,
            checksum: 0,
            flags: 0,
            reason: 0,
            _pad: [0; 2],
            timestamp: 0,
        }
    }
}

/// Checksum verification result.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DumpChecksum {
    /// The stored checksum.
    pub stored: u32,
    /// The computed checksum.
    pub computed: u32,
    /// Whether the checksums match.
    pub valid: u8,
    /// Padding.
    pub _pad: [u8; 3],
}

impl Default for DumpChecksum {
    fn default() -> Self {
        Self {
            stored: 0,
            computed: 0,
            valid: 0,
            _pad: [0; 3],
        }
    }
}

/// Dump storage handle — provides typed access to the static buffer.
pub struct DumpStorage;

impl DumpStorage {
    /// Creates a new handle to the global dump storage.
    pub const fn new() -> Self {
        Self
    }

    /// Returns the total capacity of the dump storage in bytes.
    pub const fn capacity(&self) -> usize {
        DUMP_STORAGE_SIZE
    }

    /// Returns the number of bytes currently used.
    pub fn used(&self) -> usize {
        STORAGE_USED.load(Ordering::Acquire) as usize
    }

    /// Returns the number of bytes available.
    pub fn available(&self) -> usize {
        DUMP_STORAGE_SIZE.saturating_sub(self.used())
    }
}

// ── CRC-32 implementation ────────────────────────────────────────────────────

/// CRC-32 lookup table (IEEE 802.3 polynomial: 0xEDB88320).
static CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0usize;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Computes a CRC-32 checksum over the given data.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        let idx = ((crc ^ byte as u32) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC_TABLE[idx];
    }
    !crc
}

// ── TSC read ──────────────────────────────────────────────────────────────────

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

// ── Static storage ────────────────────────────────────────────────────────────

struct DumpStorageState {
    buffer: [u8; DUMP_STORAGE_SIZE],
    regions: [DumpRegion; MAX_DUMP_REGIONS],
    count: usize,
    used: usize,
}

impl DumpStorageState {
    const fn new() -> Self {
        Self {
            buffer: [0u8; DUMP_STORAGE_SIZE],
            regions: [const { DumpRegion::empty() }; MAX_DUMP_REGIONS],
            count: 0,
            used: 0,
        }
    }

    /// Removes region at `idx`, compacts the contiguous byte buffer, adjusts
    /// offsets of all subsequent regions, and compacts the descriptor array.
    fn remove_at(&mut self, idx: usize) -> bool {
        if idx >= self.count || (self.regions[idx].flags & 1) == 0 {
            return false;
        }
        let rm_offset = self.regions[idx].storage_offset as usize;
        let rm_size = self.regions[idx].size as usize;
        let rm_end = rm_offset.saturating_add(rm_size).min(self.used);
        let actual_rm = rm_end.saturating_sub(rm_offset);

        if rm_end < self.used {
            self.buffer.copy_within(rm_end..self.used, rm_offset);
        }
        let new_used = self.used.saturating_sub(actual_rm);
        self.buffer[new_used..self.used].fill(0);
        self.used = new_used;

        for i in 0..self.count {
            if i != idx && (self.regions[i].flags & 1) != 0 {
                let off = self.regions[i].storage_offset as usize;
                if off > rm_offset {
                    self.regions[i].storage_offset = off.saturating_sub(actual_rm) as u32;
                }
            }
        }

        // Shift descriptors down so active descriptors stay tightly packed in [0..count].
        for j in idx..self.count.saturating_sub(1) {
            self.regions[j] = self.regions[j + 1];
        }
        self.count = self.count.saturating_sub(1);
        self.regions[self.count] = DumpRegion::empty();
        true
    }

    /// Evicts the oldest region (minimum timestamp). Returns `false` if empty.
    fn evict_oldest(&mut self) -> bool {
        if self.count == 0 {
            return false;
        }
        let mut oldest_idx = 0usize;
        let mut oldest_tsc = u64::MAX;
        for i in 0..self.count {
            if (self.regions[i].flags & 1) != 0 && self.regions[i].timestamp <= oldest_tsc {
                oldest_tsc = self.regions[i].timestamp;
                oldest_idx = i;
            }
        }
        if self.remove_at(oldest_idx) {
            DUMPS_EVICTED.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }
}

/// Unified lock guarding both dump descriptors and the 64 KB byte storage
/// (eliminates TOCTOU races and nested lock ordering issues).
static DUMP_STATE: Mutex<DumpStorageState> = Mutex::new(DumpStorageState::new());

/// Number of active dump regions (mirrored for lock-free stats reads).
static DUMP_COUNT: AtomicU32 = AtomicU32::new(0);

/// Number of bytes used in the dump buffer (mirrored for lock-free stats reads).
static STORAGE_USED: AtomicU32 = AtomicU32::new(0);

/// Statistics.
static TOTAL_DUMPS: AtomicU64 = AtomicU64::new(0);
static CHECKSUM_FAILURES: AtomicU64 = AtomicU64::new(0);
static DUMPS_EVICTED: AtomicU64 = AtomicU64::new(0);

// ── Public API ────────────────────────────────────────────────────────────────

/// Stores a memory dump into the forensic storage buffer.
///
/// Copies `data` into the static buffer and creates a region descriptor
/// with a CRC-32 checksum. If either the 16-descriptor table or the 64 KB
/// byte storage is full, evicts oldest dumps until both fit.
///
/// Returns the dump region index (0–15) on success, or `0xFF` on failure.
pub fn store_dump(pid: u32, addr: u64, data: &[u8], reason: u8) -> u8 {
    let size = data.len().min(MAX_REGION_SIZE);
    if size == 0 {
        return 0xFF;
    }

    let checksum = crc32(&data[..size]);
    let now = read_tsc();

    let mut state = DUMP_STATE.lock();
    while state.count >= MAX_DUMP_REGIONS || state.used.saturating_add(size) > DUMP_STORAGE_SIZE {
        if !state.evict_oldest() {
            return 0xFF;
        }
    }

    let offset = state.used;
    state.buffer[offset..offset + size].copy_from_slice(&data[..size]);
    state.used += size;

    let idx = state.count;
    state.regions[idx] = DumpRegion {
        pid,
        addr,
        size: size as u32,
        storage_offset: offset as u32,
        checksum,
        flags: 1, // valid
        reason,
        _pad: [0; 2],
        timestamp: now,
    };
    state.count += 1;

    DUMP_COUNT.store(state.count as u32, Ordering::Release);
    STORAGE_USED.store(state.used as u32, Ordering::Release);
    TOTAL_DUMPS.fetch_add(1, Ordering::Relaxed);

    idx as u8
}

/// Retrieves a stored dump by region index.
///
/// Copies the dump data into `out_buf` and returns the region descriptor.
/// Returns `None` if the index is invalid or the region is not active.
pub fn retrieve_dump(region_idx: u8, out_buf: &mut [u8]) -> Option<DumpRegion> {
    let idx = region_idx as usize;
    if idx >= MAX_DUMP_REGIONS {
        return None;
    }

    let state = DUMP_STATE.lock();
    if idx >= state.count {
        return None;
    }
    let region = state.regions[idx];
    if region.flags & 1 == 0 {
        return None;
    }

    let size = region.size as usize;
    let src_start = region.storage_offset as usize;
    let copy_len = size.min(out_buf.len());
    if src_start.saturating_add(size) <= state.used {
        out_buf[..copy_len].copy_from_slice(&state.buffer[src_start..src_start + copy_len]);
    }

    Some(region)
}

/// Verifies the CRC-32 checksum of a stored dump region.
///
/// Reads the data from storage, recomputes the checksum, and compares
/// it with the stored value. Returns a `DumpChecksum` with the result.
pub fn verify_dump_checksum(region_idx: u8) -> DumpChecksum {
    let idx = region_idx as usize;
    if idx >= MAX_DUMP_REGIONS {
        return DumpChecksum::default();
    }

    let state = DUMP_STATE.lock();
    if idx >= state.count {
        return DumpChecksum::default();
    }
    let region = state.regions[idx];
    if region.flags & 1 == 0 {
        return DumpChecksum::default();
    }

    let size = region.size as usize;
    let offset = region.storage_offset as usize;
    let stored_checksum = region.checksum;
    let computed = if offset.saturating_add(size) <= state.used {
        crc32(&state.buffer[offset..offset + size])
    } else {
        0
    };
    drop(state);

    let valid = if stored_checksum == computed { 1 } else { 0 };
    if valid == 0 {
        CHECKSUM_FAILURES.fetch_add(1, Ordering::Relaxed);
    }

    DumpChecksum {
        stored: stored_checksum,
        computed,
        valid,
        _pad: [0; 3],
    }
}

/// Enumerates all active dump regions into a caller-provided buffer.
///
/// Returns the number of regions written.
pub fn enumerate_dumps(out: &mut [DumpRegion]) -> usize {
    let state = DUMP_STATE.lock();
    let mut written = 0usize;

    for i in 0..state.count.min(MAX_DUMP_REGIONS) {
        if state.regions[i].flags & 1 != 0 && written < out.len() {
            out[written] = state.regions[i];
            written += 1;
        }
    }
    written
}

/// Deletes a dump region by index, compacting the byte buffer and updating
/// offsets of remaining dumps so live dumps are never corrupted.
///
/// Returns `true` if the region was found and deleted.
pub fn delete_dump(region_idx: u8) -> bool {
    let idx = region_idx as usize;
    if idx >= MAX_DUMP_REGIONS {
        return false;
    }

    let mut state = DUMP_STATE.lock();
    if state.remove_at(idx) {
        DUMP_COUNT.store(state.count as u32, Ordering::Release);
        STORAGE_USED.store(state.used as u32, Ordering::Release);
        true
    } else {
        false
    }
}

/// Verifies all stored dump regions and returns the number of checksum failures.
pub fn verify_all_dumps() -> u32 {
    let state = DUMP_STATE.lock();
    let mut failures = 0u32;

    for i in 0..state.count.min(MAX_DUMP_REGIONS) {
        if state.regions[i].flags & 1 != 0 {
            let offset = state.regions[i].storage_offset as usize;
            let size = state.regions[i].size as usize;
            let stored = state.regions[i].checksum;

            if offset.saturating_add(size) > state.used {
                failures += 1;
                continue;
            }
            let computed = crc32(&state.buffer[offset..offset + size]);
            if stored != computed {
                failures += 1;
            }
        }
    }
    failures
}

/// Dump subsystem statistics.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DumpStats {
    pub total_dumps: u64,
    pub checksum_failures: u64,
    pub dumps_evicted: u64,
    pub active_regions: u32,
    pub storage_used: u32,
    pub storage_total: u32,
}

/// Collects dump statistics.
pub fn get_dump_stats() -> DumpStats {
    DumpStats {
        total_dumps: TOTAL_DUMPS.load(Ordering::Relaxed),
        checksum_failures: CHECKSUM_FAILURES.load(Ordering::Relaxed),
        dumps_evicted: DUMPS_EVICTED.load(Ordering::Relaxed),
        active_regions: DUMP_COUNT.load(Ordering::Relaxed),
        storage_used: STORAGE_USED.load(Ordering::Relaxed),
        storage_total: DUMP_STORAGE_SIZE as u32,
    }
}

/// Resets the memory dump subsystem and clears all retained regions and bytes.
pub fn memory_dump_init() {
    {
        let mut state = DUMP_STATE.lock();
        state.buffer.fill(0);
        state.regions.fill(DumpRegion::empty());
        state.count = 0;
        state.used = 0;
    }
    DUMP_COUNT.store(0, Ordering::Release);
    STORAGE_USED.store(0, Ordering::Release);
    TOTAL_DUMPS.store(0, Ordering::Release);
    CHECKSUM_FAILURES.store(0, Ordering::Release);
    DUMPS_EVICTED.store(0, Ordering::Release);
}
