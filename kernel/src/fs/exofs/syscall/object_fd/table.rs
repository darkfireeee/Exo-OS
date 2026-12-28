//! Synchronized ExoFS open-object FD table (`ObjectFdTable`, `OBJECT_TABLE`).
//!
//! Extracted from `exofs/syscall/object_fd/mod.rs` so `mod.rs` remains a pure wiring facade.

use crate::scheduler::sync::held;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

use super::entry::{current_owner_pid, owner_matches, ObjectFdEntry};
use super::flags as open_flags;
use super::table_inner::ObjectFdTableInner;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::security::shares::Asker;

pub struct ObjectFdTable {
    inner: UnsafeCell<ObjectFdTableInner>,
    lock: AtomicU64,
}

unsafe impl Sync for ObjectFdTable {}
unsafe impl Send for ObjectFdTable {}

impl ObjectFdTable {
    pub const fn new_const() -> Self {
        Self {
            inner: UnsafeCell::new(ObjectFdTableInner::new()),
            lock: AtomicU64::new(0),
        }
    }

    fn acquire(&self) {
        let entry = held::want(core::ptr::from_ref(&self.lock).cast(), held::give_back_word);
        while self
            .lock
            .compare_exchange(0, entry, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }

    fn release(&self) {
        self.lock.store(0, Ordering::Release);
        held::no_longer(core::ptr::from_ref(&self.lock).cast());
    }

    pub fn open(
        &self,
        blob_id: BlobId,
        flags: u32,
        size: u64,
        epoch_id: u64,
        owner_uid: u64,
    ) -> ExofsResult<u32> {
        if !open_flags::validate(flags) {
            return Err(ExofsError::InvalidArgument);
        }
        let effective_owner = if owner_uid == 0 {
            current_owner_pid()
        } else {
            owner_uid
        };
        let asker = Asker::of(effective_owner as u32);
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let opened = unsafe { &mut *self.inner.get() }.open_slot(blob_id, flags, size, epoch_id, effective_owner, asker);
        self.release();
        opened
    }

    pub fn close(&self, fd: u32) -> bool {
        self.acquire();
        let owner = current_owner_pid();
        let inner = unsafe { &mut *self.inner.get() };
        let found = match inner.get_entry(fd) {
            Ok(entry) if owner_matches(entry, owner) => inner.close_and_unlock(fd),
            _ => false,
        };
        self.release();
        if found {
        } else {
        }
        found
    }

    /// The file that was closed.
    pub fn close_for_cleanup(&self, fd: u32) -> Option<ObjectFdEntry> {
        self.acquire();
        let inner = unsafe { &mut *self.inner.get() };
        let entry = inner.get_entry(fd).ok();
        let found = if entry.is_some() {
            inner.close_and_unlock(fd)
        } else {
            false
        };
        self.release();
        if found {
            entry
        } else {
            None
        }
    }

    pub fn get(&self, fd: u32) -> ExofsResult<ObjectFdEntry> {
        self.acquire();
        let r = unsafe { &*self.inner.get() }.get_entry(fd);
        self.release();
        match r {
            Ok(entry) => {
                if !owner_matches(entry, current_owner_pid()) {
                    return Err(ExofsError::PermissionDenied);
                }
                Ok(entry)
            }
            Err(err) => {
                Err(err)
            }
        }
    }

    /// Same, for the kernel that looks at the file of another program than the one that calls.
    pub fn get_for(&self, fd: u32, owner: u64) -> Option<ObjectFdEntry> {
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let entry = unsafe { &*self.inner.get() }.get_entry(fd);
        self.release();
        entry.ok().filter(|entry| owner != 0 && entry.owner_uid == owner)
    }

    pub fn blob_id_of(&self, fd: u32) -> ExofsResult<BlobId> {
        self.get(fd).map(|e| e.blob_id)
    }

    pub fn set_cursor(&self, fd: u32, cursor: u64) -> ExofsResult<()> {
        self.get(fd)?;
        self.acquire();
        let r = unsafe { &mut *self.inner.get() }.change(fd, |entry| entry.cursor = cursor);
        self.release();
        r
    }

    /// Same, unless somebody has moved it meanwhile.
    pub fn move_cursor(&self, fd: u32, from: u64, to: u64) -> ExofsResult<()> {
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let r = unsafe { &mut *self.inner.get() }.change(fd, |entry| {
            if entry.cursor == from {
                entry.cursor = to;
            }
        });
        self.release();
        r
    }

    /// Keeps what the file looked like, until it is closed.
    pub fn set_was(&self, fd: u32, was: u16) -> ExofsResult<()> {
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let r = unsafe { &mut *self.inner.get() }.change(fd, |entry| entry.was = Some(was));
        self.release();
        r
    }

    pub fn set_flocked(&self, fd: u32) -> ExofsResult<()> {
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let r = unsafe { &mut *self.inner.get() }.change(fd, |entry| entry.is_flocked = true);
        self.release();
        r
    }

    /// What was opened is a folder.
    pub fn set_folder(&self, fd: u32) -> ExofsResult<()> {
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let r = unsafe { &mut *self.inner.get() }.change(fd, |entry| entry.is_folder = true);
        self.release();
        r
    }

    pub fn set_size(&self, fd: u32, size: u64) -> ExofsResult<()> {
        self.get(fd)?;
        self.acquire();
        let r = unsafe { &mut *self.inner.get() }.change(fd, |entry| entry.size = size);
        self.release();
        r
    }

    /// A number that the descriptors of the same opened file have in common: they share its cursor.
    pub fn place(&self, fd: u32) -> Option<usize> {
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let place = unsafe { &*self.inner.get() }.canonical_slot_of_fd(fd).ok();
        self.release();
        place
    }

    pub fn advance_cursor(&self, fd: u32, n: u64) -> ExofsResult<u64> {
        self.get(fd)?;
        self.acquire();
        let inner = unsafe { &mut *self.inner.get() };
        let idx = inner.canonical_slot_of_fd(fd);
        match idx {
            Err(e) => {
                self.release();
                Err(e)
            }
            Ok(i) => {
                let entry = inner.entry_mut(i);
                entry.advance_cursor(n);
                let new_cursor = entry.cursor;
                self.release();
                Ok(new_cursor)
            }
        }
    }

    pub fn dup(&self, fd: u32) -> ExofsResult<u32> {
        self.dup_for(fd, None)
    }

    pub fn dup_checked_for_owner(&self, fd: u32, target_owner: u64) -> ExofsResult<u32> {
        self.dup_for(fd, Some(target_owner))
    }

    /// `None`: for whoever has it already.
    fn dup_for(&self, fd: u32, target_owner: Option<u64>) -> ExofsResult<u32> {
        let owner = current_owner_pid();
        let asker = Asker::of(owner as u32);
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let inner = unsafe { &mut *self.inner.get() };
        let r = match inner.get_entry(fd) {
            Ok(entry) if owner_matches(entry, owner) => inner.dup_fd_with_owner(fd, target_owner.unwrap_or(entry.owner_uid), asker),
            Ok(_) => Err(ExofsError::PermissionDenied),
            Err(err) => Err(err),
        };
        self.release();
        r
    }

    /// What a message has brought: whoever takes it pays for it.
    pub fn dup_transferred(&self, fd: u32, target_owner: u64) -> ExofsResult<u32> {
        let asker = Asker::of(target_owner as u32);
        self.acquire();
        let inner = unsafe { &mut *self.inner.get() };
        let r = match inner.get_entry(fd) {
            Ok(entry) if entry.owner_uid == 0 => inner.dup_fd_with_owner(fd, target_owner, asker),
            Ok(_) => Err(ExofsError::PermissionDenied),
            Err(err) => Err(err),
        };
        self.release();
        r
    }

    pub fn set_status_flags(&self, fd: u32, flags: u32) -> ExofsResult<u32> {
        self.acquire();
        let owner = current_owner_pid();
        let inner = unsafe { &mut *self.inner.get() };
        let r = match inner.get_entry(fd) {
            Ok(entry) if owner_matches(entry, owner) => inner.set_status_flags(fd, flags),
            Ok(_) => Err(ExofsError::PermissionDenied),
            Err(err) => Err(err),
        };
        self.release();
        r
    }

    #[cfg(test)]
    pub fn open_count(&self) -> u32 {
        self.acquire();
        let n = unsafe { &*self.inner.get() }.open_count();
        self.release();
        n
    }

    #[cfg(test)]
    pub fn check_readable(&self, fd: u32) -> ExofsResult<()> {
        let entry = self.get(fd)?;
        if !entry.can_read() {
            return Err(ExofsError::PermissionDenied);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn check_writable(&self, fd: u32) -> ExofsResult<()> {
        let entry = self.get(fd)?;
        if !entry.can_write() {
            return Err(ExofsError::PermissionDenied);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn reset_all(&self) {
        self.acquire();
        let inner = unsafe { &mut *self.inner.get() };
        inner.reset();
        self.release();
    }

    #[cfg(test)]
    #[inline]
    pub fn lock(&self) -> Result<&Self, ExofsError> {
        Ok(self)
    }

    /// The files that descriptors lead to, once for each descriptor.
    pub fn for_each_open(&self, mut look: impl FnMut(&BlobId)) {
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        unsafe { &*self.inner.get() }.all().for_each(|entry| look(&entry.blob_id));
        self.release();
    }

    pub fn open_count_for(&self, id: &BlobId) -> usize {
        self.count(id, |_| true)
    }

    pub fn is_open_to_write(&self, id: &BlobId) -> bool {
        self.count(id, ObjectFdEntry::can_write) != 0
    }

    pub fn readable_count_for(&self, id: &BlobId) -> usize {
        self.count(id, ObjectFdEntry::can_read)
    }

    fn count(&self, id: &BlobId, is_counted: impl Fn(&ObjectFdEntry) -> bool) -> usize {
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let count = unsafe { &*self.inner.get() }.of(id).filter(|entry| is_counted(entry)).count();
        self.release();
        count
    }

    #[cfg(test)]
    pub fn entry_for_blob(&self, id: &BlobId) -> Option<ObjectFdEntry> {
        self.acquire();
        // SAFETY: nothing else uses the table until `release`.
        let found = unsafe { &*self.inner.get() }.of(id).next().copied();
        self.release();
        found
    }
}

pub static OBJECT_TABLE: ObjectFdTable = ObjectFdTable::new_const();
