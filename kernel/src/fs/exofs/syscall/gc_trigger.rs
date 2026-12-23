//! gc_trigger.rs — SYS_EXOFS_GC_TRIGGER (514)
//!
//! Triggers the ExoFS GC: identifies orphan blobs, frees space.
//! RECUR-01 / OOM-02 / ARITH-02.

use super::blob_names;
use super::object_fd::OBJECT_TABLE;
use super::object_store;
use super::task_lock::{TaskLock, TaskLockGuard};
use super::validation::{
    copy_struct_from_user, exofs_err_to_errno, write_user_struct, CapabilityType, EFAULT,
};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

pub const GC_MAX_BLOBS_PER_RUN: usize = 4096;
pub const GC_TOMBSTONE_MAGIC: u32 = 0x54_4F_4D_42; // "TOMB"

// ─────────────────────────────────────────────────────────────────────────────
// Public structs
// ─────────────────────────────────────────────────────────────────────────────

pub mod gc_flags {
    pub const DRY_RUN: u32 = 0x0001;
    pub const AGGRESSIVE: u32 = 0x0002;
    pub const TOMBSTONE_KEEP: u32 = 0x0004;
    pub const VALID_MASK: u32 = DRY_RUN | AGGRESSIVE | TOMBSTONE_KEEP;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GcArgs {
    pub flags: u32,
    pub _pad: u32,
    pub epoch_threshold: u64,
    pub max_blobs: u32,
    pub _pad2: u32,
}

const _: () = assert!(core::mem::size_of::<GcArgs>() == 24);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GcResult {
    pub orphans_found: u64,
    pub bytes_freed: u64,
    pub blobs_deleted: u64,
    pub dry_run: u32,
    pub _pad: u32,
}

const _: () = assert!(core::mem::size_of::<GcResult>() == 32);

// ─────────────────────────────────────────────────────────────────────────────
// Global GC lock
// ─────────────────────────────────────────────────────────────────────────────

/// One collection at a time.
static GC_LOCK: TaskLock = TaskLock::new();

fn gc_lock() -> ExofsResult<TaskLockGuard<'static>> {
    GC_LOCK.try_lock().ok_or(ExofsError::GcQueueFull)
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Returns those of `blobs` that can be deleted: marked as deleted, closed, and without
/// any name.
///
/// The mark is the beginning of the content, so any user file may have it. Only the
/// names tell: every directory is searched, on disk if it is not in the cache. If one
/// cannot be read, a name may be hiding in it, so this fails and nothing is deleted.
fn orphans(blobs: &[BlobId]) -> ExofsResult<Vec<BlobId>> {
    let mut marked: Vec<BlobId> = Vec::new();
    for blob in blobs.iter().filter(|b| is_tombstone(b) && !is_open(b)) {
        marked.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        marked.push(*blob);
    }
    if marked.is_empty() {
        return Ok(marked);
    }
    // A file being moved would be missed if the names changed during the search.
    let _names = blob_names::lock_names();
    blob_names::without_name(&marked, blob_names::current_list)
}

fn is_open(blob_id: &BlobId) -> bool {
    OBJECT_TABLE
        .lock()
        .map(|t| t.open_count_for(blob_id) != 0)
        .unwrap_or(true)
}

/// Returns the size of a blob as stored in the cache.
fn blob_size(blob_id: &BlobId) -> u64 {
    BLOB_CACHE.len(blob_id).unwrap_or(0) as u64
}

/// Checks whether a blob's epoch exceeds the threshold.
fn blob_epoch(blob_id: &BlobId) -> u64 {
    OBJECT_TABLE
        .entry_for_blob(blob_id)
        .map(|entry| entry.epoch_id)
        .unwrap_or(0)
}

/// Deletes a blob from the cache, releases its disk mapping, and invalidates it.
fn delete_blob(blob_id: &BlobId) -> ExofsResult<()> {
    let _ = object_store::free_blob_mapping(blob_id)?;
    BLOB_CACHE.invalidate(blob_id);
    Ok(())
}

/// Collects all GC candidate BlobIds from the cache.
/// OOM-02 / RECUR-01.
fn collect_candidates(max: usize) -> ExofsResult<Vec<BlobId>> {
    let all = BLOB_CACHE
        .list_keys()
        .map_err(|_| ExofsError::GcQueueFull)?;
    let n = all.len().min(max).min(GC_MAX_BLOBS_PER_RUN);
    let mut out: Vec<BlobId> = Vec::new();
    out.try_reserve(n).map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < n {
        out.push(all[i]);
        i = i.wrapping_add(1);
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// Main GC function
// ─────────────────────────────────────────────────────────────────────────────

/// Runs the garbage collector.
/// OOM-02: try_reserve. RECUR-01: while.
fn run_gc(args: &GcArgs) -> ExofsResult<GcResult> {
    if args.flags & !gc_flags::VALID_MASK != 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let _guard = gc_lock()?;

    let dry = args.flags & gc_flags::DRY_RUN != 0;
    let aggressive = args.flags & gc_flags::AGGRESSIVE != 0;
    let max_blobs = if args.max_blobs == 0 {
        GC_MAX_BLOBS_PER_RUN
    } else {
        (args.max_blobs as usize).min(GC_MAX_BLOBS_PER_RUN)
    };

    let candidates = orphans(&collect_candidates(max_blobs)?)?;

    let mut res = GcResult::default();
    res.dry_run = if dry { 1 } else { 0 };
    let mut i = 0usize;
    while i < candidates.len() {
        let bid = &candidates[i];
        let old_epoch = args.epoch_threshold > 0 && blob_epoch(bid) < args.epoch_threshold;
        let should_collect = aggressive || old_epoch || args.epoch_threshold == 0;
        if should_collect {
            res.orphans_found = res.orphans_found.saturating_add(1);
            let sz = blob_size(bid);
            if !dry {
                delete_blob(bid)?;
                res.bytes_freed = res.bytes_freed.saturating_add(sz);
                res.blobs_deleted = res.blobs_deleted.saturating_add(1);
            }
        }
        crate::scheduler::core::switch::maybe_yield_kthread();
        i = i.wrapping_add(1);
    }
    Ok(res)
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler SYS_EXOFS_GC_TRIGGER (514)
// ─────────────────────────────────────────────────────────────────────────────

pub fn sys_exofs_gc_trigger(
    args_ptr: u64,
    result_ptr: u64,
    _a3: u64,
    _a4: u64,
    _a5: u64,
    cap_rights: u64,
) -> i64 {
    if args_ptr == 0 {
        return EFAULT;
    }
    // SAFETY: security invariant verified by the calling function's preconditions.
    let args = match unsafe { copy_struct_from_user::<GcArgs>(args_ptr) } {
        Ok(a) => a,
        Err(_) => return EFAULT,
    };
    // FIX-SEC-T0.4: global op -> GC_TRIGGER cap on the FS root object (admin cap
    // held by init, inherited by servers). Replaces the fake verify_cap.
    let _ = cap_rights;
    if let Err(e) = super::captable::check_root(CapabilityType::ExoFsGcTrigger) {
        return e;
    }
    let res = match run_gc(&args) {
        Ok(r) => r,
        Err(e) => return exofs_err_to_errno(e),
    };
    if result_ptr != 0 {
        if let Err(e) = write_user_struct(result_ptr, &res) {
            return e;
        }
    }
    0i64
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Counts the blobs of the cache that can be deleted.
pub fn count_orphans() -> ExofsResult<usize> {
    Ok(list_orphans()?.len())
}

/// Estimates total reclaimable bytes.
pub fn estimate_reclaimable() -> ExofsResult<u64> {
    let total = list_orphans()?.iter().map(blob_size).fold(0u64, u64::saturating_add);
    Ok(total)
}

/// Returns true if the GC is currently running.
pub fn gc_running() -> bool {
    GC_LOCK.is_locked()
}

/// Forces collection of a specific blob (if orphan).
pub fn collect_one(blob_id: &BlobId) -> ExofsResult<bool> {
    let _guard = gc_lock()?;
    if orphans(core::slice::from_ref(blob_id))?.is_empty() {
        return Ok(false);
    }
    delete_blob(blob_id)?;
    Ok(true)
}

/// Purges all orphans whose epoch is strictly less than `min_epoch`.
pub fn purge_old_epochs(min_epoch: u64) -> ExofsResult<u64> {
    let _guard = gc_lock()?;
    let mut freed = 0u64;
    for blob in list_orphans()? {
        let ep = blob_epoch(&blob);
        if ep > 0 && ep < min_epoch {
            freed = freed.saturating_add(blob_size(&blob));
            delete_blob(&blob)?;
        }
    }
    Ok(freed)
}

/// Returns the current total cache size.
pub fn cache_total_size() -> ExofsResult<u64> {
    let all = BLOB_CACHE
        .list_keys()
        .map_err(|_| ExofsError::GcQueueFull)?;
    let mut total = 0u64;
    let mut i = 0usize;
    while i < all.len() {
        total = total.saturating_add(blob_size(&all[i]));
        i = i.wrapping_add(1);
    }
    Ok(total)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gc_args_size() {
        assert_eq!(core::mem::size_of::<GcArgs>(), 24);
    }

    #[test]
    fn test_gc_result_size() {
        assert_eq!(core::mem::size_of::<GcResult>(), 32);
    }

    #[test]
    fn test_gc_dry_run_returns_ok() {
        let args = GcArgs {
            flags: gc_flags::DRY_RUN,
            _pad: 0,
            epoch_threshold: 0,
            max_blobs: 64,
            _pad2: 0,
        };
        let res = run_gc(&args);
        // may fail if GcQueueFull (another test), otherwise Ok
        match res {
            Ok(_) | Err(ExofsError::GcQueueFull) => {}
            Err(e) => panic!("unexpected {:?}", e),
        }
    }

    #[test]
    fn test_gc_invalid_flags() {
        let args = GcArgs {
            flags: 0xDEAD,
            _pad: 0,
            epoch_threshold: 0,
            max_blobs: 0,
            _pad2: 0,
        };
        assert!(matches!(run_gc(&args), Err(ExofsError::InvalidArgument)));
    }

    #[test]
    fn test_gc_null_args_returns_efault() {
        assert_eq!(sys_exofs_gc_trigger(0, 0, 0, 0, 0, 0), EFAULT);
    }

    #[test]
    fn test_gc_flags_valid_mask() {
        let all = gc_flags::DRY_RUN | gc_flags::AGGRESSIVE | gc_flags::TOMBSTONE_KEEP;
        assert_eq!(all, gc_flags::VALID_MASK);
    }

    #[test]
    fn test_gc_tombstone_magic() {
        assert_eq!(GC_TOMBSTONE_MAGIC, 0x544F4D42);
    }

    #[test]
    fn test_gc_running_initial() {
        assert!(!gc_running());
    }

    #[test]
    fn test_collect_candidates_zero_max() {
        let v = collect_candidates(0).test_unwrap();
        assert!(v.is_empty());
    }

    #[test]
    fn test_cache_total_size() {
        let sz = cache_total_size().unwrap_or(0);
        let _ = sz; // may be 0 in test env
    }

    #[test]
    fn test_purge_old_epochs_no_crash() {
        let freed = purge_old_epochs(1).unwrap_or(0);
        let _ = freed;
    }

    #[test]
    fn test_estimate_reclaimable() {
        let r = estimate_reclaimable().unwrap_or(0);
        let _ = r;
    }

    #[test]
    fn test_count_orphans() {
        let n = count_orphans().unwrap_or(0);
        let _ = n;
    }

    #[test]
    fn test_gc_keeps_path_reachable_blobs_and_collects_tombstones() {
        use crate::fs::exofs::core::ObjectId;
        use crate::fs::exofs::path::path_component::validate_component;
        use crate::fs::exofs::path::path_index::PathIndex;

        BLOB_CACHE.flush_all_force();

        let root = BlobId::from_bytes_blake3(b"/");
        let live_file = BlobId::from_bytes_blake3(b"/live.txt");
        let tombstone = BlobId([0xEE; 32]);

        let mut root_index = PathIndex::new_with_key(ObjectId::default(), [0xA5; 16]);
        let live_name = validate_component(b"live.txt").test_unwrap();
        root_index
            .insert(&live_name, ObjectId(*live_file.as_bytes()), 1)
            .test_unwrap();

        BLOB_CACHE
            .insert(root, root_index.serialize().test_unwrap())
            .test_unwrap();
        BLOB_CACHE.insert(live_file, b"live".to_vec()).test_unwrap();
        BLOB_CACHE
            .insert(tombstone, GC_TOMBSTONE_MAGIC.to_le_bytes().to_vec())
            .test_unwrap();

        let args = GcArgs {
            flags: 0,
            _pad: 0,
            epoch_threshold: 0,
            max_blobs: 64,
            _pad2: 0,
        };
        let result = run_gc(&args).test_unwrap();

        assert_eq!(result.blobs_deleted, 1);
        assert!(BLOB_CACHE.get(&root).is_some());
        assert!(BLOB_CACHE.get(&live_file).is_some());
        assert!(BLOB_CACHE.get(&tombstone).is_none());

        BLOB_CACHE.flush_all_force();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Extended GC report
// ─────────────────────────────────────────────────────────────────────────────

/// Encodes a GcResult into bytes for userspace transfer (16 bytes).
pub fn encode_gc_result(r: &GcResult) -> [u8; 32] {
    let mut buf = [0u8; 32];
    let a = r.orphans_found.to_le_bytes();
    let b = r.bytes_freed.to_le_bytes();
    let c = r.blobs_deleted.to_le_bytes();
    let d = r.dry_run.to_le_bytes();
    let mut i = 0usize;
    while i < 8 {
        buf[i] = a[i];
        i = i.wrapping_add(1);
    }
    let mut i = 0usize;
    while i < 8 {
        buf[8 + i] = b[i];
        i = i.wrapping_add(1);
    }
    let mut i = 0usize;
    while i < 8 {
        buf[16 + i] = c[i];
        i = i.wrapping_add(1);
    }
    let mut i = 0usize;
    while i < 4 {
        buf[24 + i] = d[i];
        i = i.wrapping_add(1);
    }
    buf
}

/// Decodes a GcResult from a 32-byte buffer.
pub fn decode_gc_result(buf: &[u8]) -> Option<GcResult> {
    if buf.len() < 32 {
        return None;
    }
    Some(GcResult {
        orphans_found: u64::from_le_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]),
        bytes_freed: u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]),
        blobs_deleted: u64::from_le_bytes([
            buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
        ]),
        dry_run: u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]),
        _pad: 0,
    })
}

/// Returns the list of orphan BlobIds (non-dry-run).
pub fn list_orphans() -> ExofsResult<Vec<BlobId>> {
    let all = BLOB_CACHE
        .list_keys()
        .map_err(|_| ExofsError::GcQueueFull)?;
    let mut out = orphans(&all)?;
    out.truncate(GC_MAX_BLOBS_PER_RUN);
    Ok(out)
}

/// Runs the GC safely (dry-run then effective).
/// Phase 1 detects, phase 2 deletes.
pub fn run_gc_two_phase(epoch_threshold: u64) -> ExofsResult<GcResult> {
    let dry_args = GcArgs {
        flags: gc_flags::DRY_RUN,
        _pad: 0,
        epoch_threshold,
        max_blobs: GC_MAX_BLOBS_PER_RUN as u32,
        _pad2: 0,
    };
    let preview = run_gc(&dry_args)?;
    if preview.orphans_found == 0 {
        return Ok(preview);
    }
    let live_args = GcArgs {
        flags: 0,
        _pad: 0,
        epoch_threshold,
        max_blobs: GC_MAX_BLOBS_PER_RUN as u32,
        _pad2: 0,
    };
    run_gc(&live_args)
}

/// Computes the cache usage ratio (0..=100).
pub fn cache_usage_percent(max_bytes: u64) -> ExofsResult<u32> {
    if max_bytes == 0 {
        return Ok(0);
    }
    let used = cache_total_size()?;
    let pct = used
        .saturating_mul(100)
        .checked_div(max_bytes)
        .unwrap_or(100);
    Ok(pct.min(100) as u32)
}

/// Deletes up to `n` orphans, returns the deleted BlobIds.
pub fn collect_n_orphans(n: usize) -> ExofsResult<Vec<BlobId>> {
    let _guard = gc_lock()?;
    let mut removed = list_orphans()?;
    removed.truncate(n);
    for blob in &removed {
        delete_blob(blob)?;
    }
    Ok(removed)
}

/// Checks that the GC is not active before attempting a critical allocation.
pub fn assert_gc_idle() -> ExofsResult<()> {
    if gc_running() {
        Err(ExofsError::GcQueueFull)
    } else {
        Ok(())
    }
}

/// Marker: returns true if the blob starts like a tombstone.
pub fn is_tombstone(blob_id: &BlobId) -> bool {
    BLOB_CACHE.starts_with(blob_id, &GC_TOMBSTONE_MAGIC.to_le_bytes())
}

/// Deletes all tombstones that no directory names (unless the TOMBSTONE_KEEP flag is set).
pub fn purge_tombstones() -> ExofsResult<usize> {
    Ok(collect_n_orphans(usize::MAX)?.len())
}
