//! object_store.rs — Persistence of blobs (files, directories, system lists).
//!
//! This layer maintains a `BlobId -> LBA range` mapping to allow
//! reopening/re-reading from disk even after a RAM cache purge.
//!
//! Blocks that a catalog on disk may reference are never written again: a blob is
//! always saved into new blocks (`save_blobs`), then published. A group of blobs is
//! published in one step, so a power cut leaves the whole group or none of it.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::fs::exofs::cache::blob_cache::{
    contiguous_buffer, next_content_version, BlobPageWriter, BlobSnapshot,
};
use crate::fs::exofs::core::{BlobId, DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::core::blob_id::crc32c::crc32c_update;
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
pub(super) const OBJECT_INDEX_HEADER_SIZE_V2: usize = 72;
pub(super) const OBJECT_INDEX_ENTRY_SIZE: usize = 64;
const OBJECT_INDEX_FREE_ENTRY_SIZE: usize = 16;
const ZERO_PENDING_PREFIX: [u8; 24] = [0xFF; 24];
/// Blocks that files leave to the system on an ordinary disk (128 KiB).
const SYSTEM_RESERVE_BLOCKS: u64 = 32;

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
/// Contents found one by one because both copies of the catalog were damaged.
static CONTENTS_SALVAGED: AtomicU64 = AtomicU64::new(0);

/// Number of contents found again at start, 0 if the catalog was good.
pub fn contents_salvaged() -> u64 {
    CONTENTS_SALVAGED.load(Ordering::Acquire)
}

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
pub(super) struct CatalogCopyLayout {
    pub(super) lba_a: u64,
    pub(super) blocks_a: u64,
    pub(super) lba_b: u64,
    pub(super) blocks_b: u64,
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
    /// CRC32C of the content, never 0. 0: written by an older system, not checked.
    pub checksum: u32,
}

/// Checksum of a content, computed block after block from `ContentSum(0)`.
struct ContentSum(u32);

impl ContentSum {
    fn add(&mut self, bytes: &[u8]) {
        self.0 = crc32c_update(self.0, bytes);
    }

    fn value(self) -> u32 {
        // 0 means "unknown" on the disk.
        if self.0 == 0 { u32::MAX } else { self.0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FreeExtent {
    pub(super) base_lba: u64,
    pub(super) blocks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeferredFreeEntry {
    extent: FreeExtent,
    release_gen: Option<u64>,
}

/// A write in progress. Registered before its content is read, so that a deletion
/// happening at any later point is seen (`cancelled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveWrite {
    id: u64,
    blob_id: BlobId,
    /// Blocks reserved for this write (`blocks == 0`: none).
    extent: FreeExtent,
    cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    Published,
    /// The blob was deleted during the write: nothing kept.
    Cancelled,
    /// A newer version of the blob was published during the write: nothing kept.
    Superseded,
}

/// What the writers need to know about the disk.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DiskGeometry {
    pub block_size: u32,
    pub heap_end: u64,
    /// Size of one catalog copy.
    pub catalog_bytes: u64,
}

/// Block size and end of the data area, as last read: a program that writes must not wait for the disk, that
/// may be busy with a save, to know how much room is left.
static LAST_GEOMETRY: SpinLock<(u32, u64)> = SpinLock::new((0, 0));

/// Blocks of the disk, for one blob that a program is about to change.
pub(crate) struct Room {
    pub block_size: u64,
    pub total: u64,
    /// Without a content, or free again after the next save.
    pub unused: u64,
    /// The largest content that has a place now.
    pub largest: u64,
    /// Not for files.
    pub reserve: u64,
    /// Those of the version of this blob that is on the disk.
    pub given_back: u64,
}

/// `None` without a disk.
pub(crate) fn room_for(blob_id: &BlobId) -> ExofsResult<Option<Room>> {
    if !virtio_adapter::has_global_disk() {
        return Ok(None);
    }
    ensure_catalog_loaded()?;
    if LAST_GEOMETRY.lock().0 == 0 {
        disk_geometry()?;
    }
    let (block_size, heap_end) = *LAST_GEOMETRY.lock();
    let inner = OBJECT_STORE.inner.lock();
    Ok(Some(Room {
        block_size: block_size.into(),
        total: heap_end - data_lba_start(heap_end),
        unused: inner.unused_blocks(heap_end),
        largest: inner.free_extents.iter().map(|extent| extent.blocks).max().unwrap_or(0).max(inner.tail(heap_end)),
        reserve: system_reserve(heap_end),
        given_back: inner.map.get(blob_id).map_or(0, |old| old.allocated_blocks),
    }))
}

fn system_reserve(heap_end: u64) -> u64 {
    SYSTEM_RESERVE_BLOCKS.min((heap_end - data_lba_start(heap_end)) / 32)
}

fn disk_geometry() -> ExofsResult<DiskGeometry> {
    virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size();
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size as u64);
        let heap_end =
            layout::heap_end_lba(disk_size, block_size as u64).ok_or(ExofsError::NoSpace)?;
        let copies = catalog_copy_params(heap_end).ok_or(ExofsError::NoSpace)?;
        *LAST_GEOMETRY.lock() = (block_size, heap_end);
        Ok(DiskGeometry {
            block_size,
            heap_end,
            catalog_bytes: copies.blocks_a.min(copies.blocks_b) * block_size as u64,
        })
    })
}

/// Content of a blob, read block by block.
pub(crate) trait BlobData {
    fn size(&self) -> usize;
    /// Copies the content at `offset`; bytes past the end are zero.
    fn read_into(&self, offset: usize, out: &mut [u8]);
}

impl BlobData for &[u8] {
    fn size(&self) -> usize {
        self.len()
    }

    fn read_into(&self, offset: usize, out: &mut [u8]) {
        out.fill(0);
        let end = self.len().min(offset.saturating_add(out.len()));
        if offset < end {
            out[..end - offset].copy_from_slice(&self[offset..end]);
        }
    }
}

impl BlobData for BlobSnapshot {
    fn size(&self) -> usize {
        self.len()
    }

    fn read_into(&self, offset: usize, out: &mut [u8]) {
        BlobSnapshot::read_into(self, offset, out);
    }
}

/// One blob to save.
pub(crate) struct BlobWrite<'a> {
    /// Registration in a `WriteTickets`.
    pub write_id: u64,
    pub blob_id: BlobId,
    /// Orders two saves of the same blob: an older content never replaces a newer one.
    pub version: u64,
    pub data: &'a dyn BlobData,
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
    // Unstable: a stable sort would allocate.
    list.sort_unstable_by_key(|extent| extent.base_lba);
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
    /// Sorted by `id`.
    active_writes: Vec<ActiveWrite>,
    /// Content version of each blob published since the mount (RAM only).
    versions: BTreeMap<BlobId, u64>,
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
            versions: BTreeMap::new(),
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
        self.versions.clear();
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
        self.reserve_free_slots(1)?;
        self.free_extents.push(ext);
        merge_free_extents_vec(&mut self.free_extents);
        Ok(())
    }

    /// Makes room for `extra` free extents, on top of one per write holding blocks:
    /// giving back the blocks of a write never needs memory.
    fn reserve_free_slots(&mut self, extra: usize) -> ExofsResult<()> {
        let holding = self.active_writes.iter().filter(|w| w.extent.blocks > 0).count();
        self.free_extents
            .try_reserve(holding.saturating_add(extra))
            .map_err(|_| ExofsError::NoMemory)
    }

    fn active_index(&self, write_id: u64) -> Option<usize> {
        self.active_writes.binary_search_by_key(&write_id, |w| w.id).ok()
    }

    /// Gives back the blocks reserved by a write (slot kept by `reserve_free_slots`).
    fn return_blocks(&mut self, idx: usize) {
        let extent = self.active_writes[idx].extent;
        self.active_writes[idx].extent.blocks = 0;
        if extent.blocks > 0 {
            self.free_extents.push(extent);
            merge_free_extents_vec(&mut self.free_extents);
        }
    }

    /// Makes room for `count` calls to `detach`.
    fn reserve_detach(&mut self, count: usize) -> ExofsResult<()> {
        self.deferred_free
            .try_reserve(count)
            .map_err(|_| ExofsError::NoMemory)?;
        self.pending_zero_ranges
            .try_reserve(count)
            .map_err(|_| ExofsError::NoMemory)
    }

    /// Retires the blocks of a mapping that leaves the table. They stay unusable
    /// until a catalog that no longer references them is durable.
    fn detach(&mut self, mapping: PersistedBlobMapping, heap_end: Option<u64>) {
        let end = mapping.base_lba.saturating_add(mapping.allocated_blocks);
        if let Some(limit) = heap_end {
            // Part lying in the reserved zone at the end of the disk: to be zeroed.
            let start = mapping.base_lba.max(limit);
            if start < end {
                self.pending_zero_ranges.push((start, end - start));
            }
        }
        if let Some(extent) = clamp_extent(mapping.base_lba, mapping.allocated_blocks, heap_end) {
            self.deferred_free.push(DeferredFreeEntry {
                extent,
                release_gen: None,
            });
        }
    }

    /// Removes a blob from the table and cancels its writes in progress.
    fn remove_blob(&mut self, blob_id: &BlobId, heap_end: Option<u64>) -> Option<PersistedBlobMapping> {
        for write in self.active_writes.iter_mut().filter(|w| w.blob_id == *blob_id) {
            write.cancelled = true;
        }
        self.versions.remove(blob_id);
        let mapping = self.map.remove(blob_id)?;
        self.detach(mapping, heap_end);
        Some(mapping)
    }

    /// Checks that the catalog still fits on disk once this group is published.
    ///
    /// Without this check the group would be visible in RAM but could never be saved,
    /// and neither could anything after it.
    fn check_catalog_room(
        &self,
        writes: &[(u64, u64, PersistedBlobMapping)],
        deletes: &[BlobId],
        geometry: &DiskGeometry,
    ) -> ExofsResult<()> {
        let mut entries = self.map.len().saturating_add(self.pending_zero_ranges.len());
        // Upper bound: neighbouring extents are merged when the catalog is written.
        let holding = self.active_writes.iter().filter(|w| w.extent.blocks > 0).count();
        let extents = self.free_extents.len() + self.deferred_free.len() + holding + deletes.len();
        let mut leaving = |mapping: &PersistedBlobMapping| {
            // Blocks of the reserved zone leave one entry behind until they are zeroed.
            if mapping.base_lba.saturating_add(mapping.allocated_blocks) > geometry.heap_end {
                entries = entries.saturating_add(1);
            }
        };
        let mut added = 0usize;
        for &(write_id, _, _) in writes {
            let Some(write) = self.active_index(write_id).map(|i| &self.active_writes[i]) else {
                continue;
            };
            match self.map.get(&write.blob_id) {
                _ if write.cancelled => {}
                Some(old) => leaving(old),
                None => added += 1,
            }
        }
        let mut removed = 0usize;
        for old in deletes.iter().filter_map(|b| self.map.get(b)) {
            leaving(old);
            removed += 1;
        }
        let entries = entries.saturating_add(added).saturating_sub(removed);
        let needed = OBJECT_INDEX_HEADER_SIZE_V2 as u64
            + entries as u64 * OBJECT_INDEX_ENTRY_SIZE as u64
            + extents as u64 * OBJECT_INDEX_FREE_ENTRY_SIZE as u64;
        if needed > geometry.catalog_bytes {
            return Err(ExofsError::NoSpace);
        }
        Ok(())
    }

    /// Without a content, or waiting for a durable catalog to be free again.
    fn unused_blocks(&self, heap_end: u64) -> u64 {
        let waiting = self.deferred_free.iter().map(|d| d.extent.blocks);
        self.free_extents.iter().map(|e| e.blocks).chain(waiting).sum::<u64>() + self.tail(heap_end)
    }

    /// Free blocks after the last content.
    fn tail(&self, heap_end: u64) -> u64 {
        heap_end.saturating_sub(self.next_lba.max(data_lba_start(heap_end)))
    }

    /// Takes the smallest free extent where `needed_blocks` fit, so that large ones stay whole.
    fn take_free_extent(&mut self, needed_blocks: u64, heap_end: u64) -> Option<u64> {
        let usable = |extent: &FreeExtent| {
            extent.blocks >= needed_blocks
                && extent.base_lba.checked_add(needed_blocks).is_some_and(|end| end <= heap_end)
        };
        let extents = self.free_extents.iter().enumerate().filter(|(_, extent)| usable(extent));
        let (at, _) = extents.min_by_key(|(_, extent)| extent.blocks)?;
        let extent = &mut self.free_extents[at];
        let base = extent.base_lba;
        extent.base_lba += needed_blocks;
        extent.blocks -= needed_blocks;
        if extent.blocks == 0 {
            self.free_extents.remove(at);
        }
        Some(base)
    }
}

/// True if each of `sizes`, in blocks, finds a place in one piece: the largest first, each in the smallest of
/// `holes` where it fits, or in the `tail` of the disk. [`reserve_all`] does the same.
fn all_find_a_place(sizes: &mut [u64], holes: &mut Vec<u64>, mut tail: u64) -> bool {
    holes.sort_unstable();
    sizes.sort_unstable_by_key(|&size| core::cmp::Reverse(size));
    sizes.iter().take_while(|&&size| size > 0).all(|&size| {
        let at = holes.partition_point(|&hole| hole < size);
        if at == holes.len() {
            let fits = size <= tail;
            tail = tail.saturating_sub(size);
            return fits;
        }
        let left = holes.remove(at) - size;
        if left > 0 {
            // One was just removed: there is room.
            holes.insert(holes.partition_point(|&hole| hole < left), left);
        }
        true
    })
}

/// True if contents of these sizes, in blocks, could all be saved now, each one in one piece.
pub(crate) fn could_save(sizes: &mut [u64]) -> ExofsResult<bool> {
    let (_, heap_end) = *LAST_GEOMETRY.lock();
    let (mut extents, tail) = {
        let inner = OBJECT_STORE.inner.lock();
        let waiting = inner.deferred_free.iter().map(|d| d.extent);
        let mut extents = Vec::new();
        extents
            .try_reserve_exact(inner.free_extents.len() + inner.deferred_free.len())
            .map_err(|_| ExofsError::NoMemory)?;
        extents.extend(inner.free_extents.iter().copied().chain(waiting));
        (extents, inner.tail(heap_end))
    };
    merge_free_extents_vec(&mut extents);
    let mut holes = Vec::new();
    holes.try_reserve_exact(extents.len()).map_err(|_| ExofsError::NoMemory)?;
    holes.extend(extents.iter().map(|extent| extent.blocks));
    Ok(all_find_a_place(sizes, &mut holes, tail))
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

    /// Registers one write per blob and returns the first id; the others follow.
    fn begin_writes(&self, blobs: &[BlobId]) -> ExofsResult<u64> {
        let mut inner = self.inner.lock();
        inner
            .active_writes
            .try_reserve(blobs.len())
            .map_err(|_| ExofsError::NoMemory)?;
        // Taken under the lock: the list stays sorted by id.
        let first = NEXT_ACTIVE_WRITE_ID.fetch_add(blobs.len() as u64, Ordering::Relaxed);
        for (i, blob_id) in blobs.iter().enumerate() {
            inner.active_writes.push(ActiveWrite {
                id: first + i as u64,
                blob_id: *blob_id,
                extent: FreeExtent {
                    base_lba: 0,
                    blocks: 0,
                },
                cancelled: false,
            });
        }
        Ok(first)
    }

    /// Forgets the writes `first..first + count`, giving back the blocks they still hold.
    fn end_writes(&self, first: u64, count: u64) {
        let mut inner = self.inner.lock();
        for id in first..first.saturating_add(count) {
            if let Some(idx) = inner.active_index(id) {
                inner.return_blocks(idx);
            }
        }
        inner
            .active_writes
            .retain(|w| w.id < first || w.id - first >= count);
    }

    /// Gives back the blocks of these writes, which stay registered.
    fn release_reservations(&self, writes: impl Iterator<Item = u64>) {
        let mut inner = self.inner.lock();
        for id in writes {
            if let Some(idx) = inner.active_index(id) {
                inner.return_blocks(idx);
            }
        }
    }

    fn has_deferred_free(&self) -> bool {
        !self.inner.lock().deferred_free.is_empty()
    }

    /// Reserves new blocks for a registered write. `None` if the blob was deleted.
    pub(crate) fn reserve_blocks(
        &self,
        write_id: u64,
        size_bytes: u64,
        geometry: &DiskGeometry,
    ) -> ExofsResult<Option<PersistedBlobMapping>> {
        let needed = blocks_for(size_bytes, geometry.block_size as u64)?;
        let mut inner = self.inner.lock();
        let idx = inner.active_index(write_id).ok_or(ExofsError::InvalidState)?;
        if inner.active_writes[idx].cancelled {
            return Ok(None);
        }
        let first_block = data_lba_start(geometry.heap_end);
        let mut mapping = PersistedBlobMapping {
            base_lba: first_block,
            allocated_blocks: needed,
            size_bytes,
            block_size: geometry.block_size,
            checksum: 0,
        };
        if needed == 0 {
            return Ok(Some(mapping));
        }
        inner.reserve_free_slots(1)?;
        mapping.base_lba = match inner.take_free_extent(needed, geometry.heap_end) {
            Some(base) => base,
            None => {
                let base = inner.next_lba.max(first_block);
                let end = base.checked_add(needed).ok_or(ExofsError::OffsetOverflow)?;
                if end > geometry.heap_end {
                    return Err(ExofsError::NoSpace);
                }
                inner.next_lba = end;
                base
            }
        };
        inner.active_writes[idx].extent = FreeExtent {
            base_lba: mapping.base_lba,
            blocks: needed,
        };
        Ok(Some(mapping))
    }

    /// True if this group, once its blocks are reserved, leaves enough space for what the
    /// system itself has to write (lists of names, record of each save), or if it does
    /// not use more space than before.
    fn leaves_system_reserve(
        &self,
        writes: &[BlobWrite<'_>],
        deletes: &[BlobId],
        geometry: &DiskGeometry,
    ) -> bool {
        let inner = self.inner.lock();
        let unused = inner.unused_blocks(geometry.heap_end);
        let taken: u64 = writes
            .iter()
            .filter_map(|w| inner.active_index(w.write_id))
            .map(|idx| inner.active_writes[idx].extent.blocks)
            .sum();
        // Blocks of the previous versions, free again once this group is saved.
        let given_back: u64 = writes
            .iter()
            .map(|w| &w.blob_id)
            .chain(deletes)
            .filter_map(|blob| inner.map.get(blob))
            .map(|old| old.allocated_blocks)
            .sum();
        given_back >= taken || unused.saturating_add(given_back) >= system_reserve(geometry.heap_end)
    }

    /// Makes a group of finished writes and deletions visible in one single step.
    ///
    /// `writes` are `(write id, content version, mapping)`. On error nothing changed and
    /// the writes keep their blocks. A blob must not be both written and deleted.
    pub(crate) fn publish_writes(
        &self,
        writes: &[(u64, u64, PersistedBlobMapping)],
        deletes: &[BlobId],
        geometry: &DiskGeometry,
    ) -> ExofsResult<Vec<PublishOutcome>> {
        let mut outcomes = Vec::new();
        outcomes
            .try_reserve_exact(writes.len())
            .map_err(|_| ExofsError::NoMemory)?;
        let mut inner = self.inner.lock();
        for &(write_id, _, _) in writes {
            inner.active_index(write_id).ok_or(ExofsError::InvalidState)?;
        }
        inner.reserve_detach(writes.len().saturating_add(deletes.len()))?;
        if !writes.is_empty() {
            inner.check_catalog_room(writes, deletes, geometry)?;
        }

        // Nothing below can fail.
        let heap_end = Some(geometry.heap_end);
        for blob_id in deletes {
            inner.remove_blob(blob_id, heap_end);
        }
        for &(write_id, version, mapping) in writes {
            let Some(idx) = inner.active_index(write_id) else {
                continue;
            };
            let ActiveWrite { blob_id, cancelled, .. } = inner.active_writes[idx];
            let newer = inner.versions.get(&blob_id).is_some_and(|&v| v > version);
            if cancelled || newer {
                inner.return_blocks(idx);
                outcomes.push(if cancelled {
                    PublishOutcome::Cancelled
                } else {
                    PublishOutcome::Superseded
                });
                continue;
            }
            inner.active_writes[idx].extent.blocks = 0;
            if let Some(old) = inner.map.insert(blob_id, mapping) {
                inner.detach(old, heap_end);
            }
            inner.versions.insert(blob_id, version);
            outcomes.push(PublishOutcome::Published);
        }
        Ok(outcomes)
    }

    pub fn free_lba(&self, blob_id: &BlobId) -> ExofsResult<Option<PersistedBlobMapping>> {
        let heap_end = current_disk_heap_end_lba();
        let mut inner = self.inner.lock();
        inner.reserve_detach(1)?;
        Ok(inner.remove_blob(blob_id, heap_end))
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
            if aw.extent.blocks > 0 {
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
            if aw.extent.blocks > 0 {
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
                        checksum: 0,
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
        inner.versions.clear();
        Ok(())
    }

    #[cfg(test)]
    pub fn reset_all(&self) {
        let mut persist = PERSIST_LOCK.lock();
        let mut inner = self.inner.lock();
        inner.reset();
        persist.reset();
        super::blob_names::reset_requested_removals();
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
    /// (id, blob, first block, blocks, cancelled)
    pub active_writes: Vec<(u64, BlobId, u64, u64, bool)>,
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

pub(super) fn data_lba_start(heap_end_lba: u64) -> u64 {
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

pub(super) fn blocks_for(size_bytes: u64, block_size: u64) -> ExofsResult<u64> {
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

/// Where a blob is on the disk and which version it is: changes with every save.
pub(crate) fn stored_state(blob_id: &BlobId) -> Option<(PersistedBlobMapping, Option<u64>)> {
    let inner = OBJECT_STORE.inner.lock();
    let mapping = inner.map.get(blob_id).copied()?;
    Some((mapping, inner.versions.get(blob_id).copied()))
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

/// True once [`room_for`] has nothing to read from the disk any more.
pub(crate) fn is_ready() -> bool {
    !virtio_adapter::has_global_disk()
        || CATALOG_LOADED.load(Ordering::Acquire) && !CATALOG_LOAD_FAILED.load(Ordering::Acquire) && LAST_GEOMETRY.lock().0 != 0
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

pub(super) struct ParsedCatalog {
    pub(super) mappings: Vec<(BlobId, PersistedBlobMapping)>,
    pub(super) free_extents: Vec<FreeExtent>,
    pub(super) next_lba: u64,
    pub(super) generation: u64,
    pub(super) raw_len: u64,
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
        push_u32(&mut buf, mapping.checksum);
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
            checksum: read_u32(buf, off + 28)?,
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
            checksum: read_u32(buf, off + 28)?,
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
        // One damaged byte is not another version: with the right number, the checksum is good.
        let mut ours = contiguous_buffer(buf.len())?;
        ours.extend_from_slice(buf);
        ours[4..6].copy_from_slice(&OBJECT_INDEX_VERSION_V2.to_le_bytes());
        match deserialize_catalog_v2(&ours) {
            Ok(Some(parsed)) => Ok(CopyStatus::ValidV2(parsed)),
            Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
            _ => Ok(CopyStatus::UnknownVersion),
        }
    }
}

/// True if the disk has the header of a catalog, even a damaged one, where ExoFS keeps them.
pub(crate) fn has_catalog(device: &dyn crate::fs::exofs::recovery::boot_recovery::BlockDevice) -> ExofsResult<bool> {
    let mut block = alloc::vec![0u8; device.block_size() as usize];
    for lba in [OBJECT_INDEX_LBA, OBJECT_INDEX_COPY_B_LBA_SMALL, OBJECT_INDEX_COPY_B_LBA_NORMAL] {
        if lba < device.total_blocks() {
            device.read_block(lba, &mut block)?;
            if read_u32(&block, 0)? == OBJECT_INDEX_MAGIC {
                return Ok(true);
            }
        }
    }
    Ok(false)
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

static BLOCKS_MOVED: AtomicU64 = AtomicU64::new(0);

/// Changes as long as the disk is being read or written: tells slow from stuck.
pub(crate) fn transfer_progress() -> u64 {
    BLOCKS_MOVED.load(Ordering::Relaxed)
}

/// To be called between two blocks of every disk transfer: it lets other tasks run when a
/// kernel thread does the transfer, and lets interrupts in when a system call does.
#[inline]
pub(crate) fn maybe_yield_io() {
    BLOCKS_MOVED.fetch_add(1, Ordering::Relaxed);
    crate::scheduler::core::switch::maybe_yield_kthread();
    // No interrupt handler uses a `TaskLock`.
    let harmless = super::task_lock::held_by_current_task();
    crate::scheduler::core::switch::let_interrupts_in(harmless);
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
/// - **Data before catalog:** `save_blobs` reserves new blocks for the whole group,
///   writes all of them first, and only then publishes the mappings into
///   `OBJECT_STORE.inner`, in one step. Every catalog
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
///   `durable.generation >= gen`.
/// - **First persistence on a legacy v1 or virgin disk (`copy_a_outdated`):**
///   Verifies copy size (including that any legacy v1 catalog on a small volume
///   fits in the first 64 blocks), flushes, writes Copy B (if not already durable)
///   and flushes, then writes Copy A with the next generation and flushes.
/// - **Reserved-zone zero-fill (`pending_zero_ranges` non-empty):** Runs the
///   3-phase protocol (Phase A writes catalog with zero-pending markers and flushes,
///   Phase B zeroes reserved blocks and flushes, Phase C reserves a generation,
///   re-snapshots without those markers, flushes, writes the inactive copy,
///   flushes, and clears the processed ranges).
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
            (status_a @ (CopyStatus::AllZero | CopyStatus::Damaged(_)), CopyStatus::AllZero | CopyStatus::Damaged(_)) => {
                let salvaged = match heap_end {
                    Some(heap_end) => super::catalog_salvage::salvage(device, [&buf_a, &buf_b], copy_layout, heap_end)?,
                    None => None,
                };
                if let (CopyStatus::Damaged(error), None) = (&status_a, &salvaged) {
                    return Err(*error);
                }
                if let Some(salvaged) = &salvaged {
                    CONTENTS_SALVAGED.store(salvaged.mappings.len() as u64, Ordering::Release);
                }
                // Both copies are written again by the next save.
                let next_gen = salvaged.as_ref().map_or(1, |salvaged| salvaged.generation + 1);
                let state = CatalogState {
                    durable: None,
                    written: None,
                    next_gen,
                    is_small_volume: copy_layout.is_small_volume,
                    copy_a_outdated: true,
                    v1_raw_len: None,
                };
                (salvaged, state, false)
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

/// Registrations of a group of writes. Dropping it gives back every block not
/// published, whatever the reason.
pub(crate) struct WriteTickets {
    first: u64,
    count: u64,
}

impl WriteTickets {
    /// Must be called before the content of the blobs is read: a deletion that
    /// happens afterwards cancels the write.
    pub(crate) fn register(blobs: &[BlobId]) -> ExofsResult<Self> {
        Ok(Self {
            first: OBJECT_STORE.begin_writes(blobs)?,
            count: blobs.len() as u64,
        })
    }

    /// Write id of the `index`-th blob.
    pub(crate) fn id(&self, index: usize) -> u64 {
        self.first + index as u64
    }
}

impl Drop for WriteTickets {
    fn drop(&mut self) {
        OBJECT_STORE.end_writes(self.first, self.count);
    }
}

/// Reserves blocks for every write, or for none of them.
fn reserve_all(
    writes: &[BlobWrite<'_>],
    geometry: &DiskGeometry,
) -> ExofsResult<Vec<Option<PersistedBlobMapping>>> {
    let mut out = Vec::new();
    out.try_reserve_exact(writes.len())
        .map_err(|_| ExofsError::NoMemory)?;
    out.resize(writes.len(), None);
    // The largest first: what `could_save` has told programs depends on it.
    let mut order = Vec::new();
    order.try_reserve_exact(writes.len()).map_err(|_| ExofsError::NoMemory)?;
    order.extend(0..writes.len());
    order.sort_unstable_by_key(|&i: &usize| core::cmp::Reverse(writes[i].data.size()));
    for i in order {
        let write = &writes[i];
        match OBJECT_STORE.reserve_blocks(write.write_id, write.data.size() as u64, geometry) {
            Ok(mapping) => out[i] = mapping,
            Err(e) => {
                OBJECT_STORE.release_reservations(writes.iter().map(|w| w.write_id));
                return Err(e);
            }
        }
    }
    Ok(out)
}

/// Same as `reserve_all`, after making the blocks of the previous versions usable
/// if they are only waiting for a durable catalog.
fn reserve_or_reclaim(
    writes: &[BlobWrite<'_>],
    geometry: &DiskGeometry,
) -> ExofsResult<Vec<Option<PersistedBlobMapping>>> {
    match reserve_all(writes, geometry) {
        Err(ExofsError::NoSpace) if OBJECT_STORE.has_deferred_free() => {
            let _ = persist_catalog_to_global_disk()?;
            reserve_all(writes, geometry)
        }
        result => result,
    }
}

/// Writes the content of one blob into the blocks reserved for it.
/// Writes a content, and returns its checksum.
fn write_blob_blocks(
    write: &BlobWrite<'_>,
    mapping: &PersistedBlobMapping,
    block: &mut [u8],
) -> ExofsResult<u32> {
    // FIX-F1: GATED encryption-at-rest. `None` if no encrypted volume is mounted ->
    // plaintext path unchanged. `Some(key)` -> each block is encrypted (XChaCha20
    // stream, length-preserving).
    let key = crate::fs::exofs::crypto::at_rest::blob_at_rest_key(&write.blob_id);
    virtio_adapter::with_global_disk(|device| {
        if device.block_size() != mapping.block_size {
            return Err(ExofsError::InvalidState);
        }
        let mut sum = ContentSum(0);
        let mut pos = 0usize;
        let mut lba = mapping.base_lba;
        while pos < write.data.size() {
            write.data.read_into(pos, block);
            sum.add(&block[..block.len().min(write.data.size() - pos)]);
            if let Some(key) = key.as_ref() {
                crate::fs::exofs::crypto::at_rest::xor_block(key, &write.blob_id, pos as u64, block);
            }
            device.write_block(lba, block)?;
            lba = lba.saturating_add(1);
            pos = pos.saturating_add(block.len());
            maybe_yield_io();
        }
        Ok(sum.value())
    })
}

/// Saves a group of blobs and removes others, all in one step: after a power cut the
/// disk holds the whole change or none of it.
///
/// Every blob goes to new blocks. The blobs must be registered in a `WriteTickets`,
/// and none of them may be in `deletes`. On error, nothing of the group is published
/// and the registrations remain valid for another attempt, except if the error comes
/// from the final catalog write: the group is then published in RAM only.
///
/// `files` tells that the group holds the content of files: it is then refused
/// (`NoSpace`) if it would take the last blocks, see `leaves_system_reserve`.
pub(crate) fn save_blobs(
    writes: &[BlobWrite<'_>],
    deletes: &[BlobId],
    files: bool,
    sync: bool,
) -> ExofsResult<Vec<PublishOutcome>> {
    let outcomes = save_blobs_in_ram(writes, deletes, files)?;
    let _ = persist_catalog_to_global_disk_with_sync(sync)?;
    Ok(outcomes)
}

/// First part of `save_blobs`: everything but the catalog.
fn save_blobs_in_ram(
    writes: &[BlobWrite<'_>],
    deletes: &[BlobId],
    files: bool,
) -> ExofsResult<Vec<PublishOutcome>> {
    ensure_catalog_loaded()?;
    let geometry = disk_geometry()?;
    let mappings = reserve_or_reclaim(writes, &geometry)?;

    let result = if files && !OBJECT_STORE.leaves_system_reserve(writes, deletes, &geometry) {
        Err(ExofsError::NoSpace)
    } else {
        write_and_publish(writes, &mappings, deletes, &geometry)
    };
    if result.is_err() {
        OBJECT_STORE.release_reservations(writes.iter().map(|w| w.write_id));
    }
    result
}

fn write_and_publish(
    writes: &[BlobWrite<'_>],
    mappings: &[Option<PersistedBlobMapping>],
    deletes: &[BlobId],
    geometry: &DiskGeometry,
) -> ExofsResult<Vec<PublishOutcome>> {
    let mut block = Vec::new();
    block
        .try_reserve_exact(geometry.block_size as usize)
        .map_err(|_| ExofsError::NoMemory)?;
    block.resize(geometry.block_size as usize, 0);
    let mut ready = Vec::new();
    ready
        .try_reserve_exact(writes.len())
        .map_err(|_| ExofsError::NoMemory)?;
    for (write, mapping) in writes.iter().zip(mappings) {
        // Deleted before its blocks were reserved: published as cancelled.
        let mut mapping = mapping.unwrap_or(PersistedBlobMapping {
            base_lba: 0,
            allocated_blocks: 0,
            size_bytes: 0,
            block_size: geometry.block_size,
            checksum: 0,
        });
        if mapping.allocated_blocks > 0 {
            mapping.checksum = write_blob_blocks(write, &mapping, &mut block)?;
        }
        ready.push((write.write_id, write.version, mapping));
    }
    OBJECT_STORE.publish_writes(&ready, deletes, geometry)
}

pub fn persist_blob_data_if_disk(blob_id: BlobId, data: &[u8], sync: bool) -> ExofsResult<bool> {
    persist_blob_data_if_disk_options(blob_id, data, sync, true)
}

/// Saves one blob whose content does not come from the blob cache.
///
/// Returns `false` if there is no disk, or if the blob was deleted or replaced by a newer
/// content during the write.
pub(crate) fn persist_blob_data_if_disk_options(
    blob_id: BlobId,
    data: &[u8],
    sync: bool,
    update_catalog: bool,
) -> ExofsResult<bool> {
    if !virtio_adapter::has_global_disk() {
        return Ok(false);
    }
    let tickets = WriteTickets::register(&[blob_id])?;
    let write = BlobWrite {
        write_id: tickets.id(0),
        blob_id,
        version: next_content_version(),
        data: &data,
    };
    let outcomes = save_blobs_in_ram(&[write], &[], false)?;
    if update_catalog {
        let _ = persist_catalog_to_global_disk_with_sync(sync)?;
    } else if sync {
        virtio_adapter::flush_global_disk().map_err(|_| ExofsError::NvmeFlushFailed)?;
    }
    Ok(outcomes.first() == Some(&PublishOutcome::Published))
}

/// Saves a blob whose content depends on its own position on disk: `build` receives
/// the offset of its first byte and returns exactly `size` bytes.
pub(crate) fn persist_positioned_blob(
    blob_id: BlobId,
    size: usize,
    sync: bool,
    build: impl FnOnce(DiskOffset) -> ExofsResult<Vec<u8>>,
) -> ExofsResult<Vec<u8>> {
    ensure_catalog_loaded()?;
    let geometry = disk_geometry()?;
    let tickets = WriteTickets::register(&[blob_id])?;
    let placeholder = SizeOnly(size);
    let reservation = BlobWrite {
        write_id: tickets.id(0),
        blob_id,
        version: next_content_version(),
        data: &placeholder,
    };
    let mapping = reserve_or_reclaim(core::slice::from_ref(&reservation), &geometry)?
        .first()
        .copied()
        .flatten()
        .ok_or(ExofsError::InvalidState)?;
    let content = build(DiskOffset(
        mapping
            .base_lba
            .checked_mul(geometry.block_size as u64)
            .ok_or(ExofsError::OffsetOverflow)?,
    ))?;
    if content.len() != size {
        return Err(ExofsError::InvalidSize);
    }
    let bytes = content.as_slice();
    let write = BlobWrite {
        data: &bytes,
        ..reservation
    };
    let _ = write_and_publish(&[write], &[Some(mapping)], &[], &geometry)?;
    let _ = persist_catalog_to_global_disk_with_sync(sync)?;
    Ok(content)
}

/// Stands for a content whose size is known before the content itself.
struct SizeOnly(usize);

impl BlobData for SizeOnly {
    fn size(&self) -> usize {
        self.0
    }

    fn read_into(&self, _offset: usize, out: &mut [u8]) {
        out.fill(0);
    }
}

pub fn load_blob_data_if_available(blob_id: &BlobId) -> ExofsResult<Option<Vec<u8>>> {
    read_stable(blob_id, |mapping| {
        let mut out = contiguous_buffer(mapping.size_bytes as usize)?;
        let found = read_mapped_blob(blob_id, mapping, |bytes| {
            out.extend_from_slice(bytes);
            Ok(())
        })?;
        Ok(found.then_some(out))
    })
}

/// Same as [`load_blob_data_if_available`], in cache pages: the only way to read a file
/// larger than the biggest allocation.
pub(crate) fn load_blob_pages_if_available(blob_id: &BlobId) -> ExofsResult<Option<BlobPageWriter>> {
    read_stable(blob_id, |mapping| {
        let mut out = BlobPageWriter::new(mapping.size_bytes as usize)?;
        let found = read_mapped_blob(blob_id, mapping, |bytes| out.push(bytes))?;
        Ok(found.then_some(out))
    })
}

/// Reads a whole content for its checksum only. `Ok(false)` if the disk does not have it.
pub(crate) fn verify_blob(blob_id: &BlobId) -> ExofsResult<bool> {
    read_stable(blob_id, |mapping| Ok(read_mapped_blob(blob_id, mapping, |_| Ok(()))?.then_some(()))).map(|found| found.is_some())
}

/// What can be read of a content, good or not: at least its start. For repairs only.
pub(crate) fn load_damaged(blob_id: &BlobId) -> ExofsResult<Vec<u8>> {
    ensure_catalog_loaded()?;
    let Some((mapping, _)) = stored_state(blob_id) else { return Ok(Vec::new()) };
    let mut out = contiguous_buffer(mapping.size_bytes as usize)?;
    match read_mapped_blob(blob_id, mapping, |bytes| {
        out.extend_from_slice(bytes);
        Ok(())
    }) {
        Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
        _ => Ok(out),
    }
}

/// Every content that the disk has, with its size.
pub(crate) fn stored_contents() -> ExofsResult<Vec<(BlobId, u64)>> {
    ensure_catalog_loaded()?;
    let inner = OBJECT_STORE.inner.lock();
    let mut out = Vec::new();
    out.try_reserve_exact(inner.map.len()).map_err(|_| ExofsError::NoMemory)?;
    out.extend(inner.map.iter().map(|(blob, mapping)| (*blob, mapping.size_bytes)));
    Ok(out)
}

/// Runs `read` on the place of a blob on the disk, again if the blob moved meanwhile.
fn read_stable<T>(
    blob_id: &BlobId,
    read: impl Fn(PersistedBlobMapping) -> ExofsResult<Option<T>>,
) -> ExofsResult<Option<T>> {
    ensure_catalog_loaded()?;
    // Every save moves the blob. If it moved while it was being read, its former
    // blocks may already hold something else: read it again.
    let mut attempts = 0u32;
    loop {
        let state = stored_state(blob_id);
        let Some((mapping, _)) = state else {
            return Ok(None);
        };
        let data = read(mapping);
        // The version too: after several saves a blob may be back at the same place.
        if stored_state(blob_id) == state {
            return data;
        }
        attempts = attempts.wrapping_add(1);
        if attempts >= 16 {
            return Err(ExofsError::IoError);
        }
    }
}

/// Gives the content of a blob to `sink`, block after block. `false` without a disk. The content
/// is only good if there is no error: its checksum is known at the end.
fn read_mapped_blob(
    blob_id: &BlobId,
    mapping: PersistedBlobMapping,
    sink: impl FnMut(&[u8]) -> ExofsResult<()>,
) -> ExofsResult<bool> {
    if mapping.size_bytes == 0 {
        return Ok(true);
    }
    if !virtio_adapter::has_global_disk() {
        return Ok(false);
    }
    virtio_adapter::with_global_disk(|device| read_content(device, blob_id, mapping, sink)).map(|()| true)
}

/// Same, from a disk that is not used yet.
pub(super) fn read_content(
    device: &dyn crate::fs::exofs::recovery::boot_recovery::BlockDevice,
    blob_id: &BlobId,
    mapping: PersistedBlobMapping,
    mut sink: impl FnMut(&[u8]) -> ExofsResult<()>,
) -> ExofsResult<()> {
    if device.block_size() != mapping.block_size {
        return Err(ExofsError::InvalidState);
    }
    // FIX-F1: GATED decryption-at-rest (symmetric with persist). None -> plaintext.
    let at_rest_key = crate::fs::exofs::crypto::at_rest::blob_at_rest_key(blob_id);
    let block_size = mapping.block_size as usize;
    let mut remaining = mapping.size_bytes as usize;
    let mut lba = mapping.base_lba;
    let mut logical_off = 0u64;
    let mut sum = ContentSum(0);
    let mut block = contiguous_buffer(block_size)?;
    block.resize(block_size, 0);
    while remaining > 0 {
        device.read_block(lba, &mut block)?;
        // FIX-F1: decrypt the full block at its logical offset (same nonce as persist).
        if let Some(k) = at_rest_key.as_ref() {
            crate::fs::exofs::crypto::at_rest::xor_block(k, blob_id, logical_off, &mut block);
        }
        let take = core::cmp::min(remaining, block_size);
        sum.add(&block[..take]);
        sink(&block[..take])?;
        lba = lba.saturating_add(1);
        remaining = remaining.saturating_sub(take);
        logical_off = logical_off.saturating_add(block_size as u64);
        maybe_yield_io();
    }
    if mapping.size_bytes != 0 && mapping.checksum != 0 && sum.value() != mapping.checksum {
        // Better no content than a wrong one.
        return Err(ExofsError::ChecksumMismatch);
    }
    Ok(())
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
    fn a_damaged_file_is_refused_instead_of_read_wrong() {
        let device = Arc::new(MockBlockDevice::new(512, 256));
        virtio_adapter::set_global_disk_for_test(device.clone());
        OBJECT_STORE.reset_all();
        let blob_id = BlobId([0x5C; 32]);
        let payload: Vec<u8> = (0..1300u32).map(|i| (i * 31 >> 3) as u8).collect();
        assert!(persist_blob_data_if_disk(blob_id, &payload, true).test_unwrap());
        let mapping = lookup_mapping(&blob_id).test_unwrap().test_unwrap();
        assert_ne!(mapping.checksum, 0);
        let start = mapping.base_lba as usize * 512;

        // One bit, anywhere, whichever way the file is read.
        for at in (0..payload.len()).step_by(97).chain([0, 511, 512, payload.len() - 1]) {
            device.storage.lock()[start + at] ^= 1 << (at % 8);
            assert!(matches!(load_blob_data_if_available(&blob_id), Err(ExofsError::ChecksumMismatch)), "byte {at}");
            assert!(matches!(load_blob_pages_if_available(&blob_id), Err(ExofsError::ChecksumMismatch)));
            device.storage.lock()[start + at] ^= 1 << (at % 8);
        }
        assert_eq!(load_blob_data_if_available(&blob_id).test_unwrap().test_unwrap(), payload);
        // After the end, there is nothing to protect.
        device.storage.lock()[start + payload.len()] ^= 1;
        assert!(load_blob_data_if_available(&blob_id).is_ok());

        // The checksum survives a restart.
        OBJECT_STORE.reset_all();
        assert!(load_catalog_from_global_disk().test_unwrap());
        assert_eq!(lookup_mapping(&blob_id).test_unwrap().test_unwrap().checksum, mapping.checksum);
        device.storage.lock()[start] ^= 1;
        assert!(load_blob_data_if_available(&blob_id).is_err());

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
