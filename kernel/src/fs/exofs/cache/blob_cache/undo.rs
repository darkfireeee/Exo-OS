//! What takes back a change of names that a fault of the kernel has cut.
//!
//! A rename changes two folders, and what is told of two files. The lock of the cache keeps the others away meanwhile, but not
//! a fault: half of the change would stay, a name in no folder at all, or a list that nobody can read any more. What is about to
//! be written over is noted here first. Whoever takes the lock next puts it back ([`BlobCache::lock`]).

use core::sync::atomic::{compiler_fence, AtomicU64, Ordering};

use super::cache::{BlobCache, BlobCacheInner};
use super::folder::NameChange;
use crate::fs::exofs::core::{BlobId, ExofsResult, ObjectId};
use crate::fs::exofs::path::path_index::{COUNT_AT, KIND_AT, OBJECT_AT};
use crate::fs::exofs::syscall::attributes;

/// Folders that one step changes.
const FOLDERS: usize = 2;

/// How many names each content wins or loses in one step.
#[derive(Clone, Copy, Default)]
pub(super) struct Counts([(BlobId, i32); 4 * NameChange::MOST]);

impl Counts {
    pub fn add(&mut self, object: ObjectId, names: i32) {
        let blob = BlobId(object.0);
        // Two folders, and two contents for each change: there is always a place.
        if let Some(place) = self.0.iter_mut().find(|(known, count)| *known == blob || *count == 0) {
            *place = (blob, if place.0 == blob { place.1 + names } else { names });
        }
    }

    pub fn tell(&self) -> ExofsResult<()> {
        for &(blob, names) in &self.0 {
            for _ in 0..names.unsigned_abs() {
                step()?;
                if names > 0 { attributes::name_given(blob) } else { attributes::name_taken(blob) }
            }
        }
        Ok(())
    }
}

/// The thread whose last change of names was taken back, 0 for none.
static UNDONE_FOR: AtomicU64 = AtomicU64::new(0);

fn this_thread() -> u64 {
    // SAFETY: the current thread is alive.
    unsafe { crate::scheduler::core::switch::current_thread_raw().as_ref() }.map_or(0, |thread| thread.tid)
}

/// Whether the change of names that this thread was making is taken back. `Some(false)`: it is there, all of it. `None`: it could
/// not be taken back yet.
///
/// Asked for one that has begun it (`progress::changing`), and that a fault of the kernel has stopped for good.
pub fn was_undone_for(thread: u64) -> Option<bool> {
    let cache = &super::cache::BLOB_CACHE;
    cache.count_again();
    (!cache.was_cut()).then(|| UNDONE_FOR.load(Ordering::Relaxed) == thread)
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Stage {
    #[default]
    Nothing,
    Folders,
    /// Their names are counted in the records of the files.
    Records,
}

/// A name that is there, and that the change writes over.
#[derive(Clone, Copy)]
struct Former {
    folder: BlobId,
    at: usize,
    object: ObjectId,
    kind: u8,
}

#[derive(Default)]
pub(super) struct Undo {
    stage: Stage,
    /// The thread that makes the change.
    who: u64,
    /// Each folder, the size of its list and how many names it has.
    folders: [Option<(BlobId, usize, u32)>; FOLDERS],
    names: [Option<Former>; FOLDERS * NameChange::MOST],
    counts: Counts,
}

impl Undo {
    pub const fn new() -> Self {
        Self { stage: Stage::Nothing, who: 0, folders: [None; FOLDERS], names: [None; FOLDERS * NameChange::MOST], counts: Counts([(BlobId::ZERO, 0); 4 * NameChange::MOST]) }
    }

    /// False if there is no place left.
    #[must_use]
    pub fn note_folder(&mut self, folder: BlobId, len: usize, names: usize) -> bool {
        let place = self.folders.iter_mut().find(|place| place.is_none());
        place.map(|place| *place = Some((folder, len, names as u32))).is_some()
    }

    #[must_use]
    pub fn note_name(&mut self, folder: BlobId, at: usize, object: ObjectId, kind: u8) -> bool {
        let place = self.names.iter_mut().find(|place| place.is_none());
        place.map(|place| *place = Some(Former { folder, at, object, kind })).is_some()
    }

    fn enter(&mut self, stage: Stage) {
        // A fault may come between any two instructions: what is noted is there before it counts, and before anything changes.
        compiler_fence(Ordering::SeqCst);
        self.stage = stage;
        compiler_fence(Ordering::SeqCst);
    }

    /// The folders change from here on.
    pub fn begin(&mut self) {
        self.who = this_thread();
        UNDONE_FOR.store(0, Ordering::Relaxed);
        self.enter(Stage::Folders);
    }

    /// The records of the files change from here on.
    pub fn count(&mut self, counts: Counts) {
        self.counts = counts;
        self.enter(Stage::Records);
    }

    /// All is done.
    pub fn end(&mut self) {
        self.enter(Stage::Nothing);
    }
}

impl BlobCacheInner {
    /// Puts back what a change that was cut has written over. It may be cut as well, and done again.
    pub(super) fn take_back_names(&mut self) -> ExofsResult<()> {
        if self.undo.stage == Stage::Nothing {
            return Ok(());
        }
        for (folder, len, names) in self.undo.folders.iter().flatten() {
            let Some(list) = self.map.get_mut(folder) else { continue };
            list.cut_to(*len)?;
            list.put(COUNT_AT, &names.to_le_bytes())?;
        }
        for Former { folder, at, object, kind } in self.undo.names.iter().flatten() {
            let Some(list) = self.map.get_mut(folder) else { continue };
            list.put(at + OBJECT_AT, &object.0)?;
            list.put(at + KIND_AT, &[*kind])?;
        }
        if self.undo.stage == Stage::Records {
            // Some of them were told. They will be looked for.
            self.undo.counts.0.iter().filter(|(_, names)| *names != 0).for_each(|(blob, _)| attributes::nobody_knows_names(*blob));
        }
        UNDONE_FOR.store(self.undo.who, Ordering::Relaxed);
        self.undo.end();
        Ok(())
    }
}

impl BlobCache {
    /// Changes names in one or two folders in a single step, or nothing. Taking a name that is not there is an error.
    /// How many names the contents have changes in this step as well: a save sees all of it, or nothing.
    pub fn change_names(&self, changes: &[(BlobId, &[NameChange])]) -> ExofsResult<()> {
        let mut inner = self.lock();
        inner.make_room(4 * changes.len() as u64, self.max_bytes())?;
        let mut undo = Undo::new();
        for (folder, changes) in changes {
            inner.change(folder, |list| list.prepare_names(folder, changes, &mut undo))?;
        }
        inner.undo = undo;
        let changed = inner.make_changes(changes);
        if changed.is_err() {
            self.make_whole(&mut inner);
            return changed;
        }
        for (folder, _) in changes {
            inner.change(folder, |list| {
                list.forget_the_gone();
                Ok(())
            })?;
        }
        Ok(())
    }
}

impl BlobCacheInner {
    fn make_changes(&mut self, changes: &[(BlobId, &[NameChange])]) -> ExofsResult<()> {
        let mut counts = Counts::default();
        self.undo.begin();
        crate::syscall::progress::changing();
        for (folder, changes) in changes {
            self.change(folder, |list| list.change_names(changes, &mut counts))?;
        }
        self.undo.count(counts);
        counts.tell()?;
        self.undo.end();
        crate::syscall::progress::done();
        Ok(())
    }
}

/// Where the tests stop a change in its middle.
#[cfg(not(test))]
#[inline(always)]
pub(super) fn step() -> ExofsResult<()> {
    Ok(())
}

#[cfg(test)]
std::thread_local!(pub(super) static STEPS_LEFT: core::cell::Cell<u32> = const { core::cell::Cell::new(u32::MAX) });

#[cfg(test)]
pub(super) fn step() -> ExofsResult<()> {
    let left = STEPS_LEFT.get();
    STEPS_LEFT.set(if left == 0 { u32::MAX } else { left - 1 });
    if left == 0 { Err(crate::fs::exofs::core::ExofsError::InternalError) } else { Ok(()) }
}
