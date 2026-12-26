// kernel/src/fs/exofs/epoch/epoch_root_chain.rs
//
// =============================================================================
// Serialization/deserialization of EpochRoot as a chain of disk pages
// Ring 0 · no_std · Exo-OS
// =============================================================================
//
// When the number of entries exceeds what a single page can hold,
// EpochRoot is split into a chain of pages.
//
// Structure of each page:
//   [EpochRootPageHeader (64B)] [N × EpochRootEntry (48B each)] [padding] [checksum (32B)]
//
// RULE CHAIN-01 : next_page IS INCLUDED in the checksum of the current page.
// RULE EPOCH-07 : magic 0x45504F43 in every page.
// RULE OOM-02   : try_reserve before push.
// RULE RECUR-01 : iterative traversal, never recursive.
// RULE ARITH-02 : saturating_add/div_ceil for all arithmetic.

#[cfg(test)]
use crate::fs::exofs::epoch::epoch_root::verify_epoch_root_page;
use core::mem::size_of;

use alloc::vec::Vec;

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult, EPOCH_ROOT_MAGIC};
use crate::fs::exofs::epoch::epoch_checksum::seal_epoch_root_page;
use crate::fs::exofs::epoch::epoch_root::{
    EpochRootEntry, EpochRootInMemory, EpochRootPageHeader};

use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;

// =============================================================================
// Page layout constants
// =============================================================================

/// Size of an EpochRoot page (1 block of 4096 bytes).
pub const EPOCH_ROOT_PAGE_SIZE: usize = 4096;

/// Combined size of the header + trailing checksum in a page.
const OVERHEAD: usize = size_of::<EpochRootPageHeader>() + 32;

/// Maximum number of EpochRootEntry per page.
pub const ENTRIES_PER_PAGE: usize = (EPOCH_ROOT_PAGE_SIZE - OVERHEAD) / size_of::<EpochRootEntry>();

/// Offset of the checksum within a page (the last 32 bytes).
const CHECKSUM_OFFSET: usize = EPOCH_ROOT_PAGE_SIZE - 32;

// =============================================================================
// count_pages_needed — page count calculation
// =============================================================================

/// Computes the number of pages needed for `total_entries` entries.
///
/// RULE ARITH-02: proper ceiling division (div_ceil).
pub fn count_pages_needed(total_entries: usize) -> usize {
    if total_entries == 0 {
        return 1;
    }
    // div_ceil(total_entries, ENTRIES_PER_PAGE)
    total_entries.saturating_add(ENTRIES_PER_PAGE - 1) / ENTRIES_PER_PAGE
}

// =============================================================================
// Chain serialization
// =============================================================================

/// Serializes an EpochRootInMemory into a list of 4096-byte pages.
///
/// Each page is self-contained (magic + entries + checksum).
/// The last page has next_page = 0.
/// The `next_page` field of intermediate pages is initialized to
/// `EPOCH_CHAIN_NEXT_PLACEHOLDER` (updated after disk allocation).
///
/// RULE CHAIN-01 : next_page computed and included BEFORE checksum.
/// RULE OOM-02   : try_reserve(EPOCH_ROOT_PAGE_SIZE)? before push.
/// RULE RECUR-01 : iterative loop.
pub fn serialize_epoch_root_chain(root: &EpochRootInMemory) -> ExofsResult<Vec<Vec<u8>>> {
    let total_modified = root.modified_objects.len();
    let total_entries = root.total_entries();
    let page_count = count_pages_needed(total_entries);
    let flags_raw = root.flags.0;

    let mut pages: Vec<Vec<u8>> = Vec::new();
    pages
        .try_reserve(page_count)
        .map_err(|_| ExofsError::NoMemory)?;

    for page_idx in 0..page_count {
        let mut page: Vec<u8> = Vec::new();
        page.try_reserve(EPOCH_ROOT_PAGE_SIZE)
            .map_err(|_| ExofsError::NoMemory)?;
        page.resize(EPOCH_ROOT_PAGE_SIZE, 0u8);

        let entry_start = page_idx * ENTRIES_PER_PAGE;
        let entry_end = (entry_start.saturating_add(ENTRIES_PER_PAGE)).min(total_entries);
        let page_entry_count = entry_end.saturating_sub(entry_start);

        // Placeholder for next_page: caller replaces it after allocation.
        let next_page: u64 = if page_idx + 1 < page_count {
            EPOCH_CHAIN_NEXT_PLACEHOLDER
        } else {
            0 // Last page.
        };

        let hdr = EpochRootPageHeader {
            magic: EPOCH_ROOT_MAGIC,
            version: 1,
            flags: flags_raw,
            epoch_id: root.epoch_id.0,
            entry_count: page_entry_count as u32,
            page_index: page_idx as u32,
            next_page,
            checksum: [0u8; 32],
        };

        // Serialize the header.
        let hdr_size = size_of::<EpochRootPageHeader>();
        // SAFETY: EpochRootPageHeader is POD, #[repr(C, packed)], and `page`
        // contains at least `hdr_size` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                &hdr as *const EpochRootPageHeader as *const u8,
                page.as_mut_ptr(),
                hdr_size,
            );
        }

        // Serialize this page's entries.
        let entry_size = size_of::<EpochRootEntry>();
        let mut offset = hdr_size;
        for i in entry_start..entry_end {
            let entry: Option<&EpochRootEntry> = if i < total_modified {
                Some(&root.modified_objects[i])
            } else {
                None
            };
            if let Some(e) = entry {
                if offset + entry_size <= CHECKSUM_OFFSET {
                    // SAFETY: EpochRootEntry is POD, #[repr(C, packed)], and
                    // the destination range is bounded by CHECKSUM_OFFSET.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            e as *const EpochRootEntry as *const u8,
                            page[offset..].as_mut_ptr(),
                            entry_size,
                        );
                    }
                }
                offset = offset.saturating_add(entry_size);
            }
        }

        // Seal the page (Blake3 checksum in the last 32 bytes).
        seal_epoch_root_page(&mut page)?;
        pages.push(page);
    }

    // Statistics.
    if page_count > 1 {
        EPOCH_STATS.inc_chained_root_pages();
    }

    Ok(pages)
}

/// Placeholder value for `next_page` before disk allocation.
/// The caller must replace all occurrences with the actual offset.
pub const EPOCH_CHAIN_NEXT_PLACEHOLDER: u64 = 0xDEAD_BEEF_DEAD_BEEF;

// =============================================================================
// rebuild_chain_offsets — updating next_page after disk allocation
// =============================================================================

/// Updates `next_page` offsets in the serialized chain.
///
/// # Parameters
/// - `pages`         : list of serialized pages (output of serialize_epoch_root_chain).
/// - `disk_offsets`  : corresponding disk offsets (len == pages.len()).
///
/// RULE CHAIN-01 : next_page is included in the checksum → re-sealing required.
/// RULE ARITH-02 : bounds checked before any access.
pub fn rebuild_chain_offsets(
    pages: &mut [Vec<u8>],
    disk_offsets: &[DiskOffset],
) -> ExofsResult<()> {
    if pages.len() != disk_offsets.len() {
        return Err(ExofsError::CorruptedStructure);
    }
    let n = pages.len();
    // RULE RECUR-01: loop.
    for i in 0..n {
        if pages[i].len() < EPOCH_ROOT_PAGE_SIZE {
            return Err(ExofsError::CorruptedStructure);
        }
        // Compute next_page offset for this page.
        let next: u64 = if i + 1 < n {
            disk_offsets[i + 1].0
        } else {
            0 // Last page.
        };
        // Write next_page into the header at the correct offset.
        // EpochRootPageHeader layout: magic(4)+version(2)+flags(2)+epoch(8)+count(4)+idx(4)+next(8) = offset 24.
        let next_offset = 4 + 2 + 2 + 8 + 4 + 4; // = 24.
        let next_bytes = next.to_le_bytes();
        pages[i][next_offset..next_offset + 8].copy_from_slice(&next_bytes);
        // Re-seal (checksum includes next_page).
        seal_epoch_root_page(&mut pages[i])?;
    }
    Ok(())
}
