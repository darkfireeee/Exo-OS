// kernel/src/fs/exofs/storage/block_cache.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Block Cache — write-back LRU for frequent disk accesses
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// BlockCache keeps copies of recently read or written physical blocks in RAM.
// It operates in write-back mode: modified (dirty) blocks are flushed
// periodically to disk or on demand.
//
// Eviction policy: LRU (Least Recently Used).
// Configurable capacity at creation (in number of 4 KB blocks).
//
// Rules:
// - OOM-02   : try_reserve before every insertion.
// - ARITH-02 : checked_add for offsets.
// - LOCK-04  : SpinLock only during cache mutation.

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::storage::layout::BLOCK_SIZE;
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;
use crate::scheduler::sync::spinlock::SpinLock;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// CacheBlockState — state of a cached block
// ─────────────────────────────────────────────────────────────────────────────

/// State of a block in the cache.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CacheBlockState {
    /// Clean block (faithful copy of disk).
    Clean,
    /// Modified block (must be flushed before eviction).
    Dirty,
}

// ─────────────────────────────────────────────────────────────────────────────
// CacheBlock — cache entry
// ─────────────────────────────────────────────────────────────────────────────

/// Entry in the block cache.
pub(crate) struct CacheBlock {
    /// Disk offset of this block.
    offset: DiskOffset,
    /// Block contents (BLOCK_SIZE = 4096 bytes).
    data: Vec<u8>,
    /// State (clean or dirty).
    state: CacheBlockState,
    /// LRU counter: higher = more recently used.
    lru_tick: u64,
    /// Hit count on this block.
    hits: u32,
}

impl CacheBlock {
    fn new(offset: DiskOffset, data: Vec<u8>, lru_tick: u64) -> Self {
        Self {
            offset,
            data,
            state: CacheBlockState::Clean,
            lru_tick,
            hits: 0,
        }
    }

    fn touch(&mut self, tick: u64) {
        self.lru_tick = tick;
        self.hits = self.hits.saturating_add(1);
    }

    fn mark_dirty(&mut self) {
        self.state = CacheBlockState::Dirty;
    }

    fn mark_clean(&mut self) {
        self.state = CacheBlockState::Clean;
    }

    fn is_dirty(&self) -> bool {
        self.state == CacheBlockState::Dirty
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CacheState — internal state protected by SpinLock
// ─────────────────────────────────────────────────────────────────────────────

struct CacheState {
    entries: Vec<CacheBlock>,
    capacity: usize,
    tick: u64,
}

impl CacheState {
    fn new(capacity: usize) -> Self {
        Self {
            entries: Vec::new(),
            capacity,
            tick: 0,
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn find(&mut self, offset: DiskOffset) -> Option<&mut CacheBlock> {
        self.entries.iter_mut().find(|b| b.offset == offset)
    }

    #[allow(dead_code)]
    fn find_ref(&self, offset: DiskOffset) -> Option<&CacheBlock> {
        self.entries.iter().find(|b| b.offset == offset)
    }

    fn is_full(&self) -> bool {
        self.entries.len() >= self.capacity
    }

    /// Selects the LRU victim for eviction.
    /// Prefers clean blocks, otherwise picks the least recently used.
    fn lru_victim(&self) -> Option<usize> {
        if self.entries.is_empty() {
            return None;
        }

        // Look for a clean LRU block.
        let clean_victim = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, b)| !b.is_dirty())
            .min_by_key(|(_, b)| b.lru_tick);

        if let Some((i, _)) = clean_victim {
            return Some(i);
        }

        // All are dirty -> pick the dirty LRU.
        self.entries
            .iter()
            .enumerate()
            .min_by_key(|(_, b)| b.lru_tick)
            .map(|(i, _)| i)
    }

    /// Number of dirty blocks.
    fn dirty_count(&self) -> usize {
        self.entries.iter().filter(|b| b.is_dirty()).count()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlockCache
// ─────────────────────────────────────────────────────────────────────────────

/// Write-back LRU block cache for ExoFS.
pub struct BlockCache {
    state: SpinLock<CacheState>,
    // ── Statistics ─────────────────────────────────────────────────────────
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    flushes: AtomicU64,
    dirty_writes: AtomicU64,
}

impl BlockCache {
    // ── Constructor ──────────────────────────────────────────────────────────

    /// Creates a cache with a capacity of `capacity` blocks.
    pub fn new(capacity: usize) -> Self {
        Self {
            state: SpinLock::new(CacheState::new(capacity)),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            dirty_writes: AtomicU64::new(0),
        }
    }

    // ── Read ──────────────────────────────────────────────────────────────────

    /// Reads a block from cache or disk.
    ///
    /// `read_fn` is called only on a cache miss.
    pub fn read_block(
        &self,
        offset: DiskOffset,
        out_buf: &mut [u8],
        read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
    ) -> ExofsResult<usize> {
        if out_buf.len() < BLOCK_SIZE as usize {
            return Err(ExofsError::InvalidArgument);
        }

        // Cache lookup.
        {
            let mut st = self.state.lock();
            let tick = st.next_tick();
            if let Some(entry) = st.find(offset) {
                entry.touch(tick);
                out_buf[..BLOCK_SIZE as usize].copy_from_slice(&entry.data);
                drop(st);
                self.hits.fetch_add(1, Ordering::Relaxed);
                STORAGE_STATS.inc_cache_hit();
                return Ok(BLOCK_SIZE as usize);
            }
        }

        // Cache miss -> physical read.
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve(BLOCK_SIZE as usize)
            .map_err(|_| ExofsError::NoMemory)?;
        buf.resize(BLOCK_SIZE as usize, 0u8);

        let n = read_fn(offset, &mut buf)?;
        out_buf[..BLOCK_SIZE as usize].copy_from_slice(&buf[..BLOCK_SIZE as usize]);

        // Insert into the cache.
        self.insert_clean(offset, buf)?;

        self.misses.fetch_add(1, Ordering::Relaxed);
        STORAGE_STATS.inc_cache_miss();
        STORAGE_STATS.add_read(n as u64);

        Ok(n)
    }

    // ── Write ─────────────────────────────────────────────────────────────────

    /// Writes a block into the cache (dirty).
    ///
    /// The block is NOT immediately persisted — it will be flushed during a
    /// `flush_dirty()` call or upon eviction.
    ///
    /// # Rule WRITE-02: bytes_written verification is the caller's responsibility.
    pub fn write_block_dirty(&self, offset: DiskOffset, data: &[u8]) -> ExofsResult<()> {
        if data.len() != BLOCK_SIZE as usize {
            return Err(ExofsError::InvalidArgument);
        }

        let mut st = self.state.lock();
        let tick = st.next_tick();

        if let Some(entry) = st.find(offset) {
            // In-place update.
            entry.data.copy_from_slice(data);
            entry.mark_dirty();
            entry.touch(tick);
            self.dirty_writes.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }

        // New entry.
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve(BLOCK_SIZE as usize)
            .map_err(|_| ExofsError::NoMemory)?;
        buf.extend_from_slice(data);

        // Evict if full.
        if st.is_full() {
            self.evict_one(&mut st, None)?;
        }

        st.entries
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        let mut entry = CacheBlock::new(offset, buf, tick);
        entry.mark_dirty();
        st.entries.push(entry);

        self.dirty_writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Writes a block into the cache AND immediately to disk.
    pub fn write_block_sync(
        &self,
        offset: DiskOffset,
        data: &[u8],
        write_fn: &dyn Fn(&[u8], DiskOffset) -> ExofsResult<usize>,
    ) -> ExofsResult<usize> {
        self.write_block_dirty(offset, data)?;
        // Immediate flush.
        let n = write_fn(data, offset)?;
        // Mark clean on success.
        {
            let mut st = self.state.lock();
            if let Some(entry) = st.find(offset) {
                entry.mark_clean();
            }
        }
        STORAGE_STATS.add_write(n as u64);
        Ok(n)
    }

    // ── Flush ─────────────────────────────────────────────────────────────────

    /// Flushes all dirty blocks to disk.
    pub fn flush_dirty(
        &self,
        write_fn: &dyn Fn(&[u8], DiskOffset) -> ExofsResult<usize>,
    ) -> ExofsResult<u64> {
        let offsets_data: Vec<(DiskOffset, Vec<u8>)> = {
            let mut st = self.state.lock();
            let mut dirty = Vec::new();

            for entry in &mut st.entries {
                if entry.is_dirty() {
                    // Clone to write without holding the lock.
                    let data = entry.data.clone();
                    dirty.push((entry.offset, data));
                }
            }
            dirty
        };

        let mut flushed = 0u64;
        for (offset, data) in &offsets_data {
            match write_fn(data, *offset) {
                Ok(n) => {
                    // Mark clean.
                    let mut st = self.state.lock();
                    if let Some(entry) = st.find(*offset) {
                        entry.mark_clean();
                    }
                    self.flushes.fetch_add(1, Ordering::Relaxed);
                    STORAGE_STATS.inc_cache_flush();
                    STORAGE_STATS.add_write(n as u64);
                    flushed = flushed.saturating_add(1);
                }
                Err(_) => {
                    STORAGE_STATS.inc_io_error();
                }
            }
        }
        Ok(flushed)
    }

    // ── Invalidation ─────────────────────────────────────────────────────────

    /// Invalidates a block in the cache (forces re-read from disk).
    pub fn invalidate(&self, offset: DiskOffset) {
        let mut st = self.state.lock();
        if let Some(pos) = st.entries.iter().position(|b| b.offset == offset) {
            st.entries.swap_remove(pos);
        }
    }

    /// Invalidates all blocks in the cache.
    pub fn invalidate_all(&self) {
        let mut st = self.state.lock();
        st.entries.clear();
    }

    // ── Utilities ─────────────────────────────────────────────────────────────

    fn insert_clean(&self, offset: DiskOffset, data: Vec<u8>) -> ExofsResult<()> {
        let mut st = self.state.lock();
        let tick = st.next_tick();

        if st.is_full() {
            self.evict_one(&mut st, None)?;
        }

        st.entries
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        st.entries.push(CacheBlock::new(offset, data, tick));
        Ok(())
    }

    fn evict_one(
        &self,
        st: &mut CacheState,
        write_fn: Option<&dyn Fn(&[u8], DiskOffset) -> ExofsResult<usize>>,
    ) -> ExofsResult<()> {
        let victim_idx = if write_fn.is_some() {
            st.lru_victim()
        } else {
            // RULE FS-DIRTY: without a write_fn to flush to disk,
            // strictly forbidden to evict a dirty block to avoid data loss.
            st.entries
                .iter()
                .enumerate()
                .filter(|(_, b)| !b.is_dirty())
                .min_by_key(|(_, b)| b.lru_tick)
                .map(|(i, _)| i)
        };

        let victim_idx = match victim_idx {
            Some(i) => i,
            None => return Err(ExofsError::NoMemory),
        };

        let victim = &st.entries[victim_idx];
        if victim.is_dirty() {
            if let Some(wfn) = write_fn {
                let _ = wfn(&victim.data, victim.offset);
                STORAGE_STATS.inc_cache_flush();
            }
        }

        st.entries.swap_remove(victim_idx);
        self.evictions.fetch_add(1, Ordering::Relaxed);
        STORAGE_STATS.inc_cache_eviction();
        Ok(())
    }

    // ── Queries ──────────────────────────────────────────────────────────────

    pub fn hit_count(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
    pub fn miss_count(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
    pub fn eviction_count(&self) -> u64 {
        self.evictions.load(Ordering::Relaxed)
    }
    pub fn flush_count(&self) -> u64 {
        self.flushes.load(Ordering::Relaxed)
    }

    /// Hit rate percentage (0..=100).
    pub fn hit_rate_pct(&self) -> u64 {
        let h = self.hits.load(Ordering::Relaxed);
        let m = self.misses.load(Ordering::Relaxed);
        let t = h.saturating_add(m);
        if t == 0 {
            0
        } else {
            (h as u128 * 100 / t as u128) as u64
        }
    }

    pub fn dirty_count(&self) -> usize {
        self.state.lock().dirty_count()
    }
    pub fn cached_count(&self) -> usize {
        self.state.lock().entries.len()
    }
    pub fn capacity(&self) -> usize {
        self.state.lock().capacity
    }
    pub fn is_empty(&self) -> bool {
        self.state.lock().entries.is_empty()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    const BLK: usize = BLOCK_SIZE as usize;

    fn make_cache() -> BlockCache {
        BlockCache::new(8)
    }

    fn mock_read(_offset: DiskOffset, buf: &mut [u8]) -> ExofsResult<usize> {
        buf.fill(0xAB);
        Ok(buf.len())
    }

    fn mock_write(data: &[u8], _offset: DiskOffset) -> ExofsResult<usize> {
        Ok(data.len())
    }

    #[test]
    fn test_read_miss_then_hit() {
        let c = make_cache();
        let off = DiskOffset(4096);
        let mut buf = vec![0u8; BLK];

        c.read_block(off, &mut buf, &mock_read).test_unwrap();
        assert_eq!(c.miss_count(), 1);

        c.read_block(off, &mut buf, &mock_read).test_unwrap();
        assert_eq!(c.hit_count(), 1);
    }

    #[test]
    fn test_write_dirty_then_flush() {
        let c = make_cache();
        let off = DiskOffset(4096);
        let data = vec![0xFFu8; BLK];

        c.write_block_dirty(off, &data).test_unwrap();
        assert_eq!(c.dirty_count(), 1);

        c.flush_dirty(&mock_write).test_unwrap();
        assert_eq!(c.dirty_count(), 0);
        assert_eq!(c.flush_count(), 1);
    }

    #[test]
    fn test_invalidate() {
        let c = make_cache();
        let off = DiskOffset(4096);
        let mut buf = vec![0u8; BLK];
        c.read_block(off, &mut buf, &mock_read).test_unwrap();
        assert_eq!(c.cached_count(), 1);
        c.invalidate(off);
        assert_eq!(c.cached_count(), 0);
    }

    #[test]
    fn test_eviction_lru() {
        let c = BlockCache::new(2);
        let mut buf = vec![0u8; BLK];
        c.read_block(DiskOffset(0), &mut buf, &mock_read)
            .test_unwrap();
        c.read_block(DiskOffset(4096), &mut buf, &mock_read)
            .test_unwrap();
        // Cache full, 3rd read -> evict oldest.
        c.read_block(DiskOffset(8192), &mut buf, &mock_read)
            .test_unwrap();
        assert_eq!(c.cached_count(), 2);
        assert_eq!(c.eviction_count(), 1);
    }
}
