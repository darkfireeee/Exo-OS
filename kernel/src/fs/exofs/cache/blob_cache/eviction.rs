//! What leaves when there is no room, and how much room there is.

use alloc::vec::Vec;

use core::sync::atomic::Ordering;

use super::super::cache_stats::CACHE_STATS;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::cache::BlobCache;

impl BlobCache {

    // ── Statistics ────────────────────────────────────────────────────────────

    pub fn used_bytes(&self) -> u64 {
        self.inner.lock().used
    }

    pub fn n_entries(&self) -> usize {
        self.inner.lock().map.len()
    }

    /// Returns the list of all `BlobId`s present in the cache.
    pub fn list_keys(&self) -> ExofsResult<Vec<BlobId>> {
        let inner = self.inner.lock();
        let mut keys = Vec::new();
        keys.try_reserve(inner.map.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for k in inner.map.keys() {
            keys.push(*k);
        }
        Ok(keys)
    }

    #[cfg(test)]
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
    #[cfg(test)]
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Relaxed)
    }

    /// Leaves most of the memory of a small machine to the programs: nothing takes pages back
    /// from the cache when memory runs out.
    pub fn limit_to_memory(&self, total_bytes: u64) {
        self.max_bytes.fetch_min(total_bytes / 4, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn hit_ratio_pct(&self) -> u64 {
        let h = self.hits();
        let m = self.misses();
        let t = h.wrapping_add(m);
        if t == 0 {
            0
        } else {
            h * 100 / t
        }
    }

    /// Evicts `n` candidate entries (coldest).
    #[cfg(test)]
    pub fn evict_n(&self, n: usize) -> u64 {
        let mut inner = self.inner.lock();
        let victims = inner.eviction.pick_eviction_candidates(n);
        let mut freed = 0u64;
        for id in &victims {
            if id.is_volatile() || inner.map.get(id).map(|e| e.dirty).unwrap_or(false) {
                continue;
            }
            if let Some(e) = inner.map.remove(id) {
                let sz = e.len();
                inner.eviction.remove(id);
                inner.used = inner.used.saturating_sub(sz);
                freed = freed.saturating_add(sz);
                CACHE_STATS.record_eviction(sz);
            }
        }
        freed
    }

    /// Evicts clean entries only.
    ///
    /// # Error
    /// Returns `Err(ExofsError::DirtyDataLoss(n))` if `n` dirty entries
    /// would be lost. Call `flush_dirty_to_disk()` before, or use
    /// `flush_all_force()` only in panic/emergency shutdown contexts.
    #[cfg(test)]
    pub fn evict_clean_only(&self) -> ExofsResult<()> {
        let mut inner = self.inner.lock();
        // The content of a pipe or a socket exists nowhere else.
        let dirty_count = inner.map.iter().filter(|(k, e)| e.dirty || k.is_volatile()).count();
        if dirty_count > 0 {
            return Err(ExofsError::DirtyDataLoss(dirty_count));
        }
        inner.map.clear();
        inner.used = 0;
        Ok(())
    }

    /// Historical compatibility: does not perform writeback.
    ///
    /// The precise name is `evict_clean_only()`. New callers should
    /// use it to avoid confusing eviction and disk persistence.
    #[cfg(test)]
    pub fn flush_all(&self) -> ExofsResult<()> {
        self.evict_clean_only()
    }

    /// Clears the cache without checking — ONLY for panic/emergency shutdown.
    ///
    /// # Semantic Safety
    /// Dirty entries are lost without writing to disk.
    /// Do not call outside of an unrecoverable shutdown context.
    #[cfg(test)]
    pub fn flush_all_force(&self) {
        let mut inner = self.inner.lock();
        let lost: u64 = inner
            .map
            .values()
            .filter(|e| e.dirty)
            .map(|e| e.len())
            .sum();
        if lost > 0 {
            CACHE_STATS.record_eviction(lost);
        }
        inner.map.clear();
        inner.used = 0;
    }
}
