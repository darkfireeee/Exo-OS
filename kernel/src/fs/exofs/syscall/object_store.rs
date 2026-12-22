//! object_store.rs — Simple persistence of syscall blobs to a block device.
//!
//! This layer maintains a `BlobId -> LBA range` mapping to allow
//! reopening/re-reading from disk even after a RAM cache purge.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::scheduler::sync::spinlock::SpinLock;

const DATA_LBA_START: u64 = 2048;
const RESERVED_LBA_END: u64 = 0x0301;
const OBJECT_INDEX_LBA: u64 = 64;
const OBJECT_INDEX_BLOCKS: u64 = 128;
const OBJECT_INDEX_MAGIC: u32 = 0x4558_4F49; // "EXOI"
const OBJECT_INDEX_VERSION: u16 = 1;
const OBJECT_INDEX_HEADER_SIZE: usize = 32;
const OBJECT_INDEX_ENTRY_SIZE: usize = 64;
const OBJECT_INDEX_FREE_ENTRY_SIZE: usize = 16;
const ZERO_PENDING_PREFIX: [u8; 24] = [0xFF; 24];

pub(crate) fn is_zero_pending_marker(blob_id: &BlobId) -> bool {
    blob_id.as_bytes()[..24] == ZERO_PENDING_PREFIX
}

pub(crate) fn zero_pending_marker_for_lba(start_lba: u64) -> BlobId {
    let mut bytes = [0xFF; 32];
    bytes[24..32].copy_from_slice(&start_lba.to_le_bytes());
    BlobId(bytes)
}

fn zero_pending_lba_from_marker(blob_id: &BlobId) -> u64 {
    let b = blob_id.as_bytes();
    u64::from_le_bytes([b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31]])
}

static CATALOG_LOADED: AtomicBool = AtomicBool::new(false);
static CATALOG_LOAD_FAILED: AtomicBool = AtomicBool::new(false);

/// Serializes on-disk catalog persistence (including reserved-zone zero-fill phases)
/// so concurrent writers cannot overwrite a newer catalog with a stale snapshot.
///
/// Why a `SpinLock<()>` (and not an `AtomicBool` yield loop) is safe here:
/// - The holder never loses the CPU while holding the lock: `SpinLock::lock` takes a
///   `PreemptGuard`, so `maybe_yield_io()` does not yield and the timer IRQ only sets
///   `NEED_RESCHED` (rescheduling occurs only upon returning to Ring 3). By contrast,
///   an `AtomicBool` spin-wait would deadlock if a kthread yielded while holding the
///   flag and an `IF = 0` syscall on the same CPU spun waiting for it.
/// - All three block storage backends use synchronous polling I/O and never sleep
///   (VirtIO PIO via `LegacyPciTransport`, Ramdisk `copy_nonoverlapping`, ATA PIO
///   polling with bounded timeout).
/// - Precedent: `delete_blob` already holds `OBJECT_LIFECYCLE_LOCK` (a `SpinLock`)
///   for the full duration of catalog persistence.
///
/// Lock order: `OBJECT_LIFECYCLE_LOCK` -> `PERSIST_LOCK` -> `OBJECT_STORE.inner`.
/// Never call catalog persistence while holding `OBJECT_STORE.inner`.
/// `PERSIST_LOCK` is non-reentrant: `resume_pending_zeros` must not hold it when
/// invoking catalog persistence.
static PERSIST_LOCK: SpinLock<()> = SpinLock::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersistedBlobMapping {
    pub base_lba: u64,
    pub allocated_blocks: u64,
    pub size_bytes: u64,
    pub block_size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FreeExtent {
    base_lba: u64,
    blocks: u64,
}

struct ObjectStoreInner {
    map: BTreeMap<BlobId, PersistedBlobMapping>,
    free_extents: Vec<FreeExtent>,
    next_lba: u64,
    pending_zero_ranges: Vec<(u64, u64)>,
}

impl ObjectStoreInner {
    const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            free_extents: Vec::new(),
            next_lba: 0,
            pending_zero_ranges: Vec::new(),
        }
    }

    #[cfg(test)]
    fn reset(&mut self) {
        self.map.clear();
        self.free_extents.clear();
        self.next_lba = 0;
        self.pending_zero_ranges.clear();
    }

    fn record_pending_zero(
        &mut self,
        base_lba: u64,
        blocks: u64,
        heap_end: u64,
    ) -> ExofsResult<()> {
        if blocks == 0 {
            return Ok(());
        }
        let end = base_lba.saturating_add(blocks);
        if end <= heap_end {
            return Ok(());
        }
        let overlap_start = base_lba.max(heap_end);
        let overlap_count = end.saturating_sub(overlap_start);
        if overlap_count == 0 {
            return Ok(());
        }
        self.pending_zero_ranges
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.pending_zero_ranges.push((overlap_start, overlap_count));
        Ok(())
    }

    fn add_free_extent(
        &mut self,
        base_lba: u64,
        blocks: u64,
        heap_end: Option<u64>,
    ) -> ExofsResult<()> {
        if blocks == 0 {
            return Ok(());
        }
        let clamped_blocks = match heap_end {
            Some(end) => {
                if base_lba >= end {
                    return Ok(());
                }
                blocks.min(end - base_lba)
            }
            None => blocks,
        };
        if clamped_blocks == 0 {
            return Ok(());
        }
        self.free_extents
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.free_extents.push(FreeExtent {
            base_lba,
            blocks: clamped_blocks,
        });
        self.merge_free_extents();
        Ok(())
    }

    fn merge_free_extents(&mut self) {
        self.free_extents.sort_by_key(|extent| extent.base_lba);
        let mut write = 0usize;
        let mut read = 0usize;
        while read < self.free_extents.len() {
            let mut cur = self.free_extents[read];
            read = read.wrapping_add(1);
            while read < self.free_extents.len() {
                let next = self.free_extents[read];
                let cur_end = cur.base_lba.saturating_add(cur.blocks);
                if cur_end < next.base_lba {
                    break;
                }
                let next_end = next.base_lba.saturating_add(next.blocks);
                cur.blocks = next_end.saturating_sub(cur.base_lba);
                read = read.wrapping_add(1);
            }
            self.free_extents[write] = cur;
            write = write.wrapping_add(1);
        }
        self.free_extents.truncate(write);
    }

    fn take_free_extent(&mut self, needed_blocks: u64, heap_end: u64) -> Option<u64> {
        if needed_blocks == 0 {
            return None;
        }
        let mut i = 0usize;
        while i < self.free_extents.len() {
            let extent = self.free_extents[i];
            if extent.blocks >= needed_blocks {
                if let Some(alloc_end) = extent.base_lba.checked_add(needed_blocks) {
                    if alloc_end <= heap_end {
                        let base = extent.base_lba;
                        if extent.blocks == needed_blocks {
                            self.free_extents.remove(i);
                        } else {
                            self.free_extents[i].base_lba = alloc_end;
                            self.free_extents[i].blocks =
                                self.free_extents[i].blocks.saturating_sub(needed_blocks);
                        }
                        return Some(base);
                    }
                }
            }
            i = i.wrapping_add(1);
        }
        None
    }
}

pub struct ObjectStore {
    inner: SpinLock<ObjectStoreInner>,
}

pub static OBJECT_STORE: ObjectStore = ObjectStore::new_const();

impl ObjectStore {
    pub const fn new_const() -> Self {
        Self {
            inner: SpinLock::new(ObjectStoreInner::new()),
        }
    }

    pub fn is_reserved_zone_occupied(&self, lba: u64, count: u64) -> bool {
        let inner = self.inner.lock();
        reserved_zone_occupied(&inner, lba, count)
    }

    pub fn lookup(&self, blob_id: &BlobId) -> Option<PersistedBlobMapping> {
        self.inner.lock().map.get(blob_id).copied()
    }

    pub fn persisted_size(&self, blob_id: &BlobId) -> Option<u64> {
        self.lookup(blob_id).map(|mapping| mapping.size_bytes)
    }

    pub fn reserve_for_write(
        &self,
        blob_id: BlobId,
        size_bytes: u64,
        block_size: u32,
        heap_end_lba: u64,
    ) -> ExofsResult<PersistedBlobMapping> {
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }

        let needed_blocks = blocks_for(size_bytes, block_size as u64)?;
        let mut inner = self.inner.lock();

        let mut old_extent = None;
        if let Some(existing) = inner.map.get_mut(&blob_id) {
            if existing.block_size != block_size {
                return Err(ExofsError::InvalidArgument);
            }
            let existing_end = existing
                .base_lba
                .checked_add(existing.allocated_blocks)
                .ok_or(ExofsError::OffsetOverflow)?;
            let in_reserved = existing_end > heap_end_lba;
            if !in_reserved && existing.allocated_blocks >= needed_blocks {
                existing.size_bytes = size_bytes;
                return Ok(*existing);
            }
            old_extent = Some(*existing);
        }

        let baseline_lba = data_lba_start(heap_end_lba);
        let reused_extent = if needed_blocks > 0 {
            inner.take_free_extent(needed_blocks, heap_end_lba)
        } else {
            None
        };
        let start_lba = if needed_blocks == 0 {
            inner
                .map
                .get(&blob_id)
                .filter(|mapping| {
                    mapping
                        .base_lba
                        .checked_add(mapping.allocated_blocks)
                        .map_or(false, |end| end <= heap_end_lba)
                })
                .map(|mapping| mapping.base_lba)
                .unwrap_or(baseline_lba)
        } else if let Some(reused) = reused_extent {
            reused
        } else if inner.next_lba == 0 {
            baseline_lba
        } else {
            inner.next_lba.max(baseline_lba)
        };
        let end_lba = start_lba
            .checked_add(needed_blocks)
            .ok_or(ExofsError::OffsetOverflow)?;
        if end_lba > heap_end_lba {
            if let Some(reused) = reused_extent {
                // Rollback reused extent on failure (defense in depth; take_free_extent
                // already enforces alloc_end <= heap_end_lba).
                let _ = inner.add_free_extent(reused, needed_blocks, Some(heap_end_lba));
            }
            return Err(ExofsError::NoSpace);
        }

        // T18-002: Only free/zero the old extent after confirming the new allocation
        // succeeded, to avoid an inconsistent live mapping + free extent state.
        if let Some(old) = old_extent {
            if old.base_lba < heap_end_lba && old.allocated_blocks > 0 {
                if inner.free_extents.try_reserve(1).is_err() {
                    if let Some(reused) = reused_extent {
                        let _ = inner.add_free_extent(reused, needed_blocks, Some(heap_end_lba));
                    }
                    return Err(ExofsError::NoMemory);
                }
            }
            if let Err(e) =
                inner.record_pending_zero(old.base_lba, old.allocated_blocks, heap_end_lba)
            {
                if let Some(reused) = reused_extent {
                    let _ = inner.add_free_extent(reused, needed_blocks, Some(heap_end_lba));
                }
                return Err(e);
            }
            inner.add_free_extent(old.base_lba, old.allocated_blocks, Some(heap_end_lba))?;
        }

        let mapping = PersistedBlobMapping {
            base_lba: start_lba,
            allocated_blocks: needed_blocks,
            size_bytes,
            block_size,
        };
        inner.next_lba = inner.next_lba.max(end_lba);
        inner.map.insert(blob_id, mapping);
        Ok(mapping)
    }

    pub fn free_lba(&self, blob_id: &BlobId) -> ExofsResult<Option<PersistedBlobMapping>> {
        let mut inner = self.inner.lock();
        let Some(&mapping) = inner.map.get(blob_id) else {
            return Ok(None);
        };
        let heap_end = current_disk_heap_end_lba();
        if let Some(end) = heap_end {
            inner.record_pending_zero(mapping.base_lba, mapping.allocated_blocks, end)?;
        }
        inner.map.remove(blob_id);
        inner.add_free_extent(mapping.base_lba, mapping.allocated_blocks, heap_end)?;
        Ok(Some(mapping))
    }

    fn snapshot_catalog_and_pending_zeros(
        &self,
        block_size: u32,
        exclude_pending: &[(u64, u64)],
    ) -> ExofsResult<(
        Vec<(BlobId, PersistedBlobMapping)>,
        Vec<FreeExtent>,
        u64,
        Vec<(u64, u64)>,
    )> {
        let mut excluded_used = Vec::new();
        excluded_used
            .try_reserve(exclude_pending.len())
            .map_err(|_| ExofsError::NoMemory)?;
        excluded_used.resize(exclude_pending.len(), false);

        let inner = self.inner.lock();
        let total_mappings = inner
            .map
            .len()
            .checked_add(inner.pending_zero_ranges.len())
            .ok_or(ExofsError::OffsetOverflow)?;
        let mut mappings = Vec::new();
        mappings
            .try_reserve(total_mappings)
            .map_err(|_| ExofsError::NoMemory)?;
        for (blob_id, mapping) in inner.map.iter() {
            mappings.push((*blob_id, *mapping));
        }
        let mut free_extents = Vec::new();
        free_extents
            .try_reserve(inner.free_extents.len())
            .map_err(|_| ExofsError::NoMemory)?;
        let mut i = 0usize;
        while i < inner.free_extents.len() {
            free_extents.push(inner.free_extents[i]);
            i = i.wrapping_add(1);
        }
        let mut pending_zeros = Vec::new();
        pending_zeros
            .try_reserve(inner.pending_zero_ranges.len())
            .map_err(|_| ExofsError::NoMemory)?;
        let mut k = 0usize;
        while k < inner.pending_zero_ranges.len() {
            let range = inner.pending_zero_ranges[k];
            let mut skipped = false;
            let mut e = 0usize;
            while e < exclude_pending.len() {
                if !excluded_used[e] && exclude_pending[e] == range {
                    excluded_used[e] = true;
                    skipped = true;
                    break;
                }
                e = e.wrapping_add(1);
            }
            if !skipped {
                let (base, count) = range;
                pending_zeros.push((base, count));
                mappings.push((
                    zero_pending_marker_for_lba(base),
                    PersistedBlobMapping {
                        base_lba: base,
                        allocated_blocks: count,
                        size_bytes: 0,
                        block_size,
                    },
                ));
            }
            k = k.wrapping_add(1);
        }
        Ok((mappings, free_extents, inner.next_lba, pending_zeros))
    }

    fn clear_pending_zero_ranges(&self, ranges: &[(u64, u64)]) {
        if ranges.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        let mut i = 0usize;
        while i < ranges.len() {
            let target = ranges[i];
            if let Some(pos) = inner.pending_zero_ranges.iter().position(|r| *r == target) {
                inner.pending_zero_ranges.remove(pos);
            }
            i = i.wrapping_add(1);
        }
    }

    fn replace_catalog(
        &self,
        mappings: Vec<(BlobId, PersistedBlobMapping)>,
        free_extents: Vec<FreeExtent>,
        next_lba: u64,
        heap_end: Option<u64>,
    ) -> ExofsResult<()> {
        // Build the new state off-lock so an allocation failure leaves the
        // existing in-memory catalog intact.
        let mut local = ObjectStoreInner::new();
        let mut computed_next = next_lba;
        let mut i = 0usize;
        while i < mappings.len() {
            let (blob_id, mapping) = mappings[i];
            computed_next =
                computed_next.max(mapping.base_lba.saturating_add(mapping.allocated_blocks));
            local.map.insert(blob_id, mapping);
            i = i.wrapping_add(1);
        }
        if let Some(end) = heap_end {
            computed_next = computed_next.min(end);
        }
        let mut j = 0usize;
        while j < free_extents.len() {
            let ext = free_extents[j];
            local.add_free_extent(ext.base_lba, ext.blocks, heap_end)?;
            j = j.wrapping_add(1);
        }
        local.next_lba = computed_next;

        let mut inner = self.inner.lock();
        inner.map = local.map;
        inner.free_extents = local.free_extents;
        inner.next_lba = local.next_lba;
        inner.pending_zero_ranges.clear();
        Ok(())
    }

    #[cfg(test)]
    pub fn reset_all(&self) {
        let mut inner = self.inner.lock();
        inner.reset();
        CATALOG_LOADED.store(false, Ordering::Release);
        CATALOG_LOAD_FAILED.store(false, Ordering::Release);
    }
}

fn ranges_overlap(a_start: u64, a_count: u64, b_start: u64, b_count: u64) -> bool {
    if a_count == 0 || b_count == 0 {
        return false;
    }
    let a_end = a_start.saturating_add(a_count);
    let b_end = b_start.saturating_add(b_count);
    a_start < b_end && b_start < a_end
}

/// Returns true if any live blob OR pending zero range overlaps `[lba, lba + count)`.
/// Called under `ObjectStoreInner` lock.
fn reserved_zone_occupied(inner: &ObjectStoreInner, lba: u64, count: u64) -> bool {
    if count == 0 {
        return false;
    }
    for mapping in inner.map.values() {
        if ranges_overlap(mapping.base_lba, mapping.allocated_blocks, lba, count) {
            return true;
        }
    }
    let mut i = 0usize;
    while i < inner.pending_zero_ranges.len() {
        let (base, len) = inner.pending_zero_ranges[i];
        if ranges_overlap(base, len, lba, count) {
            return true;
        }
        i = i.wrapping_add(1);
    }
    false
}

pub(crate) fn is_slot_c_occupied() -> bool {
    if !virtio_adapter::has_global_disk() {
        return false;
    }
    match virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size() as u64;
        if block_size == 0 {
            return Ok(false);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size);
        let Some(slot_c_lba) = layout::heap_end_lba(disk_size, block_size) else {
            return Ok(false);
        };
        let count = layout::EPOCH_SLOT_SIZE.div_ceil(block_size).max(1);
        Ok(OBJECT_STORE.is_reserved_zone_occupied(slot_c_lba, count))
    }) {
        Ok(occupied) => occupied,
        // Global disk unregistered concurrently between has_global_disk and lock.
        Err(_) => false,
    }
}

pub(crate) fn is_sb_mirror_end_occupied() -> bool {
    if !virtio_adapter::has_global_disk() {
        return false;
    }
    match virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size() as u64;
        if block_size == 0 {
            return Ok(false);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size);
        let Ok(sb_end_off) = layout::superblock_mirror_end(disk_size) else {
            return Ok(false);
        };
        let sb_end_lba = sb_end_off.0 / block_size;
        let count = layout::SUPERBLOCK_SIZE.div_ceil(block_size).max(1);
        Ok(OBJECT_STORE.is_reserved_zone_occupied(sb_end_lba, count))
    }) {
        Ok(occupied) => occupied,
        // Global disk unregistered concurrently between has_global_disk and lock.
        Err(_) => false,
    }
}

fn current_disk_heap_end_lba() -> Option<u64> {
    if !virtio_adapter::has_global_disk() {
        return None;
    }
    match virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size() as u64;
        let disk_size = device.total_blocks().saturating_mul(block_size);
        Ok(layout::heap_end_lba(disk_size, block_size))
    }) {
        Ok(bound) => bound,
        // Global disk unregistered concurrently between has_global_disk and lock.
        Err(_) => None,
    }
}

fn data_lba_start(heap_end_lba: u64) -> u64 {
    if heap_end_lba > DATA_LBA_START {
        DATA_LBA_START
    } else if heap_end_lba > RESERVED_LBA_END {
        RESERVED_LBA_END
    } else if heap_end_lba > OBJECT_INDEX_LBA.saturating_add(OBJECT_INDEX_BLOCKS) {
        OBJECT_INDEX_LBA.saturating_add(OBJECT_INDEX_BLOCKS)
    } else {
        1
    }
}

fn blocks_for(size_bytes: u64, block_size: u64) -> ExofsResult<u64> {
    if block_size == 0 {
        return Err(ExofsError::InvalidSize);
    }
    if size_bytes == 0 {
        return Ok(0);
    }
    size_bytes
        .checked_add(block_size.saturating_sub(1))
        .map(|n| n / block_size)
        .ok_or(ExofsError::OffsetOverflow)
}

pub fn persisted_size(blob_id: &BlobId) -> ExofsResult<Option<u64>> {
    ensure_catalog_loaded()?;
    Ok(OBJECT_STORE.persisted_size(blob_id))
}

pub fn lookup_mapping(blob_id: &BlobId) -> ExofsResult<Option<PersistedBlobMapping>> {
    ensure_catalog_loaded()?;
    Ok(OBJECT_STORE.lookup(blob_id))
}

pub fn mapping_disk_offset(
    blob_id: &BlobId,
) -> ExofsResult<Option<crate::fs::exofs::core::DiskOffset>> {
    Ok(lookup_mapping(blob_id)?.map(|mapping| {
        crate::fs::exofs::core::DiskOffset(
            mapping.base_lba.saturating_mul(mapping.block_size as u64),
        )
    }))
}

fn ensure_catalog_loaded() -> ExofsResult<()> {
    if CATALOG_LOAD_FAILED.load(Ordering::Acquire) {
        return Err(ExofsError::InvalidState);
    }
    if CATALOG_LOADED.load(Ordering::Acquire) || !virtio_adapter::has_global_disk() {
        return Ok(());
    }
    load_catalog_from_global_disk().map(|_| ())
}

fn push_u16(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn read_u16(buf: &[u8], off: usize) -> ExofsResult<u16> {
    if off.saturating_add(2) > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(u16::from_le_bytes([buf[off], buf[off + 1]]))
}

fn read_u32(buf: &[u8], off: usize) -> ExofsResult<u32> {
    if off.saturating_add(4) > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(u32::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
    ]))
}

fn read_u64(buf: &[u8], off: usize) -> ExofsResult<u64> {
    if off.saturating_add(8) > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ]))
}

fn serialize_catalog(
    mappings: &[(BlobId, PersistedBlobMapping)],
    free_extents: &[FreeExtent],
    next_lba: u64,
    block_size: usize,
) -> ExofsResult<Vec<u8>> {
    let total = block_size
        .checked_mul(OBJECT_INDEX_BLOCKS as usize)
        .ok_or(ExofsError::OffsetOverflow)?;
    let used = OBJECT_INDEX_HEADER_SIZE
        .saturating_add(mappings.len().saturating_mul(OBJECT_INDEX_ENTRY_SIZE))
        .saturating_add(
            free_extents
                .len()
                .saturating_mul(OBJECT_INDEX_FREE_ENTRY_SIZE),
        );
    if used > total {
        return Err(ExofsError::NoSpace);
    }
    let used_blocks = used.div_ceil(block_size).clamp(1, OBJECT_INDEX_BLOCKS as usize);
    let write_len = used_blocks.saturating_mul(block_size);
    let mut buf = Vec::new();
    buf.try_reserve(write_len).map_err(|_| ExofsError::NoMemory)?;
    push_u32(&mut buf, OBJECT_INDEX_MAGIC);
    push_u16(&mut buf, OBJECT_INDEX_VERSION);
    push_u16(&mut buf, 0);
    push_u64(&mut buf, next_lba);
    push_u32(&mut buf, mappings.len() as u32);
    push_u32(&mut buf, free_extents.len() as u32);
    push_u64(&mut buf, 0);

    let mut i = 0usize;
    while i < mappings.len() {
        let (blob_id, mapping) = mappings[i];
        buf.extend_from_slice(blob_id.as_bytes());
        push_u64(&mut buf, mapping.base_lba);
        push_u64(&mut buf, mapping.allocated_blocks);
        push_u64(&mut buf, mapping.size_bytes);
        push_u32(&mut buf, mapping.block_size);
        push_u32(&mut buf, 0);
        i = i.wrapping_add(1);
    }

    let mut j = 0usize;
    while j < free_extents.len() {
        push_u64(&mut buf, free_extents[j].base_lba);
        push_u64(&mut buf, free_extents[j].blocks);
        j = j.wrapping_add(1);
    }

    buf.resize(write_len, 0);
    Ok(buf)
}

fn deserialize_catalog(
    buf: &[u8],
) -> ExofsResult<Option<(Vec<(BlobId, PersistedBlobMapping)>, Vec<FreeExtent>, u64)>> {
    if buf.len() < OBJECT_INDEX_HEADER_SIZE {
        return Ok(None);
    }
    let magic = read_u32(buf, 0)?;
    if magic == 0 {
        return Ok(None);
    }
    if magic != OBJECT_INDEX_MAGIC {
        return Err(ExofsError::InvalidMagic);
    }
    let version = read_u16(buf, 4)?;
    if version != OBJECT_INDEX_VERSION {
        return Err(ExofsError::IncompatibleVersion);
    }
    let next_lba = read_u64(buf, 8)?;
    let mapping_count = read_u32(buf, 16)? as usize;
    let free_count = read_u32(buf, 20)? as usize;
    let needed = OBJECT_INDEX_HEADER_SIZE
        .saturating_add(mapping_count.saturating_mul(OBJECT_INDEX_ENTRY_SIZE))
        .saturating_add(free_count.saturating_mul(OBJECT_INDEX_FREE_ENTRY_SIZE));
    if needed > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }

    let mut mappings = Vec::new();
    mappings
        .try_reserve(mapping_count)
        .map_err(|_| ExofsError::NoMemory)?;
    let mut off = OBJECT_INDEX_HEADER_SIZE;
    let mut i = 0usize;
    while i < mapping_count {
        let mut id = [0u8; 32];
        id.copy_from_slice(&buf[off..off + 32]);
        off = off.saturating_add(32);
        let mapping = PersistedBlobMapping {
            base_lba: read_u64(buf, off)?,
            allocated_blocks: read_u64(buf, off + 8)?,
            size_bytes: read_u64(buf, off + 16)?,
            block_size: read_u32(buf, off + 24)?,
        };
        off = off.saturating_add(32);
        mappings.push((BlobId(id), mapping));
        i = i.wrapping_add(1);
    }

    let mut free_extents = Vec::new();
    free_extents
        .try_reserve(free_count)
        .map_err(|_| ExofsError::NoMemory)?;
    let mut j = 0usize;
    while j < free_count {
        free_extents.push(FreeExtent {
            base_lba: read_u64(buf, off)?,
            blocks: read_u64(buf, off + 8)?,
        });
        off = off.saturating_add(OBJECT_INDEX_FREE_ENTRY_SIZE);
        j = j.wrapping_add(1);
    }

    Ok(Some((mappings, free_extents, next_lba)))
}

#[inline]
pub(crate) fn maybe_yield_io() {
    crate::scheduler::core::switch::maybe_yield_kthread();
}

fn write_catalog_blocks(
    device: &dyn crate::fs::exofs::recovery::boot_recovery::BlockDevice,
    buf: &[u8],
    block_size: usize,
) -> ExofsResult<()> {
    let mut lba = OBJECT_INDEX_LBA;
    let mut pos = 0usize;
    while pos < buf.len() {
        device.write_block(lba, &buf[pos..pos + block_size])?;
        lba = lba.saturating_add(1);
        pos = pos.saturating_add(block_size);
        maybe_yield_io();
    }
    Ok(())
}

pub fn persist_catalog_to_global_disk() -> ExofsResult<bool> {
    persist_catalog_to_global_disk_with_sync(true)
}

/// Persists the in-memory object catalog to the global disk.
///
/// When `pending_zero_ranges` is non-empty, runs a crash-safe 3-phase protocol
/// under `PERSIST_LOCK`:
/// 0. Initial flush of prior data writes (so relocated data blocks are durable).
/// A. Write catalog containing zero-pending markers for all pending ranges, flush.
/// B. Zero-fill the reserved-zone blocks covered by the snapshot, flush.
/// C. Re-snapshot without the markers for ranges zeroed in Phase B (while
///    preserving markers for any other pending ranges), write the updated
///    catalog, flush, and only after that final flush succeeds call
///    `clear_pending_zero_ranges` for the processed ranges. If Phase C fails,
///    the ranges remain pending so the reserved zones stay marked occupied and
///    the next persistence retries.
///
/// Known pre-existing limitation (out of scope): `reserve_for_write` publishes a
/// relocated blob's new LBA range before its data blocks are written. If another
/// thread persists the catalog during that window and a power loss follows, the
/// file being rewritten can be lost.
pub(crate) fn persist_catalog_to_global_disk_with_sync(sync: bool) -> ExofsResult<bool> {
    if !virtio_adapter::has_global_disk() {
        return Ok(false);
    }
    if CATALOG_LOAD_FAILED.load(Ordering::Acquire)
        || !CATALOG_LOADED.load(Ordering::Acquire)
    {
        return Err(ExofsError::InvalidState);
    }
    let _persist_guard = PERSIST_LOCK.lock();
    virtio_adapter::with_global_disk(|device| {
        let block_size_u32 = device.block_size();
        let block_size = block_size_u32 as usize;
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }
        let (mappings, free_extents, next_lba, pending_zeros) =
            OBJECT_STORE.snapshot_catalog_and_pending_zeros(block_size_u32, &[])?;
        if pending_zeros.is_empty() {
            let buf = serialize_catalog(&mappings, &free_extents, next_lba, block_size)?;
            write_catalog_blocks(device, &buf, block_size)?;
            if sync {
                device.flush().map_err(|_| ExofsError::NvmeFlushFailed)?;
            }
            return Ok(true);
        }

        // Step 0: Flush prior data writes so relocated data blocks are durable
        // before Phase A commits the new catalog + zero-pending markers.
        device.flush().map_err(|_| ExofsError::NvmeFlushFailed)?;

        // Phase A: Persist the catalog with zero-pending markers, then flush.
        let phase_a_buf = serialize_catalog(&mappings, &free_extents, next_lba, block_size)?;
        write_catalog_blocks(device, &phase_a_buf, block_size)?;
        device.flush().map_err(|_| ExofsError::NvmeFlushFailed)?;

        // Phase B: Zero-fill the reserved-zone blocks covered by this snapshot,
        // then flush.
        let mut zeroes = Vec::new();
        zeroes
            .try_reserve_exact(block_size)
            .map_err(|_| ExofsError::NoMemory)?;
        zeroes.resize(block_size, 0);
        let total_blocks = device.total_blocks();
        let mut idx = 0usize;
        while idx < pending_zeros.len() {
            let (base, count) = pending_zeros[idx];
            let mut i = 0u64;
            while i < count {
                let target_lba = base.checked_add(i).ok_or(ExofsError::OffsetOverflow)?;
                if target_lba < total_blocks {
                    device.write_block(target_lba, &zeroes)?;
                    maybe_yield_io();
                }
                i = i.wrapping_add(1);
            }
            idx = idx.wrapping_add(1);
        }
        device.flush().map_err(|_| ExofsError::NvmeFlushFailed)?;

        // Phase C: Take a fresh snapshot excluding markers for the ranges zeroed
        // in Phase B (while keeping markers for any ranges added concurrently),
        // write the catalog, flush, and only then clear the processed ranges so
        // reserved zones stay marked occupied until the marker-free catalog is
        // durably on disk.
        let (phase_c_mappings, phase_c_free, phase_c_next, _) =
            OBJECT_STORE.snapshot_catalog_and_pending_zeros(block_size_u32, &pending_zeros)?;
        let phase_c_buf =
            serialize_catalog(&phase_c_mappings, &phase_c_free, phase_c_next, block_size)?;
        write_catalog_blocks(device, &phase_c_buf, block_size)?;
        device.flush().map_err(|_| ExofsError::NvmeFlushFailed)?;
        OBJECT_STORE.clear_pending_zero_ranges(&pending_zeros);

        Ok(true)
    })
}

/// Completes any reserved-zone zero-fills left unfinished by a crash between
/// Phase A and Phase C of catalog persistence.
///
/// Called by `boot_recovery_sequence` after `load_catalog_from_global_disk` and
/// before `restore_epoch_at_boot`. On any validation or I/O failure, sets
/// `CATALOG_LOAD_FAILED` so no subsequent write can reach the disk.
pub(crate) fn resume_pending_zeros() -> ExofsResult<()> {
    match resume_pending_zeros_inner() {
        Ok(()) => Ok(()),
        Err(e) => {
            CATALOG_LOAD_FAILED.store(true, Ordering::Release);
            Err(e)
        }
    }
}

fn resume_pending_zeros_inner() -> ExofsResult<()> {
    if !virtio_adapter::has_global_disk() {
        return Ok(());
    }

    let markers: Vec<(BlobId, PersistedBlobMapping)> = {
        let inner = OBJECT_STORE.inner.lock();
        let mut count = 0usize;
        for blob_id in inner.map.keys() {
            if is_zero_pending_marker(blob_id) {
                count = count.saturating_add(1);
            }
        }
        if count == 0 {
            return Ok(());
        }
        let mut out = Vec::new();
        out.try_reserve(count).map_err(|_| ExofsError::NoMemory)?;
        for (blob_id, mapping) in inner.map.iter() {
            if is_zero_pending_marker(blob_id) {
                out.push((*blob_id, *mapping));
            }
        }
        out
    };

    virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size() as usize;
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }
        let total_blocks = device.total_blocks();
        let disk_size = total_blocks.saturating_mul(block_size as u64);
        let heap_end = layout::heap_end_lba(disk_size, block_size as u64)
            .ok_or(ExofsError::CorruptedStructure)?;

        // Validate ALL markers before writing the first zero.
        let mut i = 0usize;
        while i < markers.len() {
            let (blob_id, mapping) = markers[i];
            if mapping.allocated_blocks == 0 {
                return Err(ExofsError::CorruptedStructure);
            }
            let encoded_lba = zero_pending_lba_from_marker(&blob_id);
            if mapping.base_lba != encoded_lba {
                return Err(ExofsError::CorruptedStructure);
            }
            let end_lba = mapping
                .base_lba
                .checked_add(mapping.allocated_blocks)
                .ok_or(ExofsError::CorruptedStructure)?;
            if mapping.base_lba < heap_end || end_lba > total_blocks {
                return Err(ExofsError::CorruptedStructure);
            }
            i = i.wrapping_add(1);
        }

        let mut zeroes = Vec::new();
        zeroes
            .try_reserve_exact(block_size)
            .map_err(|_| ExofsError::NoMemory)?;
        zeroes.resize(block_size, 0);

        let mut j = 0usize;
        while j < markers.len() {
            let (_, mapping) = markers[j];
            let mut blk = 0u64;
            while blk < mapping.allocated_blocks {
                let target_lba = mapping
                    .base_lba
                    .checked_add(blk)
                    .ok_or(ExofsError::OffsetOverflow)?;
                device.write_block(target_lba, &zeroes)?;
                maybe_yield_io();
                blk = blk.wrapping_add(1);
            }
            j = j.wrapping_add(1);
        }
        device.flush().map_err(|_| ExofsError::NvmeFlushFailed)?;
        Ok(())
    })?;

    {
        let mut inner = OBJECT_STORE.inner.lock();
        let mut i = 0usize;
        while i < markers.len() {
            inner.map.remove(&markers[i].0);
            i = i.wrapping_add(1);
        }
    }

    let _ = persist_catalog_to_global_disk()?;
    Ok(())
}

pub fn load_catalog_from_global_disk() -> ExofsResult<bool> {
    match load_catalog_from_global_disk_inner() {
        Ok(v) => Ok(v),
        Err(e) => {
            CATALOG_LOAD_FAILED.store(true, Ordering::Release);
            Err(e)
        }
    }
}

fn load_catalog_from_global_disk_inner() -> ExofsResult<bool> {
    if !virtio_adapter::has_global_disk() {
        return Ok(false);
    }
    let loaded = virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size() as usize;
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }
        let total = block_size
            .checked_mul(OBJECT_INDEX_BLOCKS as usize)
            .ok_or(ExofsError::OffsetOverflow)?;
        let mut buf = Vec::new();
        buf.try_reserve(total).map_err(|_| ExofsError::NoMemory)?;
        buf.resize(total, 0);
        let mut lba = OBJECT_INDEX_LBA;
        let mut pos = 0usize;
        while pos < total {
            device.read_block(lba, &mut buf[pos..pos + block_size])?;
            lba = lba.saturating_add(1);
            pos = pos.saturating_add(block_size);
        }
        let heap_end = layout::heap_end_lba(
            device.total_blocks().saturating_mul(device.block_size() as u64),
            device.block_size() as u64,
        );
        Ok(deserialize_catalog(&buf)?.map(|(mappings, free_extents, next_lba)| {
            (mappings, free_extents, next_lba, heap_end)
        }))
    })?;
    if let Some((mappings, free_extents, next_lba, heap_end)) = loaded {
        OBJECT_STORE.replace_catalog(mappings, free_extents, next_lba, heap_end)?;
    }
    CATALOG_LOADED.store(true, Ordering::Release);
    Ok(true)
}

pub fn free_blob_mapping(blob_id: &BlobId) -> ExofsResult<Option<PersistedBlobMapping>> {
    ensure_catalog_loaded()?;
    let freed = OBJECT_STORE.free_lba(blob_id)?;
    if freed.is_some() {
        let _ = persist_catalog_to_global_disk()?;
    }
    Ok(freed)
}

pub fn persist_blob_data_if_disk(blob_id: BlobId, data: &[u8], sync: bool) -> ExofsResult<bool> {
    persist_blob_data_if_disk_options(blob_id, data, sync, true)
}

pub(crate) fn persist_blob_data_if_disk_options(
    blob_id: BlobId,
    data: &[u8],
    sync: bool,
    update_catalog: bool,
) -> ExofsResult<bool> {
    if !virtio_adapter::has_global_disk() {
        return Ok(false);
    }
    let has_usable_heap = virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size() as u64;
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size);
        Ok(layout::heap_end_lba(disk_size, block_size).map_or(false, |end| end > 0))
    });
    match has_usable_heap {
        Ok(true) => {}
        Ok(false) => return Err(ExofsError::NoSpace),
        Err(ExofsError::Resource) => return Ok(false),
        Err(e) => return Err(e),
    }
    ensure_catalog_loaded()?;

    // FIX-F1: GATED encryption-at-rest. `None` if no encrypted volume is
    // mounted -> plaintext path unchanged (zero regression on unencrypted volumes).
    // `Some(key)` -> each block is encrypted (XChaCha20 stream, length-preserving).
    let at_rest_key = crate::fs::exofs::crypto::at_rest::blob_at_rest_key(&blob_id);

    let wrote = virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size();
        let block_size_usize = block_size as usize;
        if block_size_usize == 0 {
            return Err(ExofsError::InvalidSize);
        }

        let heap_end = layout::heap_end_lba(
            device.total_blocks().saturating_mul(block_size as u64),
            block_size as u64,
        )
        .ok_or(ExofsError::NoSpace)?;

        let mapping = OBJECT_STORE.reserve_for_write(
            blob_id,
            data.len() as u64,
            block_size,
            heap_end,
        )?;

        let mut lba = mapping.base_lba;
        let mut pos = 0usize;
        let mut block = Vec::new();
        block
            .try_reserve_exact(block_size_usize)
            .map_err(|_| ExofsError::NoMemory)?;
        block.resize(block_size_usize, 0);
        while pos < data.len() {
            let chunk = core::cmp::min(block_size_usize, data.len().saturating_sub(pos));
            block.fill(0);
            block[..chunk].copy_from_slice(&data[pos..pos + chunk]);
            // FIX-F1: encrypt the full block at its logical offset before writing.
            if let Some(k) = at_rest_key.as_ref() {
                crate::fs::exofs::crypto::at_rest::xor_block(k, &blob_id, pos as u64, &mut block);
            }
            device.write_block(lba, &block)?;
            lba = lba.saturating_add(1);
            pos = pos.saturating_add(chunk);
            maybe_yield_io();
        }

        if !update_catalog && sync {
            device.flush().map_err(|_| ExofsError::NvmeFlushFailed)?;
        }

        Ok(true)
    })?;
    if wrote && update_catalog {
        let _ = persist_catalog_to_global_disk_with_sync(sync)?;
    }
    Ok(wrote)
}

pub fn load_blob_data_if_available(blob_id: &BlobId) -> ExofsResult<Option<Vec<u8>>> {
    ensure_catalog_loaded()?;
    let mapping = match OBJECT_STORE.lookup(blob_id) {
        Some(mapping) => mapping,
        None => return Ok(None),
    };

    if mapping.size_bytes == 0 {
        return Ok(Some(Vec::new()));
    }
    if !virtio_adapter::has_global_disk() {
        return Ok(None);
    }

    // FIX-F1: GATED decryption-at-rest (symmetric with persist). None -> plaintext.
    let at_rest_key = crate::fs::exofs::crypto::at_rest::blob_at_rest_key(blob_id);

    virtio_adapter::with_global_disk(|device| {
        if device.block_size() != mapping.block_size {
            return Err(ExofsError::InvalidState);
        }

        let mut out = Vec::new();
        out.try_reserve(mapping.size_bytes as usize)
            .map_err(|_| ExofsError::NoMemory)?;

        let block_size = mapping.block_size as usize;
        let mut remaining = mapping.size_bytes as usize;
        let mut lba = mapping.base_lba;
        let mut logical_off = 0u64;
        let mut block = Vec::new();
        block
            .try_reserve_exact(block_size)
            .map_err(|_| ExofsError::NoMemory)?;
        block.resize(block_size, 0);
        while remaining > 0 {
            device.read_block(lba, &mut block)?;
            // FIX-F1: decrypt the full block at its logical offset (same nonce as persist).
            if let Some(k) = at_rest_key.as_ref() {
                crate::fs::exofs::crypto::at_rest::xor_block(k, blob_id, logical_off, &mut block);
            }
            let take = core::cmp::min(remaining, block_size);
            out.extend_from_slice(&block[..take]);
            lba = lba.saturating_add(1);
            remaining = remaining.saturating_sub(take);
            logical_off = logical_off.saturating_add(block_size as u64);
            maybe_yield_io();
        }

        Ok(Some(out))
    })
}

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
    use alloc::sync::Arc;
    use alloc::vec;
    use spin::Mutex;

    struct MockBlockDevice {
        storage: Mutex<Vec<u8>>,
        block_size: u32,
    }

    impl MockBlockDevice {
        fn new(block_size: u32, blocks: usize) -> Self {
            Self {
                storage: Mutex::new(vec![0u8; block_size as usize * blocks]),
                block_size,
            }
        }
    }

    impl BlockDevice for MockBlockDevice {
        fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
            let block_size = self.block_size as usize;
            if buf.len() != block_size {
                return Err(ExofsError::InvalidArgument);
            }
            let start = lba as usize * block_size;
            let end = start.saturating_add(block_size);
            let storage = self.storage.lock();
            if end > storage.len() {
                return Err(ExofsError::IoError);
            }
            buf.copy_from_slice(&storage[start..end]);
            Ok(())
        }

        fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
            let block_size = self.block_size as usize;
            if buf.len() != block_size {
                return Err(ExofsError::InvalidArgument);
            }
            let start = lba as usize * block_size;
            let end = start.saturating_add(block_size);
            let mut storage = self.storage.lock();
            if end > storage.len() {
                return Err(ExofsError::IoError);
            }
            storage[start..end].copy_from_slice(buf);
            Ok(())
        }

        fn block_size(&self) -> u32 {
            self.block_size
        }

        fn total_blocks(&self) -> u64 {
            self.storage.lock().len() as u64 / self.block_size as u64
        }

        fn flush(&self) -> ExofsResult<()> {
            Ok(())
        }
    }

    #[test]
    fn persist_then_reload_roundtrip() {
        let device: Arc<dyn BlockDevice> = Arc::new(MockBlockDevice::new(512, 256));
        virtio_adapter::set_global_disk_for_test(device);
        OBJECT_STORE.reset_all();

        let blob_id = BlobId([0x5A; 32]);
        let payload = b"persisted object payload for exofs".to_vec();

        assert!(persist_blob_data_if_disk(blob_id, &payload, true).test_unwrap());
        let reloaded = load_blob_data_if_available(&blob_id).test_unwrap();
        assert_eq!(reloaded.test_unwrap(), payload);

        OBJECT_STORE.reset_all();
        assert!(load_catalog_from_global_disk().test_unwrap());
        let reloaded_after_catalog = load_blob_data_if_available(&blob_id).test_unwrap();
        assert_eq!(reloaded_after_catalog.test_unwrap(), payload);

        virtio_adapter::clear_global_disk_for_test();
        OBJECT_STORE.reset_all();
    }

    #[test]
    fn freed_extent_is_reused() {
        let device: Arc<dyn BlockDevice> = Arc::new(MockBlockDevice::new(512, 1024));
        virtio_adapter::set_global_disk_for_test(device);
        OBJECT_STORE.reset_all();

        let first = BlobId([0x21; 32]);
        let second = BlobId([0x22; 32]);
        persist_blob_data_if_disk(first, b"first payload", true).test_unwrap();
        let first_mapping = lookup_mapping(&first).test_unwrap().test_unwrap();
        free_blob_mapping(&first).test_unwrap();
        persist_blob_data_if_disk(second, b"second", true).test_unwrap();
        let second_mapping = lookup_mapping(&second).test_unwrap().test_unwrap();

        assert_eq!(first_mapping.base_lba, second_mapping.base_lba);

        virtio_adapter::clear_global_disk_for_test();
        OBJECT_STORE.reset_all();
    }

    #[test]
    fn missing_disk_skips_persist() {
        virtio_adapter::clear_global_disk_for_test();
        OBJECT_STORE.reset_all();

        let blob_id = BlobId([0x1C; 32]);
        let wrote = persist_blob_data_if_disk(blob_id, b"cache-only", true).test_unwrap();
        assert!(!wrote);
        assert!(load_blob_data_if_available(&blob_id)
            .test_unwrap()
            .is_none());
    }
}
