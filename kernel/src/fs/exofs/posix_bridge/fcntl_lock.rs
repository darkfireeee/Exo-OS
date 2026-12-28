//! fcntl_lock.rs — POSIX byte-range locking (F_SETLK / F_GETLK / F_SETLKW)
//!
//! Implements a POSIX-compatible byte-range lock manager on top of
//! ExoFS objects. Each object has its own lock queue indexed by its
//! `object_id`. Write/Write and Read/Write conflicts are detected.
//!
//! RECUR-01 / OOM-02 / ARITH-02 — ExofsError exclusively.

use crate::scheduler::sync::held;
use crate::security::shares::{Asker, Charge, Kind};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

pub const MAX_LOCKS_PER_OBJECT: usize = 256;
pub const LOCK_RANGE_MAX: u64 = u64::MAX / 2;

// ─────────────────────────────────────────────────────────────────────────────
// Types
// ─────────────────────────────────────────────────────────────────────────────

/// POSIX lock type (equivalent to F_RDLCK / F_WRLCK / F_UNLCK).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockKind {
    Read = 0,
    Write = 1,
    Unlock = 2,
}

/// Byte-range lock entry.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ByteRangeLock {
    pub object_id: u64,
    pub pid: u64,
    pub tid: u64,
    pub start: u64,
    pub length: u64,
    pub kind: LockKind,
    pub _pad: [u8; 7],
}

const _: () = assert!(core::mem::size_of::<ByteRangeLock>() == 48);

/// Result of an F_GETLK request.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LockInfo {
    pub conflicting_pid: u64,
    pub conflicting_tid: u64,
    pub start: u64,
    pub length: u64,
    pub kind: u8,
    pub blocked: u8,
    pub _pad: [u8; 6],
}

const _: () = assert!(core::mem::size_of::<LockInfo>() == 40);

// ─────────────────────────────────────────────────────────────────────────────
// Internal table entry (by object_id)
// ─────────────────────────────────────────────────────────────────────────────

struct ObjectLockSlot {
    object_id: u64,
    locks: Vec<ByteRangeLock>,
    /// What it costs to the user whose program has locked it first.
    _place: Charge,
}

// ─────────────────────────────────────────────────────────────────────────────
// Global table — spinlock via UnsafeCell + AtomicU64
// ─────────────────────────────────────────────────────────────────────────────

use core::cell::UnsafeCell;

pub struct FcntlLockTable {
    slots: UnsafeCell<Vec<ObjectLockSlot>>,
    spinlock: AtomicU64,
    count: AtomicU64,
}

unsafe impl Sync for FcntlLockTable {}
unsafe impl Send for FcntlLockTable {}

/// The locks of `fcntl`: of a program, on ranges of bytes.
pub static FCNTL_LOCK_TABLE: FcntlLockTable = FcntlLockTable::new_const();
/// The locks of `flock`: of an open file, whoever holds it, and apart from the former ones. `pid` is the number of the
/// open file.
pub static FLOCK_TABLE: FcntlLockTable = FcntlLockTable::new_const();

/// The number under which the locks of a content are kept.
pub fn lock_object(blob: &crate::fs::exofs::core::BlobId) -> u64 {
    let mut first = [0u8; 8];
    first.copy_from_slice(&blob.0[..8]);
    u64::from_le_bytes(first)
}

impl FcntlLockTable {
    pub const fn new_const() -> Self {
        Self {
            slots: UnsafeCell::new(Vec::new()),
            spinlock: AtomicU64::new(0),
            count: AtomicU64::new(0),
        }
    }

    fn lock_acquire(&self) {
        let entry = held::want(core::ptr::from_ref(&self.spinlock).cast(), held::give_back_word);
        while self
            .spinlock
            .compare_exchange(0, entry, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }

    fn lock_release(&self) {
        self.spinlock.store(0, Ordering::Release);
        held::no_longer(core::ptr::from_ref(&self.spinlock).cast());
    }

    // ─── Search or create slot for an object_id ───

    /// Finds slot index for `object_id`. RECUR-01: while.
    fn find_slot(slots: &[ObjectLockSlot], object_id: u64) -> Option<usize> {
        let mut i = 0usize;
        while i < slots.len() {
            if slots[i].object_id == object_id {
                return Some(i);
            }
            i = i.wrapping_add(1);
        }
        None
    }

    // ─── Test overlap between two ranges ───

    /// Returns true if [a_start, a_start+a_len) overlaps [b_start, b_start+b_len).
    /// ARITH-02: checked_add.
    fn overlaps(a_start: u64, a_len: u64, b_start: u64, b_len: u64) -> bool {
        let a_end = a_start.saturating_add(a_len);
        let b_end = b_start.saturating_add(b_len);
        a_start < b_end && b_start < a_end
    }

    /// Tests if a lock conflicts with existing locks.
    /// RECUR-01: while.
    fn has_conflict(existing: &[ByteRangeLock], candidate: &ByteRangeLock) -> Option<usize> {
        let mut i = 0usize;
        while i < existing.len() {
            let e = &existing[i];
            // Same pid/tid -> no internal conflict.
            if e.pid == candidate.pid && e.tid == candidate.tid {
                i = i.wrapping_add(1);
                continue;
            }
            let over = Self::overlaps(candidate.start, candidate.length, e.start, e.length);
            if over && (candidate.kind == LockKind::Write || e.kind == LockKind::Write) {
                return Some(i);
            }
            i = i.wrapping_add(1);
        }
        None
    }

    // ─── Main API ───

    /// Acquires a byte-range lock (F_SETLK / F_SETLKW).
    /// OOM-02: try_reserve. RECUR-01: while.
    pub fn acquire(&self, lock: ByteRangeLock) -> ExofsResult<()> {
        if lock.kind == LockKind::Unlock {
            return self.release(lock.object_id, lock.pid, lock.tid, lock.start, lock.length);
        }
        if lock.length == 0 {
            return Err(ExofsError::InvalidArgument);
        }
        if lock.start > LOCK_RANGE_MAX {
            return Err(ExofsError::InvalidArgument);
        }

        let asker = Asker::of(crate::fs::exofs::syscall::object_fd::entry::current_owner_pid() as u32);
        self.lock_acquire();
        let result = self.acquire_inner(lock, asker);
        self.lock_release();
        result
    }

    /// `locks` without the bytes `[start, end)` of this holder: what is before and after stays.
    fn without(locks: &[ByteRangeLock], pid: u64, tid: u64, start: u64, end: u64) -> ExofsResult<Vec<ByteRangeLock>> {
        let mut kept = Vec::new();
        // One lock is cut in two at most, and one is added by the caller.
        kept.try_reserve(locks.len() + 2).map_err(|_| ExofsError::NoMemory)?;
        for lock in locks {
            let lock_end = lock.start.saturating_add(lock.length);
            if lock.pid != pid || lock.tid != tid || lock_end <= start || lock.start >= end {
                kept.push(*lock);
                continue;
            }
            if lock.start < start {
                kept.push(ByteRangeLock { length: start - lock.start, ..*lock });
            }
            if lock_end > end {
                kept.push(ByteRangeLock { start: end, length: lock_end - end, ..*lock });
            }
        }
        Ok(kept)
    }

    fn acquire_inner(&self, lock: ByteRangeLock, asker: Asker) -> ExofsResult<()> {
        // SAFETY: the spinlock is held by the caller.
        let slots = unsafe { &mut *self.slots.get() };

        if let Some(idx) = Self::find_slot(slots, lock.object_id) {
            if Self::has_conflict(&slots[idx].locks, &lock).is_some() {
                return Err(ExofsError::PermissionDenied);
            }
            // What this holder had on these bytes is replaced; what touches them and says the same is one lock.
            let mut new = lock;
            let mut end = lock.start.saturating_add(lock.length);
            let mut kept = Self::without(&slots[idx].locks, lock.pid, lock.tid, new.start, end)?;
            kept.retain(|other| {
                let other_end = other.start.saturating_add(other.length);
                let joins = other.pid == new.pid
                    && other.tid == new.tid
                    && other.kind == new.kind
                    && (other_end == new.start || other.start == end);
                if joins {
                    new.start = new.start.min(other.start);
                    end = end.max(other_end);
                }
                !joins
            });
            new.length = end - new.start;
            if kept.len() >= MAX_LOCKS_PER_OBJECT {
                return Err(ExofsError::QuotaExceeded);
            }
            kept.push(new);
            slots[idx].locks = kept;
        } else {
            let place = asker.place(Kind::LockedFiles, slots.len()).ok_or(ExofsError::QuotaExceeded)?;
            slots.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
            let mut v: Vec<ByteRangeLock> = Vec::new();
            v.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
            v.push(lock);
            slots.push(ObjectLockSlot {
                object_id: lock.object_id,
                locks: v,
                _place: place,
            });
            self.count.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Gives back `length` bytes from `start`; all of them if `length` is 0.
    pub fn release(&self, object_id: u64, pid: u64, tid: u64, start: u64, length: u64) -> ExofsResult<()> {
        let (start, end) = match length {
            0 => (0, u64::MAX),
            _ => (start, start.saturating_add(length)),
        };
        self.lock_acquire();
        // SAFETY: the spinlock is held until `lock_release`.
        let slots = unsafe { &mut *self.slots.get() };
        let mut result = Ok(());
        if let Some(idx) = Self::find_slot(slots, object_id) {
            match Self::without(&slots[idx].locks, pid, tid, start, end) {
                Ok(kept) if kept.len() > MAX_LOCKS_PER_OBJECT => result = Err(ExofsError::QuotaExceeded),
                Ok(kept) if kept.is_empty() => {
                    slots.remove(idx);
                    self.count.fetch_sub(1, Ordering::Relaxed);
                }
                Ok(kept) => slots[idx].locks = kept,
                Err(error) => result = Err(error),
            }
        }
        self.lock_release();
        result
    }

    /// Everything that this holder has on this content, without allocating: it ends, or closes the file.
    pub fn release_holder(&self, object_id: u64, pid: u64) {
        self.lock_acquire();
        // SAFETY: the spinlock is held until `lock_release`.
        let slots = unsafe { &mut *self.slots.get() };
        if let Some(idx) = Self::find_slot(slots, object_id) {
            slots[idx].locks.retain(|lock| lock.pid != pid);
            if slots[idx].locks.is_empty() {
                slots.remove(idx);
                self.count.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.lock_release();
    }

    #[cfg(test)]
    pub fn release_all_pid(&self, pid: u64) {
        self.lock_acquire();
        // SAFETY: exclusive access guaranteed by atomic lock acquired beforehand.
        let slots = unsafe { &mut *self.slots.get() };
        let mut si = 0usize;
        while si < slots.len() {
            let v = &mut slots[si].locks;
            let mut li = 0usize;
            while li < v.len() {
                if v[li].pid == pid {
                    v.remove(li);
                } else {
                    li = li.wrapping_add(1);
                }
            }
            if slots[si].locks.is_empty() {
                slots.remove(si);
                self.count.fetch_sub(1, Ordering::Relaxed);
            } else {
                si = si.wrapping_add(1);
            }
        }
        self.lock_release();
    }

    /// F_GETLK: tests if a lock is possible, returns the conflict if present.
    pub fn test_lock(&self, candidate: &ByteRangeLock) -> ExofsResult<Option<LockInfo>> {
        self.lock_acquire();
        // SAFETY: exclusive access guaranteed by atomic lock acquired beforehand.
        let slots = unsafe { &*self.slots.get() };
        let result = if let Some(idx) = Self::find_slot(slots, candidate.object_id) {
            match Self::has_conflict(&slots[idx].locks, candidate) {
                Some(ci) => {
                    let c = &slots[idx].locks[ci];
                    Ok(Some(LockInfo {
                        conflicting_pid: c.pid,
                        conflicting_tid: c.tid,
                        start: c.start,
                        length: c.length,
                        kind: c.kind as u8,
                        blocked: 1,
                        _pad: [0; 6],
                    }))
                }
                None => Ok(None),
            }
        } else {
            Ok(None)
        };
        self.lock_release();
        result
    }

    /// Returns the number of currently locked objects.
    #[cfg(test)]
    pub fn locked_object_count(&self) -> usize {
        self.lock_acquire();
        // SAFETY: exclusive access guaranteed by atomic lock acquired beforehand.
        let n = unsafe { (*self.slots.get()).len() };
        self.lock_release();
        n
    }

    /// Returns the number of active locks on an object.
    #[cfg(test)]
    pub fn lock_count_for(&self, object_id: u64) -> usize {
        self.lock_acquire();
        // SAFETY: exclusive access guaranteed by atomic lock acquired beforehand.
        let slots = unsafe { &*self.slots.get() };
        let n = if let Some(idx) = Self::find_slot(slots, object_id) {
            slots[idx].locks.len()
        } else {
            0
        };
        self.lock_release();
        n
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Public helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Ergonomically constructs a ByteRangeLock.
pub fn make_lock(
    object_id: u64,
    pid: u64,
    tid: u64,
    start: u64,
    length: u64,
    kind: LockKind,
) -> ByteRangeLock {
    ByteRangeLock {
        object_id,
        pid,
        tid,
        start,
        length,
        kind,
        _pad: [0; 7],
    }
}

/// Returns true if two ranges overlap.
/// ARITH-02: saturating_add.
#[cfg(test)]
pub fn ranges_overlap(a_start: u64, a_len: u64, b_start: u64, b_len: u64) -> bool {
    let a_end = a_start.saturating_add(a_len);
    let b_end = b_start.saturating_add(b_len);
    a_start < b_end && b_start < a_end
}

/// Returns total size of a union of two ranges (without holes).
/// ARITH-02: saturating_add/sub.
#[cfg(test)]
pub fn union_range_size(a_start: u64, a_len: u64, b_start: u64, b_len: u64) -> u64 {
    let a_end = a_start.saturating_add(a_len);
    let b_end = b_start.saturating_add(b_len);
    let start = a_start.min(b_start);
    let end = a_end.max(b_end);
    end.saturating_sub(start)
}

/// Validates lock parameters.
pub fn validate_lock(lock: &ByteRangeLock) -> ExofsResult<()> {
    if lock.length == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    if lock.start > LOCK_RANGE_MAX {
        return Err(ExofsError::InvalidArgument);
    }
    if lock.start.checked_add(lock.length).is_none() {
        return Err(ExofsError::InvalidArgument);
    }
    match lock.kind {
        LockKind::Read | LockKind::Write | LockKind::Unlock => Ok(()),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn tbl() -> FcntlLockTable {
        FcntlLockTable::new_const()
    }

    fn mk(oid: u64, pid: u64, start: u64, len: u64, k: LockKind) -> ByteRangeLock {
        make_lock(oid, pid, 0, start, len, k)
    }

    #[test]
    fn test_lock_size() {
        assert_eq!(core::mem::size_of::<ByteRangeLock>(), 48);
    }

    #[test]
    fn test_lock_info_size() {
        assert_eq!(core::mem::size_of::<LockInfo>(), 40);
    }

    #[test]
    fn test_acquire_read_ok() {
        let t = tbl();
        let l = mk(1, 100, 0, 512, LockKind::Read);
        assert!(t.acquire(l).is_ok());
    }

    #[test]
    fn test_two_reads_no_conflict() {
        let t = tbl();
        assert!(t.acquire(mk(1, 100, 0, 512, LockKind::Read)).is_ok());
        assert!(t.acquire(mk(1, 101, 0, 512, LockKind::Read)).is_ok());
    }

    #[test]
    fn test_read_write_conflict() {
        let t = tbl();
        t.acquire(mk(1, 100, 0, 512, LockKind::Read)).test_unwrap();
        assert!(t.acquire(mk(1, 200, 0, 512, LockKind::Write)).is_err());
    }

    #[test]
    fn test_write_write_conflict() {
        let t = tbl();
        t.acquire(mk(1, 100, 0, 512, LockKind::Write)).test_unwrap();
        assert!(t.acquire(mk(1, 200, 0, 512, LockKind::Write)).is_err());
    }

    #[test]
    fn test_no_overlap_no_conflict() {
        let t = tbl();
        t.acquire(mk(1, 100, 0, 256, LockKind::Write)).test_unwrap();
        assert!(t.acquire(mk(1, 200, 256, 256, LockKind::Write)).is_ok());
    }

    #[test]
    fn test_release() {
        let t = tbl();
        t.acquire(mk(1, 100, 0, 512, LockKind::Write)).test_unwrap();
        t.release(1, 100, 0, 0, 0).test_unwrap();
        assert_eq!(t.lock_count_for(1), 0);
    }

    #[test]
    fn test_release_all_pid() {
        let t = tbl();
        t.acquire(mk(1, 100, 0, 256, LockKind::Write)).test_unwrap();
        t.acquire(mk(2, 100, 0, 256, LockKind::Write)).test_unwrap();
        t.release_all_pid(100);
        assert_eq!(t.locked_object_count(), 0);
    }

    #[test]
    fn test_test_lock_conflict() {
        let t = tbl();
        t.acquire(mk(1, 100, 0, 512, LockKind::Write)).test_unwrap();
        let candidate = mk(1, 200, 0, 512, LockKind::Write);
        let info = t.test_lock(&candidate).test_unwrap();
        assert!(info.is_some());
        assert_eq!(info.test_unwrap().conflicting_pid, 100);
    }

    #[test]
    fn test_validate_lock_zero_len() {
        let l = make_lock(1, 1, 0, 0, 0, LockKind::Read);
        assert!(validate_lock(&l).is_err());
    }

    #[test]
    fn test_ranges_overlap() {
        assert!(ranges_overlap(0, 10, 5, 10));
        assert!(!ranges_overlap(0, 5, 5, 5));
    }

    #[test]
    fn test_union_range_size() {
        assert_eq!(union_range_size(0, 10, 5, 10), 15);
    }

    #[test]
    fn test_same_pid_no_conflict() {
        let t = tbl();
        t.acquire(mk(1, 100, 0, 512, LockKind::Write)).test_unwrap();
        // Same pid -> no conflict (POSIX rule)
        assert!(t.acquire(mk(1, 100, 0, 512, LockKind::Write)).is_ok());
    }
}
