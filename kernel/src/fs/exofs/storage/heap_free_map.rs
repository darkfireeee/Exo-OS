// kernel/src/fs/exofs/storage/heap_free_map.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Heap Free-Block Map — bitmap in chunks of 64 blocks
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// Each bit of the bitmap represents a 4 KB block in the heap.
// Convention: 0 = free, 1 = occupied (consistent with standard allocators).
//
// Rules enforced:
// - OOM-02   : try_reserve(n) before every push/resize on Vec.
// - ARITH-02 : checked_add for block indices.
// - LOCK-04  : the map is protected externally by a SpinLock (in HeapAllocator).

use crate::fs::exofs::core::ExofsError;
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Number of blocks per bitmap word (u64 = 64 bits).
const BLOCKS_PER_WORD: u64 = 64;

// ─────────────────────────────────────────────────────────────────────────────
// FreeRun — contiguous sequence of free blocks
// ─────────────────────────────────────────────────────────────────────────────

/// Description of a contiguous sequence of free blocks.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FreeRun {
    /// Index of the first block (inclusive).
    pub start: u64,
    /// Number of blocks in the run.
    pub len: u64,
}

// ─────────────────────────────────────────────────────────────────────────────
// HeapFreeMap
// ─────────────────────────────────────────────────────────────────────────────

/// Bitmap describing the free/occupied state of each block in the heap.
///
/// Convention: bit 0 -> free block, bit 1 -> occupied block.
///
/// Size is fixed at creation (`total_blocks`).
/// Bits beyond `total_blocks` in the last word are always set to 1
/// so they are never selected as free.
pub struct HeapFreeMap {
    /// Array of bitmap words (u64 -> 64 blocks).
    bits: Vec<u64>,
    /// Total number of blocks represented.
    total_blocks: u64,
    /// Number of free blocks (updated on each mark_used/mark_free).
    free_count: u64,
    /// Highest known used block (approximate — scan optimization).
    high_water: u64,
}

impl HeapFreeMap {
    // ── Constructors ─────────────────────────────────────────────────────────

    /// Creates a map where all blocks are free.
    ///
    /// # Rule OOM-02: try_reserve before resize.
    pub fn new(total_blocks: u64) -> Result<Self, ExofsError> {
        if total_blocks == 0 {
            return Err(ExofsError::InvalidArgument);
        }
        let n_words = words_for_blocks(total_blocks);
        let mut bits: Vec<u64> = Vec::new();
        bits.try_reserve(n_words)
            .map_err(|_| ExofsError::NoMemory)?;
        bits.resize(n_words, 0u64);

        // Mask bits beyond total_blocks in the last word.
        let rem = total_blocks % BLOCKS_PER_WORD;
        if rem != 0 && n_words > 0 {
            let last_valid_mask = (1u64 << rem) - 1;
            bits[n_words - 1] = !last_valid_mask; // bits beyond = 1 (occupied)
        }

        Ok(Self {
            bits,
            total_blocks,
            free_count: total_blocks,
            high_water: 0,
        })
    }

    /// Creates a map where all blocks are occupied.
    ///
    /// Used to initialize before marking free blocks.
    pub fn new_full(total_blocks: u64) -> Result<Self, ExofsError> {
        if total_blocks == 0 {
            return Err(ExofsError::InvalidArgument);
        }
        let n_words = words_for_blocks(total_blocks);
        let mut bits: Vec<u64> = Vec::new();
        bits.try_reserve(n_words)
            .map_err(|_| ExofsError::NoMemory)?;
        bits.resize(n_words, u64::MAX); // all occupied

        Ok(Self {
            bits,
            total_blocks,
            free_count: 0,
            high_water: total_blocks.saturating_sub(1),
        })
    }

    // ── Queries ──────────────────────────────────────────────────────────────

    /// Returns `true` if `block` is free.
    #[inline]
    pub fn is_free(&self, block: u64) -> bool {
        if block >= self.total_blocks {
            return false;
        }
        let (word, bit) = word_bit(block);
        (self.bits[word] >> bit) & 1 == 0
    }

    /// Returns `true` if `block` is occupied.
    #[inline]
    pub fn is_used(&self, block: u64) -> bool {
        !self.is_free(block)
    }

    /// Number of free blocks.
    #[inline]
    pub fn free_blocks(&self) -> u64 {
        self.free_count
    }

    /// Number of occupied blocks.
    #[inline]
    pub fn used_blocks(&self) -> u64 {
        self.total_blocks.saturating_sub(self.free_count)
    }

    /// Total number of blocks.
    #[inline]
    pub fn total_blocks(&self) -> u64 {
        self.total_blocks
    }

    /// Usage ratio as a percentage (0..=100).
    pub fn used_pct(&self) -> u64 {
        if self.total_blocks == 0 {
            return 0;
        }
        (self.used_blocks() as u128 * 100 / self.total_blocks as u128) as u64
    }

    // ── Allocation (search) ───────────────────────────────────────────────────

    /// Searches for a run of `n` contiguous free blocks — first-fit algorithm.
    ///
    /// Returns the index of the first block in the run, or `None`.
    ///
    /// # Rule ARITH-02: checked_add for run_len.
    pub fn find_free_run(&self, n: u64) -> Option<u64> {
        if n == 0 || n > self.free_count {
            return None;
        }

        let mut run_start: u64 = 0;
        let mut run_len: u64 = 0;

        let n_words = self.bits.len();
        let mut word_idx = 0;

        while word_idx < n_words {
            let word = self.bits[word_idx];

            // Optimization: if the whole word is full, skip it.
            if word == u64::MAX {
                run_len = 0;
                word_idx += 1;
                continue;
            }

            // Bit-by-bit scan in this word.
            for bit in 0u64..BLOCKS_PER_WORD {
                let block = (word_idx as u64)
                    .checked_mul(BLOCKS_PER_WORD)
                    .and_then(|w| w.checked_add(bit))?;

                if block >= self.total_blocks {
                    return None;
                }

                if (word >> bit) & 1 == 0 {
                    // Free block.
                    if run_len == 0 {
                        run_start = block;
                    }
                    run_len = run_len.checked_add(1)?;
                    if run_len >= n {
                        return Some(run_start);
                    }
                } else {
                    // Occupied block — reset the run.
                    run_len = 0;
                }
            }
            word_idx += 1;
        }
        None
    }

    /// Searches for a run of `n` contiguous free blocks starting from `hint`.
    ///
    /// Tries from `hint` first, then from the beginning if not found.
    pub fn find_free_run_hint(&self, n: u64, hint: u64) -> Option<u64> {
        // Search from hint.
        if let Some(r) = self.find_free_run_from(n, hint) {
            return Some(r);
        }
        // Fallback from the beginning.
        if hint > 0 {
            self.find_free_run_from(n, 0)
        } else {
            None
        }
    }

    /// Searches for a run of `n` free blocks starting from `start_block`.
    fn find_free_run_from(&self, n: u64, start_block: u64) -> Option<u64> {
        let mut run_start = 0u64;
        let mut run_len = 0u64;

        for block in start_block..self.total_blocks {
            if self.is_free(block) {
                if run_len == 0 {
                    run_start = block;
                }
                run_len = run_len.checked_add(1)?;
                if run_len >= n {
                    return Some(run_start);
                }
            } else {
                run_len = 0;
            }
        }
        None
    }

    // ── Modification ──────────────────────────────────────────────────────────

    /// Marks `n` blocks starting at `start` as occupied.
    ///
    /// Returns the number of blocks actually marked (may be < n on bounds clamp).
    pub fn mark_used(&mut self, start: u64, n: u64) -> u64 {
        let mut marked = 0u64;
        let end = start.saturating_add(n).min(self.total_blocks);

        for block in start..end {
            let (word, bit) = word_bit(block);
            if self.bits[word] & (1 << bit) == 0 {
                // Was free -> mark occupied.
                self.bits[word] |= 1 << bit;
                self.free_count = self.free_count.saturating_sub(1);
            }
            marked = marked.saturating_add(1);

            // Update high_water.
            if block > self.high_water {
                self.high_water = block;
            }
        }
        marked
    }

    /// Marks `n` blocks starting at `start` as free.
    ///
    /// Returns the number of blocks actually freed.
    pub fn mark_free(&mut self, start: u64, n: u64) -> u64 {
        let mut freed = 0u64;
        let end = start.saturating_add(n).min(self.total_blocks);

        for block in start..end {
            let (word, bit) = word_bit(block);
            if self.bits[word] & (1 << bit) != 0 {
                // Was occupied -> mark free.
                self.bits[word] &= !(1 << bit);
                self.free_count = self.free_count.saturating_add(1);
            }
            freed = freed.saturating_add(1);
        }
        freed
    }

    /// Marks a single block as occupied.
    #[inline]
    pub fn mark_one_used(&mut self, block: u64) {
        self.mark_used(block, 1);
    }

    /// Marks a single block as free.
    #[inline]
    pub fn mark_one_free(&mut self, block: u64) {
        self.mark_free(block, 1);
    }

    // ── Analysis ──────────────────────────────────────────────────────────────

    /// Builds the list of free runs (OOM-02: try_reserve).
    pub fn free_runs(&self) -> Result<Vec<FreeRun>, ExofsError> {
        let mut runs: Vec<FreeRun> = Vec::new();
        let mut run_start = 0u64;
        let mut in_run = false;

        for block in 0..self.total_blocks {
            if self.is_free(block) {
                if !in_run {
                    run_start = block;
                    in_run = true;
                }
            } else if in_run {
                let len = block - run_start;
                runs.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                runs.push(FreeRun {
                    start: run_start,
                    len,
                });
                in_run = false;
            }
        }

        // Last active run.
        if in_run {
            runs.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
            runs.push(FreeRun {
                start: run_start,
                len: self.total_blocks - run_start,
            });
        }
        Ok(runs)
    }

    /// Number of free runs (useful for measuring fragmentation).
    pub fn free_run_count(&self) -> u64 {
        let mut count = 0u64;
        let mut in_run = false;

        for block in 0..self.total_blocks {
            if self.is_free(block) {
                if !in_run {
                    count += 1;
                    in_run = true;
                }
            } else {
                in_run = false;
            }
        }
        count
    }

    /// Length of the largest free run.
    pub fn largest_free_run(&self) -> u64 {
        let mut max_len = 0u64;
        let mut run_len = 0u64;

        for block in 0..self.total_blocks {
            if self.is_free(block) {
                run_len += 1;
                if run_len > max_len {
                    max_len = run_len;
                }
            } else {
                run_len = 0;
            }
        }
        max_len
    }

    /// Fragmentation rate: 0 = compact, 100 = heavily fragmented.
    pub fn fragmentation_pct(&self) -> u8 {
        if self.free_count == 0 {
            return 0;
        }
        let runs = self.free_run_count();
        if runs <= 1 {
            return 0;
        }
        // Fragmentation = (runs - 1) / free_count * 100.
        (((runs.saturating_sub(1)) as u128 * 100) / self.free_count as u128).min(100) as u8
    }

    /// Returns the high-water mark (highest known allocated block).
    #[inline]
    pub fn high_water(&self) -> u64 {
        self.high_water
    }

    // ── Persistence ───────────────────────────────────────────────────────────

    /// Returns a reference to the bitmap words slice.
    ///
    /// Used for persisting the bitmap to disk.
    #[inline]
    pub fn bitmap_words(&self) -> &[u64] {
        &self.bits
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Computes the number of u64 words required for `n` blocks.
#[inline]
fn words_for_blocks(n: u64) -> usize {
    ((n.saturating_add(BLOCKS_PER_WORD - 1)) / BLOCKS_PER_WORD) as usize
}

/// Returns (word_index, bit_index) for a block number.
#[inline]
fn word_bit(block: u64) -> (usize, u64) {
    ((block / BLOCKS_PER_WORD) as usize, block % BLOCKS_PER_WORD)
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_all_free() {
        let m = HeapFreeMap::new(128).test_unwrap();
        assert_eq!(m.free_blocks(), 128);
        assert!(m.is_free(0));
        assert!(m.is_free(127));
    }

    #[test]
    fn test_mark_used_and_free() {
        let mut m = HeapFreeMap::new(64).test_unwrap();
        m.mark_used(10, 5);
        assert_eq!(m.free_blocks(), 59);
        assert!(!m.is_free(10));
        assert!(!m.is_free(14));
        assert!(m.is_free(15));

        m.mark_free(12, 2);
        assert_eq!(m.free_blocks(), 61);
        assert!(m.is_free(12));
    }

    #[test]
    fn test_find_free_run() {
        let mut m = HeapFreeMap::new(64).test_unwrap();
        m.mark_used(0, 10);
        let run = m.find_free_run(5);
        assert_eq!(run, Some(10));
    }

    #[test]
    fn test_find_free_run_none() {
        let mut m = HeapFreeMap::new(20).test_unwrap();
        m.mark_used(0, 20);
        assert!(m.find_free_run(1).is_none());
    }

    #[test]
    fn test_fragmentation_pct() {
        let mut m = HeapFreeMap::new(10).test_unwrap();
        // Pattern: free, occupied, free, occupied, free -> 3 free runs.
        m.mark_used(1, 1);
        m.mark_used(3, 1);
        m.mark_used(5, 1);
        // Fragmentation = (3-1) / 7 * 100 ~= 28%.
        assert!(m.fragmentation_pct() > 0);
    }

    #[test]
    fn test_full_boundary_bits() {
        // Verifies that extra blocks beyond total_blocks are marked "occupied".
        let m = HeapFreeMap::new(65).test_unwrap();
        // total_blocks = 65 -> 2 words (128 bits) -> bits 65..127 = 1 (occupied).
        assert!(m.is_free(0));
        assert!(m.is_free(64));
        assert!(!m.is_free(65)); // out of bounds -> false
    }

    #[test]
    fn test_largest_free_run() {
        let mut m = HeapFreeMap::new(20).test_unwrap();
        m.mark_used(5, 5); // blocks 5..9 occupied
                           // Two free runs: [0..4] (5 blocks) and [10..19] (10 blocks).
        assert_eq!(m.largest_free_run(), 10);
    }
}
