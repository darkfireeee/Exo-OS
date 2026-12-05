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

use core::fmt;
use core::mem::size_of;

use alloc::vec::Vec;

use crate::fs::exofs::core::{DiskOffset, EpochId, ExofsError, ExofsResult, EPOCH_ROOT_MAGIC};
use crate::fs::exofs::epoch::epoch_checksum::seal_epoch_root_page;
use crate::fs::exofs::epoch::epoch_root::{
    verify_epoch_root_page, EpochRootEntry, EpochRootInMemory, EpochRootPageHeader,
};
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
// PageStats — statistics of a serialized page
// =============================================================================

/// Statistics of a serialized EpochRoot page.
#[derive(Copy, Clone, Debug)]
pub struct PageStats {
    /// Index of this page in the chain.
    pub page_index: u32,
    /// Number of entries in this page.
    pub entry_count: u32,
    /// Disk offset of this page (0 if not yet allocated).
    pub disk_offset: DiskOffset,
    /// True if this is the last page in the chain (next_page == 0).
    pub is_last: bool,
    /// Used size (header + entries) in bytes.
    pub used_bytes: usize,
}

// =============================================================================
// ChainStats — statistics of the full chain
// =============================================================================

/// Statistics of the EpochRoot page chain.
#[derive(Clone, Debug)]
pub struct ChainStats {
    pub epoch_id: EpochId,
    pub page_count: u32,
    pub total_entries: u32,
    pub empty_pages: u32,
    pub full_pages: u32,
    pub partial_pages: u32,
    pub total_bytes: usize,
}

impl fmt::Display for ChainStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ChainStats{{ epoch={} pages={} entries={} bytes={} }}",
            self.epoch_id.0, self.page_count, self.total_entries, self.total_bytes,
        )
    }
}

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

// =============================================================================
// Deserializing a page chain
// =============================================================================

/// Deserializes an EpochRoot page chain into a list of EpochRootEntry.
///
/// RULE CHAIN-01: every page is verified (magic + checksum) before reading.
/// RULE RECUR-01: iterative loop.
pub fn deserialize_epoch_root_chain(pages: &[Vec<u8>]) -> ExofsResult<Vec<EpochRootEntry>> {
    let capacity = pages.len() * ENTRIES_PER_PAGE;
    let mut result: Vec<EpochRootEntry> = Vec::new();
    result
        .try_reserve(capacity)
        .map_err(|_| ExofsError::NoMemory)?;

    let hdr_size = size_of::<EpochRootPageHeader>();
    let entry_size = size_of::<EpochRootEntry>();

    // RULE RECUR-01: iterative loop.
    for page in pages {
        // RULE CHAIN-01: verify before reading.
        verify_epoch_root_page(page)?;

        if page.len() < hdr_size.saturating_add(32) {
            return Err(ExofsError::CorruptedStructure);
        }

        // Read header.
        // SAFETY: page.as_ptr is aligned, hdr_size = 64, EpochRootPageHeader #[repr(C, packed)].
        let hdr: EpochRootPageHeader =
            unsafe { core::ptr::read_unaligned(page.as_ptr() as *const EpochRootPageHeader) };

        let entry_count = hdr.entry_count as usize;
        let max_entries = page.len().saturating_sub(hdr_size).saturating_sub(32) / entry_size;

        if entry_count > max_entries {
            return Err(ExofsError::CorruptedStructure);
        }

        result
            .try_reserve(entry_count)
            .map_err(|_| ExofsError::NoMemory)?;

        let mut offset = hdr_size;
        for _ in 0..entry_count {
            if offset + entry_size > CHECKSUM_OFFSET {
                return Err(ExofsError::CorruptedStructure);
            }
            // SAFETY: EpochRootEntry is #[repr(C, packed)], size 48, Copy.
            let entry: EpochRootEntry = unsafe {
                core::ptr::read_unaligned(page[offset..].as_ptr() as *const EpochRootEntry)
            };
            result.push(entry);
            offset = offset.saturating_add(entry_size);
        }
    }

    Ok(result)
}

// =============================================================================
// validate_chain_integrity — full chain validation
// =============================================================================

/// Validates the integrity of an EpochRoot page chain.
///
/// Checks:
/// 1. Each page has a valid magic (CHAIN-01).
/// 2. Each page has a valid checksum (CHAIN-01).
/// 3. page_index values are consecutive.
/// 4. The last page has next_page == 0.
/// 5. All pages share the same epoch_id.
///
/// RULE RECUR-01: iterative loop.
pub fn validate_chain_integrity(pages: &[Vec<u8>]) -> ExofsResult<ChainStats> {
    if pages.is_empty() {
        return Err(ExofsError::CorruptedStructure);
    }
    let hdr_size = size_of::<EpochRootPageHeader>();
    let mut first_epoch_id: Option<u64> = None;
    let mut total_entries: u32 = 0;
    let mut total_bytes: usize = 0;
    let mut empty_pages: u32 = 0;
    let mut full_pages: u32 = 0;
    let mut partial_pages: u32 = 0;

    for (idx, page) in pages.iter().enumerate() {
        // RULE CHAIN-01.
        verify_epoch_root_page(page)?;
        if page.len() < hdr_size {
            return Err(ExofsError::CorruptedStructure);
        }
        // SAFETY: safety invariant verified by the caller's preconditions.
        let hdr: EpochRootPageHeader =
            unsafe { core::ptr::read_unaligned(page.as_ptr() as *const EpochRootPageHeader) };
        // Verify consistent epoch_id.
        match first_epoch_id {
            None => {
                first_epoch_id = Some(hdr.epoch_id);
            }
            Some(eid) => {
                if hdr.epoch_id != eid {
                    return Err(ExofsError::CorruptedStructure);
                }
            }
        }
        // Verify consecutive index.
        if hdr.page_index as usize != idx {
            return Err(ExofsError::CorruptedStructure);
        }
        // Verify the last page has next_page == 0.
        if idx == pages.len() - 1 && hdr.next_page != 0 {
            return Err(ExofsError::CorruptedStructure);
        }
        let cnt = hdr.entry_count as usize;
        total_entries = total_entries.saturating_add(cnt as u32);
        total_bytes = total_bytes.saturating_add(hdr_size + cnt * size_of::<EpochRootEntry>() + 32);
        match cnt {
            0 => empty_pages += 1,
            c if c >= ENTRIES_PER_PAGE => full_pages += 1,
            _ => partial_pages += 1,
        }
    }

    Ok(ChainStats {
        epoch_id: EpochId(first_epoch_id.unwrap_or(0)),
        page_count: pages.len() as u32,
        total_entries,
        empty_pages,
        full_pages,
        partial_pages,
        total_bytes,
    })
}
