//! # fs/exofs/syscall/object_fd/table_inner.rs — Internal descriptor table data
//!
//! Flat array of slots and elementary operations without dynamic allocation.
//! Compliant with RECUR-01 (`while` loops only) and ARITH-02 (`saturating_*`/`wrapping_*`).

use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use super::entry::{ObjectFdEntry, FD_MAX, FD_RESERVED, MAX_FDS};
use super::flags as open_flags;
use crate::fs::exofs::posix_bridge::fcntl_lock::{lock_object, FLOCK_TABLE};
use core::sync::atomic::{AtomicU64, Ordering};

static NEXT_DESCRIPTION: AtomicU64 = AtomicU64::new(1);

pub struct ObjectFdTableInner {
    /// Flat array of slots (replaces BTreeMap).
    pub slots: [ObjectFdEntry; MAX_FDS],
    /// Number of open fds.
    pub open_count: u32,
    /// No open fd from this slot on. The table is filled from its start: searches read a few slots, not all of them.
    end: usize,
}

impl ObjectFdTableInner {
    pub const fn new() -> Self {
        Self {
            slots: [const { ObjectFdEntry::empty() }; MAX_FDS],
            open_count: 0,
            end: 0,
        }
    }

    /// All the slots that may be open.
    pub fn used(&self) -> &[ObjectFdEntry] {
        &self.slots[..self.end]
    }

    fn fill(&mut self, idx: usize, entry: ObjectFdEntry) {
        self.slots[idx] = entry;
        self.end = self.end.max(idx + 1);
    }

    fn empty(&mut self, idx: usize) {
        self.slots[idx] = ObjectFdEntry::empty();
        while self.end > 0 && self.slots[self.end - 1].is_free() {
            self.end -= 1;
        }
    }

    #[cfg(test)]
    pub fn reset(&mut self) {
        self.slots.fill(ObjectFdEntry::empty());
        self.open_count = 0;
        self.end = 0;
    }

    /// Finds a free slot (RECUR-01: while).
    pub fn find_free_slot(&self) -> Option<usize> {
        let mut i = 0usize;
        while i < MAX_FDS {
            if self.slots[i].is_free() {
                return Some(i);
            }
            i = i.wrapping_add(1);
        }
        None
    }

    /// Finds a free slot starting from a minimum fd.
    pub fn find_free_slot_from(&self, min_fd: u32) -> Option<usize> {
        let start_fd = min_fd.max(FD_RESERVED);
        let mut idx = (start_fd - FD_RESERVED) as usize;
        while idx < MAX_FDS {
            if self.slots[idx].is_free() {
                return Some(idx);
            }
            idx = idx.wrapping_add(1);
        }
        None
    }

    /// Finds the slot corresponding to an fd (RECUR-01: while).
    pub fn slot_of_fd(&self, fd: u32) -> Option<usize> {
        if fd < FD_RESERVED || fd > FD_MAX {
            return None;
        }
        let idx = (fd - FD_RESERVED) as usize;
        if idx < MAX_FDS && !self.slots[idx].is_free() {
            Some(idx)
        } else {
            None
        }
    }

    pub fn canonical_slot_of_index(&self, idx: usize) -> ExofsResult<usize> {
        let entry = self.slots[idx];
        if entry.is_free() {
            return Err(ExofsError::ObjectNotFound);
        }
        if entry.is_canonical() {
            return Ok(idx);
        }
        self.slot_of_fd(entry.shared_fd)
            .ok_or(ExofsError::ObjectNotFound)
    }

    pub fn canonical_slot_of_fd(&self, fd: u32) -> ExofsResult<usize> {
        let idx = self.slot_of_fd(fd).ok_or(ExofsError::ObjectNotFound)?;
        self.canonical_slot_of_index(idx)
    }

    /// Opens a new fd->BlobId mapping.
    pub fn open_slot(
        &mut self,
        blob_id: BlobId,
        flags: u32,
        size: u64,
        epoch_id: u64,
        owner_uid: u64,
        _next_fd: u32,
    ) -> ExofsResult<u32> {
        let idx = self.find_free_slot().ok_or(ExofsError::NoSpace)?;
        let fd = FD_RESERVED.saturating_add(idx as u32);
        let entry = ObjectFdEntry {
            fd,
            shared_fd: fd,
            blob_id,
            flags,
            cursor: 0,
            size,
            ref_count: 1,
            epoch_id,
            owner_uid,
            was: None,
            is_folder: false,
            description: NEXT_DESCRIPTION.fetch_add(1, Ordering::Relaxed),
            is_flocked: false,
        };
        self.fill(idx, entry);
        self.open_count = self.open_count.saturating_add(1);
        Ok(fd)
    }

    /// Closes an fd (returns true if found and closed).
    pub fn close_slot(&mut self, fd: u32) -> bool {
        let idx = match self.slot_of_fd(fd) {
            Some(idx) => idx,
            None => return false,
        };

        if !self.slots[idx].is_canonical() {
            if let Some(canon_idx) = self.slot_of_fd(self.slots[idx].shared_fd) {
                let rc = self.slots[canon_idx].ref_count;
                self.slots[canon_idx].ref_count = rc.saturating_sub(1);
            }
            self.empty(idx);
            self.open_count = self.open_count.saturating_sub(1);
            return true;
        }

        let rc = self.slots[idx].ref_count;
        if rc <= 1 {
            self.empty(idx);
            self.open_count = self.open_count.saturating_sub(1);
            return true;
        }

        let mut promote_idx = None;
        let mut i = 0usize;
        while i < self.end {
            if i != idx && !self.slots[i].is_free() && self.slots[i].shared_fd == fd {
                promote_idx = Some(i);
                break;
            }
            i = i.wrapping_add(1);
        }

        if let Some(new_idx) = promote_idx {
            let old_entry = self.slots[idx];
            let new_fd = self.slots[new_idx].fd;
            let new_owner = self.slots[new_idx].owner_uid;
            let mut replacement = old_entry;
            replacement.fd = new_fd;
            replacement.shared_fd = new_fd;
            replacement.ref_count = rc.saturating_sub(1);
            replacement.owner_uid = new_owner;
            self.slots[new_idx] = replacement;

            let mut j = 0usize;
            while j < self.end {
                if j != idx
                    && j != new_idx
                    && !self.slots[j].is_free()
                    && self.slots[j].shared_fd == fd
                {
                    self.slots[j].shared_fd = new_fd;
                }
                j = j.wrapping_add(1);
            }

            self.empty(idx);
            self.open_count = self.open_count.saturating_sub(1);
            return true;
        }

        self.slots[idx].ref_count = rc.saturating_sub(1);
        true
    }

    /// Reads an fd entry (cloned).
    pub fn get_entry(&self, fd: u32) -> ExofsResult<ObjectFdEntry> {
        let idx = self.slot_of_fd(fd).ok_or(ExofsError::ObjectNotFound)?;
        let canon_idx = self.canonical_slot_of_index(idx)?;
        let mut entry = self.slots[canon_idx];
        entry.fd = fd;
        entry.owner_uid = self.slots[idx].owner_uid;
        Ok(entry)
    }

    /// Updates the cursor of an fd.
    pub fn set_cursor(&mut self, fd: u32, cursor: u64) -> ExofsResult<()> {
        let idx = self.canonical_slot_of_fd(fd)?;
        self.slots[idx].cursor = cursor;
        Ok(())
    }

    pub fn set_was(&mut self, fd: u32, was: u16) -> ExofsResult<()> {
        let idx = self.canonical_slot_of_fd(fd)?;
        self.slots[idx].was = Some(was);
        Ok(())
    }

    pub fn set_flocked(&mut self, fd: u32) -> ExofsResult<()> {
        let idx = self.canonical_slot_of_fd(fd)?;
        self.slots[idx].is_flocked = true;
        Ok(())
    }

    /// Closes `fd`. The locks of `flock` go with the last descriptor of their open file.
    pub fn close_and_unlock(&mut self, fd: u32) -> bool {
        let entry = self.get_entry(fd);
        if !self.close_slot(fd) {
            return false;
        }
        if let Ok(gone) = entry {
            if gone.is_flocked && !self.slots[..self.end].iter().any(|slot| !slot.is_free() && slot.description == gone.description) {
                FLOCK_TABLE.release_holder(lock_object(&gone.blob_id), gone.description);
            }
        }
        true
    }

    pub fn set_folder(&mut self, fd: u32) -> ExofsResult<()> {
        let idx = self.canonical_slot_of_fd(fd)?;
        self.slots[idx].is_folder = true;
        Ok(())
    }

    /// Updates the known size of an fd.
    pub fn set_size(&mut self, fd: u32, size: u64) -> ExofsResult<()> {
        let idx = self.canonical_slot_of_fd(fd)?;
        self.slots[idx].size = size;
        Ok(())
    }

    /// Updates the status flags of a canonical fd.
    pub fn set_status_flags(&mut self, fd: u32, flags: u32) -> ExofsResult<u32> {
        let idx = self.canonical_slot_of_fd(fd)?;
        let access_mode = self.slots[idx].flags & 0x0003;
        let mutable_mask = open_flags::O_APPEND | open_flags::O_NONBLOCK;
        let retained = self.slots[idx].flags & !(mutable_mask | 0x0003);
        let updated = retained | access_mode | (flags & mutable_mask);
        self.slots[idx].flags = updated;
        Ok(updated)
    }

    /// Duplicates an fd (new descriptor sharing the same state).
    pub fn dup_fd(&mut self, fd: u32) -> ExofsResult<u32> {
        let idx = self.slot_of_fd(fd).ok_or(ExofsError::ObjectNotFound)?;
        let slot_owner = self.slots[idx].owner_uid;
        self.dup_fd_with_owner(fd, slot_owner)
    }

    /// Duplicates an fd while explicitly assigning `owner_uid` to the new slot.
    pub fn dup_fd_with_owner(&mut self, fd: u32, owner_uid: u64) -> ExofsResult<u32> {
        let canon_idx = self.canonical_slot_of_fd(fd)?;
        let new_idx = self.find_free_slot().ok_or(ExofsError::NoSpace)?;
        let new_fd = FD_RESERVED.saturating_add(new_idx as u32);

        let mut duplicate = self.slots[canon_idx];
        duplicate.fd = new_fd;
        duplicate.shared_fd = self.slots[canon_idx].fd;
        duplicate.ref_count = 0;
        duplicate.owner_uid = owner_uid;
        self.fill(new_idx, duplicate);
        self.slots[canon_idx].ref_count = self.slots[canon_idx].ref_count.saturating_add(1);
        self.open_count = self.open_count.saturating_add(1);
        Ok(new_fd)
    }

    /// Duplicates an fd into a specific descriptor number.
    pub fn dup2_fd(&mut self, oldfd: u32, newfd: u32) -> ExofsResult<u32> {
        if newfd < FD_RESERVED || newfd > FD_MAX {
            return Err(ExofsError::InvalidArgument);
        }
        if oldfd == newfd {
            self.canonical_slot_of_fd(oldfd)?;
            return Ok(newfd);
        }

        let old_idx = self.slot_of_fd(oldfd).ok_or(ExofsError::ObjectNotFound)?;
        let slot_owner = self.slots[old_idx].owner_uid;
        let canon_idx = self.canonical_slot_of_index(old_idx)?;
        if let Some(existing_idx) = self.slot_of_fd(newfd) {
            let existing_canon = self.canonical_slot_of_index(existing_idx)?;
            if existing_canon == canon_idx {
                return Ok(newfd);
            }
            let _ = self.close_slot(newfd);
        }

        let new_idx = (newfd - FD_RESERVED) as usize;
        if !self.slots[new_idx].is_free() {
            return Err(ExofsError::NoSpace);
        }

        let mut duplicate = self.slots[canon_idx];
        duplicate.fd = newfd;
        duplicate.shared_fd = self.slots[canon_idx].fd;
        duplicate.ref_count = 0;
        duplicate.owner_uid = slot_owner;
        self.fill(new_idx, duplicate);
        self.slots[canon_idx].ref_count = self.slots[canon_idx].ref_count.saturating_add(1);
        self.open_count = self.open_count.saturating_add(1);
        Ok(newfd)
    }

    /// Duplicates an fd choosing the first descriptor number >= `min_fd`.
    pub fn dup_from_fd(&mut self, fd: u32, min_fd: u32) -> ExofsResult<u32> {
        let slot = self
            .find_free_slot_from(min_fd)
            .ok_or(ExofsError::NoSpace)?;
        self.dup2_fd(fd, FD_RESERVED.saturating_add(slot as u32))
    }

    /// Returns the number of open fds.
    #[cfg(test)]
    #[inline]
    pub fn open_count(&self) -> u32 {
        self.open_count
    }
}
