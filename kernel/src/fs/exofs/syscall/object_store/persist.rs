//! Writes the catalog, one copy after the other, and wipes the blocks that wait for it.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::scheduler::sync::spinlock::SpinLock;

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::extents::PersistedBlobMapping;
use super::format::serialize_catalog_v2;
use super::load::{CATALOG_LOADED, CATALOG_LOAD_FAILED};
use super::store::OBJECT_STORE;
use super::zones::{
    CopyId, catalog_copy_params, is_zero_pending_marker, zero_pending_lba_from_marker,
};

#[derive(Debug, Clone, Copy)]
pub(super) struct CatalogState {
    pub(super) durable: Option<(CopyId, u64)>,
    pub(super) written: Option<(CopyId, u64)>,
    pub(super) next_gen: u64,
    pub(super) is_small_volume: bool,
    pub(super) copy_a_outdated: bool,
    pub(super) v1_raw_len: Option<u64>,
}

impl CatalogState {
    pub(super) const fn new() -> Self {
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
    pub(super) fn reset(&mut self) {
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
pub(super) static PERSIST_LOCK: SpinLock<CatalogState> = SpinLock::new(CatalogState::new());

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

static BLOCKS_MOVED: AtomicU64 = AtomicU64::new(0);

/// Changes as long as the disk is being read or written: tells slow from stuck.
pub(crate) fn transfer_progress() -> u64 {
    BLOCKS_MOVED.load(Ordering::Relaxed)
}

/// To be called between two blocks of every disk transfer. A task that has a `TaskLock`, to save what has changed or to
/// find a file, lets the others go on: this is what these locks are for, and those who want one sleep. The other
/// transfers of a system call may be in the middle of something that nobody else should see: they only let the
/// interrupts in.
#[inline]
pub(crate) fn maybe_yield_io() {
    use crate::scheduler::core::switch;
    BLOCKS_MOVED.fetch_add(1, Ordering::Relaxed);
    // No interrupt handler uses a `TaskLock`.
    let harmless = super::super::task_lock::held_by_current_task();
    if harmless != 0 {
        switch::make_room(harmless);
    } else {
        switch::maybe_yield_kthread();
        switch::let_interrupts_in(harmless);
    }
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

pub(super) fn read_catalog_copy(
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
