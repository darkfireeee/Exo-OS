// kernel/src/memory/physical/frame/reclaim.rs
//
// Frame reclamation — two-handed CLOCK algorithm implementation
// (active list / inactive list).
//
// Architecture:
//   • LRU inactive list — swap candidates.
//   • LRU active   list — hot frames, not yet candidates.
//   • `kswapd_reclaim(target)` — attempts to free `target` frames.
//   • Per-CPU flag `PF_MEMALLOC` — indicates thread is already
//     reclaiming (prevents recursion).
//   • `lru_add_new` / `lru_promote` / `lru_demote` — list management.
//
// Simplified CLOCK-pro:
//   1. Scan `inactive` from the clock hand.
//   2. ACCESSED frame -> promote to `active`, clear ACCESSED bit.
//   3. Non-ACCESSED frame -> candidate for swap or direct release.
//   4. PINNED / DMA frame -> skip.
//   5. When `active` overflows (> HIGH_WATER_ACTIVE), demote to `inactive`.
//
// Calibrated constants for a no_std kernel OS.

use crate::memory::core::constants::MAX_CPUS;

// ─────────────────────────────────────────────────────────────────────────────
// CONSTANTS
// ─────────────────────────────────────────────────────────────────────────────

/// Size of RECLAIM_FLAGS table.
///
/// Aligned on the canonical constant to avoid a reclaim table wider
/// than the actual number of CPUs supported by the kernel.
const RECLAIM_MAX_CPUS: usize = MAX_CPUS;
const _: () = assert!(
    RECLAIM_MAX_CPUS >= MAX_CPUS,
    "RECLAIM_MAX_CPUS doit rester >= MAX_CPUS canonique"
);
