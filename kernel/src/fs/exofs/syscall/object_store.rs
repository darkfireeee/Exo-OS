//! object_store.rs — Simple persistence of syscall blobs to a block device.
//!
//! This layer maintains a `BlobId -> LBA range` mapping to allow
//! reopening/re-reading from disk even after a RAM cache purge.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::scheduler::sync::spinlock::SpinLock;

const DATA_LBA_START: u64 = 2048;
const RESERVED_LBA_END: u64 = 0x0301;
const OBJECT_INDEX_LBA: u64 = 64;
const OBJECT_INDEX_BLOCKS: u64 = 128;
const OBJECT_INDEX_COPY_B_LBA_NORMAL: u64 = 192;
const OBJECT_INDEX_COPY_B_LBA_SMALL: u64 = 128;
const OBJECT_INDEX_BLOCKS_HALF: u64 = 64;
const SMALL_VOLUME_THRESHOLD_LBA: u64 = RESERVED_LBA_END;
const OBJECT_INDEX_MIN_HEAP_END_LBA: u64 = OBJECT_INDEX_LBA + OBJECT_INDEX_BLOCKS;
const OBJECT_INDEX_MAGIC: u32 = 0x4558_4F49; // "EXOI"
const OBJECT_INDEX_VERSION: u16 = 1;
const OBJECT_INDEX_VERSION_V2: u16 = 2;
const OBJECT_INDEX_HEADER_SIZE: usize = 32;
const OBJECT_INDEX_HEADER_SIZE_V2: usize = 72;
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
static NEXT_ACTIVE_WRITE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyId {
    A,
    B,
}

impl CopyId {
    const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CatalogCopyLayout {
    lba_a: u64,
    blocks_a: u64,
    lba_b: u64,
    blocks_b: u64,
    is_small_volume: bool,
}

impl CatalogCopyLayout {
    const fn lba_for(self, copy: CopyId) -> u64 {
        match copy {
            CopyId::A => self.lba_a,
            CopyId::B => self.lba_b,
        }
    }
}

fn catalog_copy_params(heap_end_lba: u64) -> Option<CatalogCopyLayout> {
    if heap_end_lba > SMALL_VOLUME_THRESHOLD_LBA {
        Some(CatalogCopyLayout {
            lba_a: OBJECT_INDEX_LBA,
            blocks_a: OBJECT_INDEX_BLOCKS,
            lba_b: OBJECT_INDEX_COPY_B_LBA_NORMAL,
            blocks_b: OBJECT_INDEX_BLOCKS,
            is_small_volume: false,
        })
    } else if heap_end_lba > OBJECT_INDEX_MIN_HEAP_END_LBA {
        Some(CatalogCopyLayout {
            lba_a: OBJECT_INDEX_LBA,
            blocks_a: OBJECT_INDEX_BLOCKS_HALF,
            lba_b: OBJECT_INDEX_COPY_B_LBA_SMALL,
            blocks_b: OBJECT_INDEX_BLOCKS_HALF,
            is_small_volume: true,
        })
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct CatalogState {
    durable: Option<(CopyId, u64)>,
    written: Option<(CopyId, u64)>,
    next_gen: u64,
    is_small_volume: bool,
    copy_a_outdated: bool,
    v1_raw_len: Option<u64>,
}

impl CatalogState {
    const fn new() -> Self {
        Self {
            durable: None,
            written: None,
            next_gen: 1,
            is_small_volume: false,
            copy_a_outdated: true,
            v1_raw_len: None,
        }
    }

    #[cfg(test)]
    fn reset(&mut self) {
        *self = Self::new();
    }

    fn reserve_gen(&mut self) -> ExofsResult<u64> {
        let gen = self.next_gen;
        self.next_gen = self
            .next_gen
            .checked_add(1)
            .ok_or(ExofsError::OffsetOverflow)?;
        Ok(gen)
    }

    fn target_copy(&self) -> CopyId {
        match self.durable {
            Some((copy, _)) => copy.other(),
            None => CopyId::B,
        }
    }
}

/// Serializes on-disk catalog persistence (including reserved-zone zero-fill phases)
/// and protects the double-copy catalog state machine so concurrent writers cannot
/// overwrite a newer or active durable catalog copy.
///
/// Why a `SpinLock<CatalogState>` (and not an `AtomicBool` yield loop) is safe here:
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
static PERSIST_LOCK: SpinLock<CatalogState> = SpinLock::new(CatalogState::new());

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeferredFreeEntry {
    extent: FreeExtent,
    release_gen: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveWrite {
    id: u64,
    blob_id: BlobId,
    extent: FreeExtent,
    in_place: bool,
    cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationKind {
    InPlace { mapping: PersistedBlobMapping },
    NewBlocks { mapping: PersistedBlobMapping },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    Published,
    Cancelled,
    Moved,
}

fn clamp_extent(base_lba: u64, blocks: u64, heap_end: Option<u64>) -> Option<FreeExtent> {
    if blocks == 0 {
        return None;
    }
    let clamped_blocks = match heap_end {
        Some(end) => {
            if base_lba >= end {
                return None;
            }
            blocks.min(end - base_lba)
        }
        None => blocks,
    };
    if clamped_blocks == 0 {
        None
    } else {
        Some(FreeExtent {
            base_lba,
            blocks: clamped_blocks,
        })
    }
}

fn merge_free_extents_vec(list: &mut Vec<FreeExtent>) {
    list.sort_by_key(|extent| extent.base_lba);
    let mut write = 0usize;
    let mut read = 0usize;
    while read < list.len() {
        let mut cur = list[read];
        read = read.wrapping_add(1);
        while read < list.len() {
            let next = list[read];
            let cur_end = cur.base_lba.saturating_add(cur.blocks);
            if cur_end < next.base_lba {
                break;
            }
            let next_end = next.base_lba.saturating_add(next.blocks);
            cur.blocks = next_end.saturating_sub(cur.base_lba);
            read = read.wrapping_add(1);
        }
        list[write] = cur;
        write = write.wrapping_add(1);
    }
    list.truncate(write);
}

struct ObjectStoreInner {
    map: BTreeMap<BlobId, PersistedBlobMapping>,
    free_extents: Vec<FreeExtent>,
    next_lba: u64,
    pending_zero_ranges: Vec<(u64, u64)>,
    deferred_free: Vec<DeferredFreeEntry>,
    active_writes: Vec<ActiveWrite>,
}

impl ObjectStoreInner {
    const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            free_extents: Vec::new(),
            next_lba: 0,
            pending_zero_ranges: Vec::new(),
            deferred_free: Vec::new(),
            active_writes: Vec::new(),
        }
    }

    #[cfg(test)]
    fn reset(&mut self) {
        self.map.clear();
        self.free_extents.clear();
        self.next_lba = 0;
        self.pending_zero_ranges.clear();
        self.deferred_free.clear();
        self.active_writes.clear();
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
        let Some(ext) = clamp_extent(base_lba, blocks, heap_end) else {
            return Ok(());
        };
        self.free_extents
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.free_extents.push(ext);
        merge_free_extents_vec(&mut self.free_extents);
        Ok(())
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

    pub fn begin_active_write(&self, blob_id: BlobId) -> ExofsResult<u64> {
        let mut inner = self.inner.lock();
        inner
            .active_writes
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        let id = NEXT_ACTIVE_WRITE_ID.fetch_add(1, Ordering::Relaxed);
        inner.active_writes.push(ActiveWrite {
            id,
            blob_id,
            extent: FreeExtent {
                base_lba: 0,
                blocks: 0,
            },
            in_place: false,
            cancelled: false,
        });
        Ok(id)
    }

    fn is_active_write_cancelled(&self, write_id: u64) -> bool {
        let inner = self.inner.lock();
        let mut i = 0usize;
        while i < inner.active_writes.len() {
            if inner.active_writes[i].id == write_id {
                return inner.active_writes[i].cancelled;
            }
            i = i.wrapping_add(1);
        }
        true
    }

    pub fn finish_active_write(&self, write_id: u64) {
        let mut inner = self.inner.lock();
        if let Some(pos) = inner.active_writes.iter().position(|w| w.id == write_id) {
            inner.active_writes.remove(pos);
        }
    }

    fn has_deferred_free(&self) -> bool {
        !self.inner.lock().deferred_free.is_empty()
    }

    pub fn allocate_for_write(
        &self,
        write_id: u64,
        blob_id: BlobId,
        size_bytes: u64,
        block_size: u32,
        heap_end_lba: u64,
        force_new_blocks: bool,
    ) -> ExofsResult<Option<AllocationKind>> {
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }

        let needed_blocks = blocks_for(size_bytes, block_size as u64)?;
        let mut inner = self.inner.lock();

        let Some(aw_idx) = inner.active_writes.iter().position(|w| w.id == write_id) else {
            return Err(ExofsError::InvalidState);
        };
        if inner.active_writes[aw_idx].cancelled {
            return Ok(None);
        }

        if let Some(&existing) = inner.map.get(&blob_id) {
            if existing.block_size != block_size {
                return Err(ExofsError::InvalidArgument);
            }
            if !force_new_blocks {
                let existing_end = existing
                    .base_lba
                    .checked_add(existing.allocated_blocks)
                    .ok_or(ExofsError::OffsetOverflow)?;
                let in_reserved = existing_end > heap_end_lba;
                if !in_reserved && existing.allocated_blocks >= needed_blocks {
                    // Do not update `size_bytes` in `inner.map` until publication.
                    let mapping = PersistedBlobMapping {
                        base_lba: existing.base_lba,
                        allocated_blocks: existing.allocated_blocks,
                        size_bytes,
                        block_size,
                    };
                    inner.active_writes[aw_idx].extent = FreeExtent {
                        base_lba: existing.base_lba,
                        blocks: existing.allocated_blocks,
                    };
                    inner.active_writes[aw_idx].in_place = true;
                    return Ok(Some(AllocationKind::InPlace { mapping }));
                }
            }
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

        let mapping = PersistedBlobMapping {
            base_lba: start_lba,
            allocated_blocks: needed_blocks,
            size_bytes,
            block_size,
        };
        inner.next_lba = inner.next_lba.max(end_lba);
        inner.active_writes[aw_idx].extent = FreeExtent {
            base_lba: start_lba,
            blocks: needed_blocks,
        };
        inner.active_writes[aw_idx].in_place = false;
        Ok(Some(AllocationKind::NewBlocks { mapping }))
    }

    pub fn publish_allocation(
        &self,
        write_id: u64,
        blob_id: BlobId,
        kind: AllocationKind,
        heap_end_lba: u64,
    ) -> ExofsResult<PublishOutcome> {
        let mut inner = self.inner.lock();
        let Some(aw_idx) = inner.active_writes.iter().position(|w| w.id == write_id) else {
            return Err(ExofsError::InvalidState);
        };

        if inner.active_writes[aw_idx].cancelled {
            match kind {
                AllocationKind::NewBlocks { mapping } => {
                    if inner
                        .add_free_extent(
                            mapping.base_lba,
                            mapping.allocated_blocks,
                            Some(heap_end_lba),
                        )
                        .is_ok()
                    {
                        inner.active_writes.remove(aw_idx);
                    } else {
                        // Keep cancelled new-block entry so its blocks stay
                        // serialized as free in snapshots and recovered on reboot.
                        inner.active_writes[aw_idx].in_place = false;
                    }
                }
                AllocationKind::InPlace { .. } => {
                    inner.active_writes.remove(aw_idx);
                }
            }
            return Ok(PublishOutcome::Cancelled);
        }

        match kind {
            AllocationKind::NewBlocks { mapping } => {
                if let Some(&current) = inner.map.get(&blob_id) {
                    let needs_pending_zero = current.allocated_blocks > 0
                        && current
                            .base_lba
                            .saturating_add(current.allocated_blocks)
                            > heap_end_lba;
                    let clamped =
                        clamp_extent(current.base_lba, current.allocated_blocks, Some(heap_end_lba));

                    // Pre-reserve all lists before any state mutation.
                    if needs_pending_zero {
                        inner
                            .pending_zero_ranges
                            .try_reserve(1)
                            .map_err(|_| ExofsError::NoMemory)?;
                    }
                    if clamped.is_some() {
                        inner
                            .deferred_free
                            .try_reserve(1)
                            .map_err(|_| ExofsError::NoMemory)?;
                    }

                    inner.record_pending_zero(
                        current.base_lba,
                        current.allocated_blocks,
                        heap_end_lba,
                    )?;
                    if let Some(ext) = clamped {
                        inner.deferred_free.push(DeferredFreeEntry {
                            extent: ext,
                            release_gen: None,
                        });
                    }
                }
                inner.map.insert(blob_id, mapping);
                inner.active_writes.remove(aw_idx);
                Ok(PublishOutcome::Published)
            }
            AllocationKind::InPlace { mapping } => {
                if let Some(existing) = inner.map.get_mut(&blob_id) {
                    if existing.base_lba == mapping.base_lba
                        && existing.allocated_blocks == mapping.allocated_blocks
                    {
                        existing.size_bytes = mapping.size_bytes;
                        inner.active_writes.remove(aw_idx);
                        return Ok(PublishOutcome::Published);
                    }
                }
                // Blob was moved (different blocks) concurrently: clear in-place
                // protection on the old range, keep the active write entry alive
                // across the single forced-new-blocks retry so any delete during
                // retry is still observed.
                inner.active_writes[aw_idx].extent = FreeExtent {
                    base_lba: 0,
                    blocks: 0,
                };
                inner.active_writes[aw_idx].in_place = false;
                Ok(PublishOutcome::Moved)
            }
        }
    }

    pub fn abort_allocation(&self, write_id: u64, kind: AllocationKind, heap_end_lba: u64) {
        let mut inner = self.inner.lock();
        let Some(aw_idx) = inner.active_writes.iter().position(|w| w.id == write_id) else {
            return;
        };
        match kind {
            AllocationKind::InPlace { .. } => {
                inner.active_writes.remove(aw_idx);
            }
            AllocationKind::NewBlocks { mapping } => {
                if inner
                    .add_free_extent(
                        mapping.base_lba,
                        mapping.allocated_blocks,
                        Some(heap_end_lba),
                    )
                    .is_ok()
                {
                    inner.active_writes.remove(aw_idx);
                } else {
                    // Keep cancelled entry so snapshots still report the blocks as free.
                    inner.active_writes[aw_idx].cancelled = true;
                    inner.active_writes[aw_idx].in_place = false;
                }
            }
        }
    }

    pub fn free_lba(&self, blob_id: &BlobId) -> ExofsResult<Option<PersistedBlobMapping>> {
        let heap_end = current_disk_heap_end_lba();
        let mut inner = self.inner.lock();
        if let Some(&mapping) = inner.map.get(blob_id) {
            let needs_pending_zero = match heap_end {
                Some(end) => {
                    mapping.allocated_blocks > 0
                        && mapping.base_lba.saturating_add(mapping.allocated_blocks) > end
                }
                None => false,
            };
            let clamped = clamp_extent(mapping.base_lba, mapping.allocated_blocks, heap_end);

            // Pre-reserve all lists before any state mutation.
            if needs_pending_zero {
                inner
                    .pending_zero_ranges
                    .try_reserve(1)
                    .map_err(|_| ExofsError::NoMemory)?;
            }
            if clamped.is_some() {
                inner
                    .deferred_free
                    .try_reserve(1)
                    .map_err(|_| ExofsError::NoMemory)?;
            }

            let mut i = 0usize;
            while i < inner.active_writes.len() {
                if inner.active_writes[i].blob_id == *blob_id {
                    inner.active_writes[i].cancelled = true;
                }
                i = i.wrapping_add(1);
            }

            if let Some(end) = heap_end {
                inner.record_pending_zero(mapping.base_lba, mapping.allocated_blocks, end)?;
            }
            inner.map.remove(blob_id);
            if let Some(ext) = clamped {
                inner.deferred_free.push(DeferredFreeEntry {
                    extent: ext,
                    release_gen: None,
                });
            }
            Ok(Some(mapping))
        } else {
            // Blob absent from map (e.g. creation in progress): still cancel any
            // active writes for this blob_id.
            let mut i = 0usize;
            while i < inner.active_writes.len() {
                if inner.active_writes[i].blob_id == *blob_id {
                    inner.active_writes[i].cancelled = true;
                }
                i = i.wrapping_add(1);
            }
            Ok(None)
        }
    }

    fn release_deferred(&self, durable_gen: u64) {
        let mut inner = self.inner.lock();
        let mut i = 0usize;
        while i < inner.deferred_free.len() {
            let entry = inner.deferred_free[i];
            let gen_ready = match entry.release_gen {
                Some(g) => durable_gen >= g,
                None => false,
            };
            if !gen_ready {
                i = i.wrapping_add(1);
                continue;
            }
            // Protect any active in-place write whose range overlaps this deferred
            // extent (prevents B7 block reuse while in-place write is still running).
            let mut blocked_by_in_place = false;
            let mut w = 0usize;
            while w < inner.active_writes.len() {
                let aw = inner.active_writes[w];
                if aw.in_place
                    && ranges_overlap(
                        entry.extent.base_lba,
                        entry.extent.blocks,
                        aw.extent.base_lba,
                        aw.extent.blocks,
                    )
                {
                    blocked_by_in_place = true;
                    break;
                }
                w = w.wrapping_add(1);
            }
            if blocked_by_in_place {
                i = i.wrapping_add(1);
                continue;
            }
            if inner
                .add_free_extent(entry.extent.base_lba, entry.extent.blocks, None)
                .is_ok()
            {
                inner.deferred_free.remove(i);
            } else {
                // Keep entry on NoMemory so it is retried later.
                i = i.wrapping_add(1);
            }
        }
    }

    fn snapshot_catalog_and_pending_zeros(
        &self,
        block_size: u32,
        exclude_pending: &[(u64, u64)],
        gen: u64,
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

        let mut inner = self.inner.lock();
        let total_mappings = inner
            .map
            .len()
            .checked_add(inner.pending_zero_ranges.len())
            .ok_or(ExofsError::OffsetOverflow)?;
        let mut mappings = Vec::new();
        mappings
            .try_reserve(total_mappings)
            .map_err(|_| ExofsError::NoMemory)?;

        let mut reserved_new_count = 0usize;
        let mut w = 0usize;
        while w < inner.active_writes.len() {
            let aw = inner.active_writes[w];
            if !aw.in_place && aw.extent.blocks > 0 {
                reserved_new_count = reserved_new_count.saturating_add(1);
            }
            w = w.wrapping_add(1);
        }
        let total_free = inner
            .free_extents
            .len()
            .checked_add(inner.deferred_free.len())
            .and_then(|v| v.checked_add(reserved_new_count))
            .ok_or(ExofsError::OffsetOverflow)?;
        let mut free_extents = Vec::new();
        free_extents
            .try_reserve(total_free)
            .map_err(|_| ExofsError::NoMemory)?;
        let mut pending_zeros = Vec::new();
        pending_zeros
            .try_reserve(inner.pending_zero_ranges.len())
            .map_err(|_| ExofsError::NoMemory)?;

        // Stamp un-snapshotted deferred_free entries with this snapshot's generation
        // in the same critical section as copying the table.
        let mut d = 0usize;
        while d < inner.deferred_free.len() {
            if inner.deferred_free[d].release_gen.is_none() {
                inner.deferred_free[d].release_gen = Some(gen);
            }
            d = d.wrapping_add(1);
        }

        for (blob_id, mapping) in inner.map.iter() {
            mappings.push((*blob_id, *mapping));
        }

        let mut i = 0usize;
        while i < inner.free_extents.len() {
            free_extents.push(inner.free_extents[i]);
            i = i.wrapping_add(1);
        }
        let mut df = 0usize;
        while df < inner.deferred_free.len() {
            free_extents.push(inner.deferred_free[df].extent);
            df = df.wrapping_add(1);
        }
        let mut aw_i = 0usize;
        while aw_i < inner.active_writes.len() {
            let aw = inner.active_writes[aw_i];
            if !aw.in_place && aw.extent.blocks > 0 {
                free_extents.push(aw.extent);
            }
            aw_i = aw_i.wrapping_add(1);
        }
        merge_free_extents_vec(&mut free_extents);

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
        inner.deferred_free.clear();
        inner.active_writes.clear();
        Ok(())
    }

    #[cfg(test)]
    pub fn reset_all(&self) {
        let mut persist = PERSIST_LOCK.lock();
        let mut inner = self.inner.lock();
        inner.reset();
        persist.reset();
        CATALOG_LOADED.store(false, Ordering::Release);
        CATALOG_LOAD_FAILED.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn test_accounting_snapshot(&self) -> StoreAccountingSnapshot {
        let inner = self.inner.lock();
        StoreAccountingSnapshot {
            mappings: inner.map.iter().map(|(&k, &v)| (k, v)).collect(),
            free_extents: inner
                .free_extents
                .iter()
                .map(|e| (e.base_lba, e.blocks))
                .collect(),
            deferred_free: inner
                .deferred_free
                .iter()
                .map(|d| (d.extent.base_lba, d.extent.blocks, d.release_gen))
                .collect(),
            active_writes: inner
                .active_writes
                .iter()
                .map(|w| {
                    (
                        w.id,
                        w.blob_id,
                        w.extent.base_lba,
                        w.extent.blocks,
                        w.in_place,
                        w.cancelled,
                    )
                })
                .collect(),
            next_lba: inner.next_lba,
        }
    }
}

#[cfg(test)]
pub(crate) struct StoreAccountingSnapshot {
    pub mappings: Vec<(BlobId, PersistedBlobMapping)>,
    pub free_extents: Vec<(u64, u64)>,
    pub deferred_free: Vec<(u64, u64, Option<u64>)>,
    pub active_writes: Vec<(u64, BlobId, u64, u64, bool, bool)>,
    pub next_lba: u64,
}

#[cfg(test)]
pub(crate) fn test_serialize_catalog_v2(
    mappings: &[(BlobId, PersistedBlobMapping)],
    free_extents: &[(u64, u64)],
    next_lba: u64,
    block_size: usize,
    generation: u64,
    max_blocks: u64,
) -> ExofsResult<Vec<u8>> {
    let free: Vec<FreeExtent> = free_extents
        .iter()
        .map(|&(base_lba, blocks)| FreeExtent { base_lba, blocks })
        .collect();
    serialize_catalog_v2(mappings, &free, next_lba, block_size, generation, max_blocks)
}

#[cfg(test)]
pub(crate) fn test_catalog_state() -> (Option<(bool, u64)>, Option<(bool, u64)>, u64, bool) {
    let s = PERSIST_LOCK.lock();
    let is_a = |c: CopyId| matches!(c, CopyId::A);
    (
        s.durable.map(|(c, g)| (is_a(c), g)),
        s.written.map(|(c, g)| (is_a(c), g)),
        s.next_gen,
        s.copy_a_outdated,
    )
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

struct ParsedCatalog {
    mappings: Vec<(BlobId, PersistedBlobMapping)>,
    free_extents: Vec<FreeExtent>,
    next_lba: u64,
    generation: u64,
    raw_len: u64,
}

enum CopyStatus {
    AllZero,
    ValidV2(ParsedCatalog),
    ValidV1(ParsedCatalog),
    UnknownVersion,
    Damaged(ExofsError),
}

fn compute_v2_checksum(buf: &[u8], payload_len: usize) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&buf[0..40]);
    hasher.update(&buf[OBJECT_INDEX_HEADER_SIZE_V2..payload_len]);
    *hasher.finalize().as_bytes()
}

fn ct_eq_32(a: &[u8], b: &[u8; 32]) -> bool {
    if a.len() != 32 {
        return false;
    }
    let mut diff = 0u8;
    let mut i = 0usize;
    while i < 32 {
        diff |= a[i] ^ b[i];
        i = i.wrapping_add(1);
    }
    diff == 0
}

fn serialize_catalog_v2(
    mappings: &[(BlobId, PersistedBlobMapping)],
    free_extents: &[FreeExtent],
    next_lba: u64,
    block_size: usize,
    generation: u64,
    max_blocks: u64,
) -> ExofsResult<Vec<u8>> {
    if block_size == 0 || max_blocks == 0 || generation == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let mapping_count_u32 = u32::try_from(mappings.len()).map_err(|_| ExofsError::NoSpace)?;
    let free_count_u32 = u32::try_from(free_extents.len()).map_err(|_| ExofsError::NoSpace)?;
    let max_blocks_usize = usize::try_from(max_blocks).map_err(|_| ExofsError::OffsetOverflow)?;
    let total = block_size
        .checked_mul(max_blocks_usize)
        .ok_or(ExofsError::OffsetOverflow)?;
    let mappings_bytes = mappings
        .len()
        .checked_mul(OBJECT_INDEX_ENTRY_SIZE)
        .ok_or(ExofsError::OffsetOverflow)?;
    let free_bytes = free_extents
        .len()
        .checked_mul(OBJECT_INDEX_FREE_ENTRY_SIZE)
        .ok_or(ExofsError::OffsetOverflow)?;
    let payload_len = OBJECT_INDEX_HEADER_SIZE_V2
        .checked_add(mappings_bytes)
        .and_then(|v| v.checked_add(free_bytes))
        .ok_or(ExofsError::OffsetOverflow)?;
    if payload_len > total {
        return Err(ExofsError::NoSpace);
    }
    let used_blocks = payload_len.div_ceil(block_size).clamp(1, max_blocks_usize);
    let write_len = used_blocks
        .checked_mul(block_size)
        .ok_or(ExofsError::OffsetOverflow)?;
    let mut buf = Vec::new();
    buf.try_reserve(write_len).map_err(|_| ExofsError::NoMemory)?;

    push_u32(&mut buf, OBJECT_INDEX_MAGIC);
    push_u16(&mut buf, OBJECT_INDEX_VERSION_V2);
    push_u16(&mut buf, 0);
    push_u64(&mut buf, generation);
    push_u32(&mut buf, mapping_count_u32);
    push_u32(&mut buf, free_count_u32);
    push_u64(&mut buf, next_lba);
    push_u64(&mut buf, payload_len as u64);
    buf.extend_from_slice(&[0u8; 32]); // placeholder for BLAKE3 checksum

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

    debug_assert_eq!(buf.len(), payload_len);
    let checksum = compute_v2_checksum(&buf, payload_len);
    buf[40..72].copy_from_slice(&checksum);

    buf.resize(write_len, 0);
    Ok(buf)
}

fn deserialize_catalog_v2(buf: &[u8]) -> ExofsResult<Option<ParsedCatalog>> {
    if buf.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    if buf.len() < OBJECT_INDEX_HEADER_SIZE_V2 {
        return Err(ExofsError::CorruptedStructure);
    }
    let magic = read_u32(buf, 0)?;
    if magic != OBJECT_INDEX_MAGIC {
        return Err(ExofsError::InvalidMagic);
    }
    let version = read_u16(buf, 4)?;
    if version != OBJECT_INDEX_VERSION_V2 {
        return Err(ExofsError::IncompatibleVersion);
    }
    let generation = read_u64(buf, 8)?;
    if generation == 0 {
        return Err(ExofsError::CorruptedStructure);
    }
    let mapping_count_u32 = read_u32(buf, 16)?;
    let free_count_u32 = read_u32(buf, 20)?;
    let next_lba = read_u64(buf, 24)?;
    let payload_len_u64 = read_u64(buf, 32)?;

    if payload_len_u64 < OBJECT_INDEX_HEADER_SIZE_V2 as u64 {
        return Err(ExofsError::CorruptedStructure);
    }
    let expected_len = (OBJECT_INDEX_HEADER_SIZE_V2 as u64)
        .checked_add(
            (mapping_count_u32 as u64)
                .checked_mul(OBJECT_INDEX_ENTRY_SIZE as u64)
                .ok_or(ExofsError::CorruptedStructure)?,
        )
        .and_then(|v| {
            v.checked_add(
                (free_count_u32 as u64)
                    .checked_mul(OBJECT_INDEX_FREE_ENTRY_SIZE as u64)?,
            )
        })
        .ok_or(ExofsError::CorruptedStructure)?;
    if expected_len != payload_len_u64 {
        return Err(ExofsError::CorruptedStructure);
    }
    let payload_len = usize::try_from(payload_len_u64).map_err(|_| ExofsError::CorruptedStructure)?;
    if payload_len > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }

    let expected_checksum = compute_v2_checksum(buf, payload_len);
    if !ct_eq_32(&buf[40..72], &expected_checksum) {
        return Err(ExofsError::ChecksumMismatch);
    }

    let mapping_count = mapping_count_u32 as usize;
    let free_count = free_count_u32 as usize;
    let mut mappings = Vec::new();
    mappings
        .try_reserve(mapping_count)
        .map_err(|_| ExofsError::NoMemory)?;
    let mut off = OBJECT_INDEX_HEADER_SIZE_V2;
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

    Ok(Some(ParsedCatalog {
        mappings,
        free_extents,
        next_lba,
        generation,
        raw_len: payload_len_u64,
    }))
}

fn deserialize_catalog(buf: &[u8]) -> ExofsResult<Option<ParsedCatalog>> {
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
    let mapping_count_u32 = read_u32(buf, 16)?;
    let free_count_u32 = read_u32(buf, 20)?;
    let needed_u64 = (OBJECT_INDEX_HEADER_SIZE as u64)
        .checked_add(
            (mapping_count_u32 as u64)
                .checked_mul(OBJECT_INDEX_ENTRY_SIZE as u64)
                .ok_or(ExofsError::CorruptedStructure)?,
        )
        .and_then(|v| {
            v.checked_add(
                (free_count_u32 as u64)
                    .checked_mul(OBJECT_INDEX_FREE_ENTRY_SIZE as u64)?,
            )
        })
        .ok_or(ExofsError::CorruptedStructure)?;
    let needed = usize::try_from(needed_u64).map_err(|_| ExofsError::CorruptedStructure)?;
    if needed > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }

    let mapping_count = mapping_count_u32 as usize;
    let free_count = free_count_u32 as usize;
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

    Ok(Some(ParsedCatalog {
        mappings,
        free_extents,
        next_lba,
        generation: 0,
        raw_len: needed_u64,
    }))
}

fn classify_copy(buf: &[u8], allow_v1: bool) -> ExofsResult<CopyStatus> {
    if buf.iter().all(|&b| b == 0) {
        return Ok(CopyStatus::AllZero);
    }
    if buf.len() < 6 {
        return Ok(CopyStatus::Damaged(ExofsError::CorruptedStructure));
    }
    let magic = read_u32(buf, 0)?;
    if magic != OBJECT_INDEX_MAGIC {
        return Ok(CopyStatus::Damaged(ExofsError::InvalidMagic));
    }
    let version = read_u16(buf, 4)?;
    if version == OBJECT_INDEX_VERSION_V2 {
        match deserialize_catalog_v2(buf) {
            Ok(Some(parsed)) => Ok(CopyStatus::ValidV2(parsed)),
            Ok(None) => Ok(CopyStatus::AllZero),
            Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
            Err(e) => Ok(CopyStatus::Damaged(e)),
        }
    } else if version == OBJECT_INDEX_VERSION && allow_v1 {
        match deserialize_catalog(buf) {
            Ok(Some(parsed)) => Ok(CopyStatus::ValidV1(parsed)),
            Ok(None) => Ok(CopyStatus::AllZero),
            Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
            Err(e) => Ok(CopyStatus::Damaged(e)),
        }
    } else {
        Ok(CopyStatus::UnknownVersion)
    }
}

fn validate_catalog_entries_against_zones(
    parsed: &ParsedCatalog,
    copy_layout: CatalogCopyLayout,
) -> ExofsResult<()> {
    let mut i = 0usize;
    while i < parsed.mappings.len() {
        let m = parsed.mappings[i].1;
        if m.base_lba.checked_add(m.allocated_blocks).is_none() {
            return Err(ExofsError::CorruptedStructure);
        }
        if ranges_overlap(
            m.base_lba,
            m.allocated_blocks,
            copy_layout.lba_a,
            copy_layout.blocks_a,
        ) || ranges_overlap(
            m.base_lba,
            m.allocated_blocks,
            copy_layout.lba_b,
            copy_layout.blocks_b,
        ) {
            return Err(ExofsError::CorruptedStructure);
        }
        i = i.wrapping_add(1);
    }
    let mut j = 0usize;
    while j < parsed.free_extents.len() {
        let ext = parsed.free_extents[j];
        if ext.base_lba.checked_add(ext.blocks).is_none() {
            return Err(ExofsError::CorruptedStructure);
        }
        if ranges_overlap(
            ext.base_lba,
            ext.blocks,
            copy_layout.lba_a,
            copy_layout.blocks_a,
        ) || ranges_overlap(
            ext.base_lba,
            ext.blocks,
            copy_layout.lba_b,
            copy_layout.blocks_b,
        ) {
            return Err(ExofsError::CorruptedStructure);
        }
        j = j.wrapping_add(1);
    }
    Ok(())
}

#[inline]
pub(crate) fn maybe_yield_io() {
    crate::scheduler::core::switch::maybe_yield_kthread();
}

fn write_catalog_copy(
    device: &dyn crate::fs::exofs::recovery::boot_recovery::BlockDevice,
    buf: &[u8],
    block_size: usize,
    start_lba: u64,
) -> ExofsResult<()> {
    let mut lba = start_lba;
    let mut pos = 0usize;
    while pos < buf.len() {
        device.write_block(lba, &buf[pos..pos + block_size])?;
        lba = lba.saturating_add(1);
        pos = pos.saturating_add(block_size);
        maybe_yield_io();
    }
    Ok(())
}

fn read_catalog_copy(
    device: &dyn crate::fs::exofs::recovery::boot_recovery::BlockDevice,
    block_size: usize,
    start_lba: u64,
    blocks: u64,
) -> ExofsResult<Vec<u8>> {
    let blocks_usize = usize::try_from(blocks).map_err(|_| ExofsError::OffsetOverflow)?;
    let total = block_size
        .checked_mul(blocks_usize)
        .ok_or(ExofsError::OffsetOverflow)?;
    let mut buf = Vec::new();
    buf.try_reserve(total).map_err(|_| ExofsError::NoMemory)?;
    buf.resize(total, 0);
    let mut lba = start_lba;
    let mut pos = 0usize;
    while pos < total {
        device.read_block(lba, &mut buf[pos..pos + block_size])?;
        lba = lba.saturating_add(1);
        pos = pos.saturating_add(block_size);
    }
    Ok(buf)
}

fn flush_and_promote(
    device: &dyn crate::fs::exofs::recovery::boot_recovery::BlockDevice,
    state: &mut CatalogState,
) -> ExofsResult<()> {
    if device.flush().is_err() {
        state.written = None;
        return Err(ExofsError::NvmeFlushFailed);
    }
    if let Some(w) = state.written.take() {
        state.durable = Some(w);
    }
    Ok(())
}

pub fn persist_catalog_to_global_disk() -> ExofsResult<bool> {
    persist_catalog_to_global_disk_with_sync(true)
}

/// Persists the in-memory object catalog to the global disk using the v2
/// alternating double-copy protocol under `PERSIST_LOCK`.
///
/// Protocol overview:
/// - **Data before catalog:** `persist_blob_data_if_disk_options` allocates blocks
///   without publishing them, writes all data blocks first, and only publishes the
///   mapping into `OBJECT_STORE.inner` once the write succeeds. Every catalog
///   persistence then issues an initial `flush` before writing the inactive copy,
///   ensuring referenced data blocks and any previously written catalog copy are
///   durable before the new copy lands on disk.
/// - **Alternating double copies (v2):** Copy A (LBA 64..192, or 64..128 on small
///   volumes with `heap_end_lba <= 769`) and Copy B (LBA 192..320, or 128..192 on
///   small volumes) alternate with a monotonically increasing `u64` generation and
///   a BLAKE3 checksum covering the header and payload. Persistence always writes
///   the copy that is NOT currently durable; on write/flush failure, `written` is
///   cleared while `durable` stays intact and `next_gen` never rolls back.
/// - **Deferred block release:** Freed/replaced extents are appended to
///   `deferred_free` with `release_gen = None`, stamped with `Some(gen)` inside
///   the snapshot critical section, and moved back to `free_extents` only once
///   `durable.generation >= gen` and no active in-place write overlaps them.
/// - **First persistence on a legacy v1 or virgin disk (`copy_a_outdated`):**
///   Verifies copy size (including that any legacy v1 catalog on a small volume
///   fits in the first 64 blocks), flushes, writes Copy B (if not already durable)
///   and flushes, then writes Copy A with the next generation and flushes.
/// - **Reserved-zone zero-fill (`pending_zero_ranges` non-empty):** Runs the
///   3-phase protocol (Phase A writes catalog with zero-pending markers and flushes,
///   Phase B zeroes reserved blocks and flushes, Phase C reserves a generation,
///   re-snapshots without those markers, flushes, writes the inactive copy,
///   flushes, and clears the processed ranges).
///
/// Known out-of-scope limitation (B6): rewriting an existing file in place (when
/// its new size fits in its already-allocated blocks) writes directly over those
/// blocks. A power loss mid-rewrite can leave a mix of old and new file blocks,
/// undetected because file payloads carry no checksum.
pub(crate) fn persist_catalog_to_global_disk_with_sync(sync: bool) -> ExofsResult<bool> {
    if !virtio_adapter::has_global_disk() {
        return Ok(false);
    }
    if CATALOG_LOAD_FAILED.load(Ordering::Acquire)
        || !CATALOG_LOADED.load(Ordering::Acquire)
    {
        return Err(ExofsError::InvalidState);
    }
    let mut state = PERSIST_LOCK.lock();
    let res = virtio_adapter::with_global_disk(|device| {
        let block_size_u32 = device.block_size();
        let block_size = block_size_u32 as usize;
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size_u32 as u64);
        let heap_end =
            layout::heap_end_lba(disk_size, block_size_u32 as u64).ok_or(ExofsError::NoSpace)?;
        let copy_layout = catalog_copy_params(heap_end).ok_or(ExofsError::NoSpace)?;
        state.is_small_volume = copy_layout.is_small_volume;

        let pending_zeros: Vec<(u64, u64)>;

        if state.copy_a_outdated {
            // Size check before any disk write: on a small volume, the legacy v1
            // catalog as read from disk must fit in Copy A's 64 blocks so writing
            // Copy B at LBA 128..192 cannot overwrite its tail.
            if copy_layout.is_small_volume {
                if let Some(v1_len) = state.v1_raw_len {
                    let max_a_bytes = copy_layout
                        .blocks_a
                        .checked_mul(block_size_u32 as u64)
                        .ok_or(ExofsError::OffsetOverflow)?;
                    if v1_len > max_a_bytes {
                        return Err(ExofsError::NoSpace);
                    }
                }
            }

            let b_already_durable = matches!(state.durable, Some((CopyId::B, _)));

            if !b_already_durable {
                let gen_b = state.reserve_gen()?;
                let (mappings, free_extents, next_lba, pz) =
                    OBJECT_STORE.snapshot_catalog_and_pending_zeros(block_size_u32, &[], gen_b)?;
                pending_zeros = pz;
                let buf_b = serialize_catalog_v2(
                    &mappings,
                    &free_extents,
                    next_lba,
                    block_size,
                    gen_b,
                    copy_layout.blocks_b,
                )?;
                let gen_a = state.reserve_gen()?;
                let buf_a = serialize_catalog_v2(
                    &mappings,
                    &free_extents,
                    next_lba,
                    block_size,
                    gen_a,
                    copy_layout.blocks_a,
                )?;

                flush_and_promote(device, &mut state)?;

                if let Err(e) = write_catalog_copy(device, &buf_b, block_size, copy_layout.lba_b) {
                    state.written = None;
                    return Err(e);
                }
                state.written = Some((CopyId::B, gen_b));
                flush_and_promote(device, &mut state)?;

                if let Err(e) = write_catalog_copy(device, &buf_a, block_size, copy_layout.lba_a) {
                    state.written = None;
                    return Err(e);
                }
                state.written = Some((CopyId::A, gen_a));
                flush_and_promote(device, &mut state)?;
            } else {
                let gen_a = state.reserve_gen()?;
                let (mappings, free_extents, next_lba, pz) =
                    OBJECT_STORE.snapshot_catalog_and_pending_zeros(block_size_u32, &[], gen_a)?;
                pending_zeros = pz;
                let buf_a = serialize_catalog_v2(
                    &mappings,
                    &free_extents,
                    next_lba,
                    block_size,
                    gen_a,
                    copy_layout.blocks_a,
                )?;

                flush_and_promote(device, &mut state)?;

                if let Err(e) = write_catalog_copy(device, &buf_a, block_size, copy_layout.lba_a) {
                    state.written = None;
                    return Err(e);
                }
                state.written = Some((CopyId::A, gen_a));
                flush_and_promote(device, &mut state)?;
            }

            state.copy_a_outdated = false;
            state.v1_raw_len = None;

            if pending_zeros.is_empty() {
                return Ok(true);
            }
        } else {
            let gen = state.reserve_gen()?;
            let (mappings, free_extents, next_lba, pz) =
                OBJECT_STORE.snapshot_catalog_and_pending_zeros(block_size_u32, &[], gen)?;
            pending_zeros = pz;

            let buf = serialize_catalog_v2(
                &mappings,
                &free_extents,
                next_lba,
                block_size,
                gen,
                copy_layout.blocks_a,
            )?;

            // Mandatory initial flush: makes prior data writes durable and promotes
            // any previously written copy so we never overwrite the sole durable copy.
            flush_and_promote(device, &mut state)?;

            let target = state.target_copy();
            if let Err(e) =
                write_catalog_copy(device, &buf, block_size, copy_layout.lba_for(target))
            {
                state.written = None;
                return Err(e);
            }
            state.written = Some((target, gen));

            if pending_zeros.is_empty() {
                if sync {
                    flush_and_promote(device, &mut state)?;
                }
                return Ok(true);
            }

            // Phase A flush for the 3-phase reserved-zone zero-fill protocol.
            flush_and_promote(device, &mut state)?;
        }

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
        flush_and_promote(device, &mut state)?;

        // Phase C: Reserve generation, take a fresh snapshot excluding markers for
        // ranges zeroed in Phase B, flush (making any files published since Phase A
        // durable), write the inactive copy, flush, and only then clear the ranges.
        let gen_c = state.reserve_gen()?;
        let (phase_c_mappings, phase_c_free, phase_c_next, _) = OBJECT_STORE
            .snapshot_catalog_and_pending_zeros(block_size_u32, &pending_zeros, gen_c)?;
        let phase_c_buf = serialize_catalog_v2(
            &phase_c_mappings,
            &phase_c_free,
            phase_c_next,
            block_size,
            gen_c,
            copy_layout.blocks_a,
        )?;
        flush_and_promote(device, &mut state)?;

        let target_c = state.target_copy();
        if let Err(e) =
            write_catalog_copy(device, &phase_c_buf, block_size, copy_layout.lba_for(target_c))
        {
            state.written = None;
            return Err(e);
        }
        state.written = Some((target_c, gen_c));
        flush_and_promote(device, &mut state)?;
        OBJECT_STORE.clear_pending_zero_ranges(&pending_zeros);

        Ok(true)
    });

    if let Some((_, durable_gen)) = state.durable {
        OBJECT_STORE.release_deferred(durable_gen);
    }

    res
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

    let (loaded, new_state, emit_recovery_trace) = virtio_adapter::with_global_disk(|device| {
        let block_size_u32 = device.block_size();
        let block_size = block_size_u32 as usize;
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size_u32 as u64);
        let heap_end = layout::heap_end_lba(disk_size, block_size_u32 as u64);
        let Some(copy_layout) = heap_end.and_then(catalog_copy_params) else {
            // Disk below MIN_DISK_SIZE with heap_end_lba <= 192: no space for Copy B.
            // Allow virgin load (if blank) so any write cleanly fails with NoSpace.
            return Ok((
                None,
                CatalogState {
                    durable: None,
                    written: None,
                    next_gen: 1,
                    is_small_volume: true,
                    copy_a_outdated: true,
                    v1_raw_len: None,
                },
                false,
            ));
        };

        let buf_a = read_catalog_copy(device, block_size, copy_layout.lba_a, copy_layout.blocks_a)?;
        let buf_b = read_catalog_copy(device, block_size, copy_layout.lba_b, copy_layout.blocks_b)?;

        let status_b = classify_copy(&buf_b, false)?;

        // On a small volume, a legacy v1 catalog may span beyond the first 64
        // blocks into LBA 128..192. Only assemble the combined 128-block buffer
        // when Copy B is neither a valid v2 copy nor an unknown version.
        let mut status_a = classify_copy(&buf_a, true)?;
        if copy_layout.is_small_volume
            && matches!(status_a, CopyStatus::Damaged(ExofsError::CorruptedStructure))
            && !matches!(status_b, CopyStatus::ValidV2(_) | CopyStatus::UnknownVersion)
            && buf_a.len() >= 6
            && read_u32(&buf_a, 0)? == OBJECT_INDEX_MAGIC
            && read_u16(&buf_a, 4)? == OBJECT_INDEX_VERSION
        {
            let combined_len = buf_a
                .len()
                .checked_add(buf_b.len())
                .ok_or(ExofsError::OffsetOverflow)?;
            let mut combined = Vec::new();
            combined
                .try_reserve(combined_len)
                .map_err(|_| ExofsError::NoMemory)?;
            combined.extend_from_slice(&buf_a);
            combined.extend_from_slice(&buf_b);
            status_a = classify_copy(&combined, true)?;
        }

        if matches!(status_a, CopyStatus::UnknownVersion)
            || matches!(status_b, CopyStatus::UnknownVersion)
        {
            return Err(ExofsError::IncompatibleVersion);
        }

        let (selected, state, recovery_trace) = match (status_a, status_b) {
            (CopyStatus::ValidV2(a), CopyStatus::ValidV2(b)) => {
                let (copy, chosen) = if b.generation > a.generation {
                    (CopyId::B, b)
                } else {
                    (CopyId::A, a)
                };
                let next_gen = chosen
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                (
                    Some(chosen),
                    CatalogState {
                        durable: Some((copy, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: false,
                        v1_raw_len: None,
                    },
                    false,
                )
            }
            (CopyStatus::ValidV2(a), CopyStatus::AllZero | CopyStatus::Damaged(_)) => {
                let next_gen = a
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                (
                    Some(a),
                    CatalogState {
                        durable: Some((CopyId::A, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: false,
                        v1_raw_len: None,
                    },
                    true,
                )
            }
            (CopyStatus::AllZero, CopyStatus::ValidV2(b)) => {
                let next_gen = b
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                (
                    Some(b),
                    CatalogState {
                        durable: Some((CopyId::B, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: true,
                        v1_raw_len: None,
                    },
                    false,
                )
            }
            (CopyStatus::ValidV1(a), CopyStatus::ValidV2(b)) => {
                let next_gen = b
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                let a_raw_len = a.raw_len;
                (
                    Some(b),
                    CatalogState {
                        durable: Some((CopyId::B, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: true,
                        v1_raw_len: Some(a_raw_len),
                    },
                    false,
                )
            }
            (CopyStatus::Damaged(_), CopyStatus::ValidV2(b)) => {
                let next_gen = b
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                (
                    Some(b),
                    CatalogState {
                        durable: Some((CopyId::B, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: false,
                        v1_raw_len: None,
                    },
                    true,
                )
            }
            (CopyStatus::ValidV1(a), CopyStatus::AllZero | CopyStatus::Damaged(_)) => {
                let raw_len = a.raw_len;
                (
                    Some(a),
                    CatalogState {
                        durable: Some((CopyId::A, 0)),
                        written: None,
                        next_gen: 1,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: true,
                        v1_raw_len: Some(raw_len),
                    },
                    false,
                )
            }
            (CopyStatus::AllZero, CopyStatus::AllZero | CopyStatus::Damaged(_)) => (
                None,
                CatalogState {
                    durable: None,
                    written: None,
                    next_gen: 1,
                    is_small_volume: copy_layout.is_small_volume,
                    copy_a_outdated: true,
                    v1_raw_len: None,
                },
                false,
            ),
            (CopyStatus::Damaged(err_a), CopyStatus::AllZero | CopyStatus::Damaged(_)) => {
                return Err(err_a);
            }
            (CopyStatus::UnknownVersion, _)
            | (_, CopyStatus::UnknownVersion)
            | (_, CopyStatus::ValidV1(_)) => {
                return Err(ExofsError::IncompatibleVersion);
            }
        };

        if let Some(ref parsed) = selected {
            validate_catalog_entries_against_zones(parsed, copy_layout)?;
        }

        Ok((
            selected.map(|p| (p.mappings, p.free_extents, p.next_lba, heap_end)),
            state,
            recovery_trace,
        ))
    })?;

    {
        let mut persist = PERSIST_LOCK.lock();
        if let Some((mappings, free_extents, next_lba, heap_end)) = loaded {
            OBJECT_STORE.replace_catalog(mappings, free_extents, next_lba, heap_end)?;
        }
        *persist = new_state;
        CATALOG_LOADED.store(true, Ordering::Release);
    }

    if emit_recovery_trace {
        crate::fs::exofs::platform::boot_trace_pair(b'#', b'R');
    }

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

    // Register a single active write entry across all retries (nearly-full flush
    // retry and Moved retry) so a concurrent delete is never missed.
    let write_id = OBJECT_STORE.begin_active_write(blob_id)?;
    let mut force_new_blocks = false;
    let mut retried_moved = false;

    loop {
        if OBJECT_STORE.is_active_write_cancelled(write_id) {
            OBJECT_STORE.finish_active_write(write_id);
            return Ok(false);
        }

        let mut retried_nospace = false;
        let (kind, heap_end, block_size_usize) = loop {
            let geom = virtio_adapter::with_global_disk(|device| {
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
                Ok((block_size, block_size_usize, heap_end))
            });
            let (block_size, block_size_usize, heap_end) = match geom {
                Ok(v) => v,
                Err(e) => {
                    OBJECT_STORE.finish_active_write(write_id);
                    return Err(e);
                }
            };

            match OBJECT_STORE.allocate_for_write(
                write_id,
                blob_id,
                data.len() as u64,
                block_size,
                heap_end,
                force_new_blocks,
            ) {
                Ok(Some(kind)) => break (kind, heap_end, block_size_usize),
                Ok(None) => {
                    OBJECT_STORE.finish_active_write(write_id);
                    return Ok(false);
                }
                Err(ExofsError::NoSpace)
                    if !retried_nospace && OBJECT_STORE.has_deferred_free() =>
                {
                    retried_nospace = true;
                    if let Err(e) = persist_catalog_to_global_disk_with_sync(true) {
                        OBJECT_STORE.finish_active_write(write_id);
                        return Err(e);
                    }
                    if OBJECT_STORE.is_active_write_cancelled(write_id) {
                        OBJECT_STORE.finish_active_write(write_id);
                        return Ok(false);
                    }
                }
                Err(e) => {
                    OBJECT_STORE.finish_active_write(write_id);
                    return Err(e);
                }
            }
        };

        let mapping = match kind {
            AllocationKind::InPlace { mapping } | AllocationKind::NewBlocks { mapping } => mapping,
        };

        let write_res = virtio_adapter::with_global_disk(|device| {
            if device.block_size() as usize != block_size_usize {
                return Err(ExofsError::InvalidState);
            }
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
                    crate::fs::exofs::crypto::at_rest::xor_block(
                        k,
                        &blob_id,
                        pos as u64,
                        &mut block,
                    );
                }
                device.write_block(lba, &block)?;
                lba = lba.saturating_add(1);
                pos = pos.saturating_add(chunk);
                maybe_yield_io();
            }

            if !update_catalog && sync {
                device.flush().map_err(|_| ExofsError::NvmeFlushFailed)?;
            }

            Ok(())
        });

        if let Err(e) = write_res {
            OBJECT_STORE.abort_allocation(write_id, kind, heap_end);
            return Err(e);
        }

        match OBJECT_STORE.publish_allocation(write_id, blob_id, kind, heap_end) {
            Ok(PublishOutcome::Published) => break,
            Ok(PublishOutcome::Cancelled) => {
                // Concurrently deleted: nothing kept, not an error.
                return Ok(false);
            }
            Ok(PublishOutcome::Moved) => {
                if retried_moved {
                    OBJECT_STORE.finish_active_write(write_id);
                    return Err(ExofsError::InvalidState);
                }
                retried_moved = true;
                force_new_blocks = true;
            }
            Err(e) => {
                OBJECT_STORE.abort_allocation(write_id, kind, heap_end);
                return Err(e);
            }
        }
    }

    if update_catalog {
        let _ = persist_catalog_to_global_disk_with_sync(sync)?;
    }
    Ok(true)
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
