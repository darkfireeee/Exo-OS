// drivers/fs/src/fat32/alloc.rs
//
// FAT32 — Allocation logic  (exo-os-driver-fs)
// RULE FS-FAT32-05: Functions in this layer indicate WHICH FAT to write.
//   Actual I/O must write to both FAT1 AND FAT2 (call write_entry_to_buf twice).

use core::sync::atomic::{AtomicU32, Ordering};
use super::bpb::ParsedBpb;
use super::fat_table::is_free;

static LAST_ALLOC_HINT: AtomicU32 = AtomicU32::new(2);

/// Resets the allocation hint (call on unmount).
pub fn alloc_reset_hint() {
    LAST_ALLOC_HINT.store(2, Ordering::Relaxed);
}

/// Searches for the next free cluster in a FAT entry buffer.
/// `fat_entries`: u32 slice representing FAT entries (already masked).
/// `bpb`: parsed BPB (to know cluster_count).
/// Returns the free cluster number, or None if no space remains.
pub fn find_free_cluster(fat_entries: &[u32], bpb: &ParsedBpb) -> Option<u32> {
    let total = bpb.cluster_count as usize;
    let max_cluster = (total + 2).min(fat_entries.len());
    let hint = (LAST_ALLOC_HINT.load(Ordering::Relaxed) as usize)
        .max(2)
        .min(max_cluster);

    for pass in 0..2 {
        let start = if pass == 0 { hint } else { 2 };
        let end   = if pass == 0 { max_cluster } else { hint };
        for i in start..end {
            if is_free(fat_entries[i]) {
                LAST_ALLOC_HINT.store(((i + 1).max(2).min(max_cluster)) as u32, Ordering::Relaxed);
                return Some(i as u32);
            }
        }
    }
    None
}
