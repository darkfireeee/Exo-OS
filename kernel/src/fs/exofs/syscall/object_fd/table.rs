//! Synchronized ExoFS open-object FD table (`ObjectFdTable`, `OBJECT_TABLE`).
//!
//! Extracted from `exofs/syscall/object_fd/mod.rs` so `mod.rs` remains a pure wiring facade.

use crate::scheduler::sync::spinlock::{SpinLock, SpinLockGuard};

use super::entry::{current_owner_pid, owner_matches, ObjectFdEntry};
use super::flags as open_flags;
use super::table_inner::{ObjectFdTableInner, Users};
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::security::shares::Asker;

pub struct ObjectFdTable(SpinLock<ObjectFdTableInner>);

impl ObjectFdTable {
    pub const fn new_const() -> Self {
        Self(SpinLock::new(ObjectFdTableInner::new()))
    }

    /// If a fault of the kernel has stopped somebody in the middle of a change, the table is made whole first.
    #[inline(always)]
    fn table(&self) -> SpinLockGuard<'_, ObjectFdTableInner> {
        let mut table = self.0.lock();
        if self.0.was_cut() {
            table.put_in_order();
            self.0.is_sound_again();
        }
        table
    }

    pub fn open(
        &self,
        blob_id: BlobId,
        flags: u32,
        size: u64,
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
        self.table().open_slot(blob_id, flags, size, effective_owner, asker)
    }

    pub fn close(&self, fd: u32) -> bool {
        let owner = current_owner_pid();
        let mut table = self.table();
        match table.get_entry(fd) {
            Ok(entry) if owner_matches(entry, owner) => table.close_and_unlock(fd),
            _ => false,
        }
    }

    /// The file that was closed.
    pub fn close_for_cleanup(&self, fd: u32) -> Option<ObjectFdEntry> {
        let mut table = self.table();
        let entry = table.get_entry(fd).ok()?;
        table.close_and_unlock(fd).then_some(entry)
    }

    pub fn get(&self, fd: u32) -> ExofsResult<ObjectFdEntry> {
        let r = self.table().get_entry(fd);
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
        let entry = self.table().get_entry(fd);
        entry.ok().filter(|entry| owner != 0 && entry.owner_uid == owner)
    }

    /// Same, whoever has it: for the kernel, that has found this number among the files of a program.
    pub fn look_at(&self, fd: u32) -> Option<ObjectFdEntry> {
        let entry = self.table().get_entry(fd);
        entry.ok()
    }

    pub fn blob_id_of(&self, fd: u32) -> ExofsResult<BlobId> {
        self.get(fd).map(|e| e.blob_id)
    }

    pub fn set_cursor(&self, fd: u32, cursor: u64) -> ExofsResult<()> {
        self.get(fd)?;
        self.table().change(fd, |entry| entry.cursor = cursor)
    }

    /// Same, unless somebody has moved it meanwhile.
    pub fn move_cursor(&self, fd: u32, from: u64, to: u64) -> ExofsResult<()> {
        self.table().change(fd, |entry| {
            if entry.cursor == from {
                entry.cursor = to;
            }
        })
    }

    /// Keeps what the file looked like, until it is closed.
    pub fn set_was(&self, fd: u32, was: u16) -> ExofsResult<()> {
        self.table().change(fd, |entry| entry.was = Some(was))
    }

    pub fn set_flocked(&self, fd: u32) -> ExofsResult<()> {
        self.table().change(fd, |entry| entry.is_flocked = true)
    }

    /// What was opened is a folder.
    pub fn set_folder(&self, fd: u32) -> ExofsResult<()> {
        self.table().change(fd, |entry| entry.is_folder = true)
    }

    pub fn set_size(&self, fd: u32, size: u64) -> ExofsResult<()> {
        self.get(fd)?;
        self.table().change(fd, |entry| entry.size = size)
    }

    /// A number that the descriptors of the same opened file have in common: they share its cursor.
    pub fn place(&self, fd: u32) -> Option<usize> {
        self.table().canonical_slot_of_fd(fd).ok()
    }

    pub fn advance_cursor(&self, fd: u32, n: u64) -> ExofsResult<u64> {
        self.get(fd)?;
        let mut table = self.table();
        let index = table.canonical_slot_of_fd(fd)?;
        let entry = table.entry_mut(index);
        entry.advance_cursor(n);
        Ok(entry.cursor)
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
        let mut table = self.table();
        match table.get_entry(fd) {
            Ok(entry) if owner_matches(entry, owner) => table.dup_fd_with_owner(fd, target_owner.unwrap_or(entry.owner_uid), asker),
            Ok(_) => Err(ExofsError::PermissionDenied),
            Err(err) => Err(err),
        }
    }

    /// Another descriptor of the same open file, for another program than the one that has it: they shared it already before the
    /// kernel has changed.
    pub fn dup_for_another(&self, fd: u32, target_owner: u64) -> ExofsResult<u32> {
        let asker = Asker::of(target_owner as u32);
        self.table().dup_fd_with_owner(fd, target_owner, asker)
    }

    /// What a message has brought: whoever takes it pays for it.
    pub fn dup_transferred(&self, fd: u32, target_owner: u64) -> ExofsResult<u32> {
        let asker = Asker::of(target_owner as u32);
        let mut table = self.table();
        match table.get_entry(fd) {
            Ok(entry) if entry.owner_uid == 0 => table.dup_fd_with_owner(fd, target_owner, asker),
            Ok(_) => Err(ExofsError::PermissionDenied),
            Err(err) => Err(err),
        }
    }

    pub fn set_status_flags(&self, fd: u32, flags: u32) -> ExofsResult<u32> {
        let owner = current_owner_pid();
        let mut table = self.table();
        match table.get_entry(fd) {
            Ok(entry) if owner_matches(entry, owner) => table.set_status_flags(fd, flags),
            Ok(_) => Err(ExofsError::PermissionDenied),
            Err(err) => Err(err),
        }
    }

    #[cfg(test)]
    pub fn open_count(&self) -> u32 {
        self.table().open_count()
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
        self.table().reset();
    }

    #[cfg(test)]
    #[inline]
    pub fn lock(&self) -> Result<&Self, ExofsError> {
        Ok(self)
    }

    /// The files that descriptors lead to, once for each descriptor.
    pub fn for_each_open(&self, mut look: impl FnMut(&BlobId)) {
        self.table().all().for_each(|entry| look(&entry.blob_id));
    }

    pub fn open_count_for(&self, id: &BlobId) -> usize {
        self.users_of(id).all as usize
    }

    pub fn is_open_to_write(&self, id: &BlobId) -> bool {
        self.users_of(id).writers != 0
    }

    pub fn readable_count_for(&self, id: &BlobId) -> usize {
        self.users_of(id).readers as usize
    }

    fn users_of(&self, id: &BlobId) -> Users {
        self.table().users_of(id)
    }

    #[cfg(test)]
    pub fn entry_for_blob(&self, id: &BlobId) -> Option<ObjectFdEntry> {
        self.table().of(id).next().copied()
    }
}

pub static OBJECT_TABLE: ObjectFdTable = ObjectFdTable::new_const();
