//! Who has made a file, who has read it, and what each change does to it.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::scheduler::sync::spinlock::SpinLock;
use crate::syscall::fs_bridge::{file_ops, removable};
use super::super::{files, on_disk, shape::{self, Shape}};
use super::held::{HELD, SOME_ARE_HELD};
use super::story::{Did, Story, is_kept, story_of};

#[derive(Clone, Copy)]
pub(super) struct InHand {
    pub(super) blob: BlobId,
    /// What it looked like.
    was: Shape,
    /// Closed or not, the program changes it through its memory.
    is_mapped: bool,
    /// It is spoiled, and was counted.
    is_told: bool,
    /// Nothing was left of it the last time.
    was_empty: bool,
}

pub(super) static CHANGED: SpinLock<Vec<Arc<Story>>> = SpinLock::new(Vec::new());

// ── Who has made which file ──────────────────────────────────────────────────

/// A few thousand files made lately, and by which story. A place taken by another file only makes the first one count as
/// one of somebody else.
static MADE: [AtomicU64; 4096] = [const { AtomicU64::new(0) }; 4096];
/// The same for those that a story has read.
static READ: [AtomicU64; 4096] = [const { AtomicU64::new(0) }; 4096];

static KEY: spin::Once<[u8; 32]> = spin::Once::new();

/// What [`secret_of`] depends on, if it was asked: for the next kernel.
pub fn key() -> Option<[u8; 32]> {
    KEY.get().copied()
}

/// A number that no program can choose for its files.
pub fn secret_of(blob: &BlobId) -> u64 {
    let key = KEY.call_once(|| {
        // Programs that the kernel before this one has left have such numbers.
        crate::exophoenix::spare::former_secret().unwrap_or_else(|| {
            let mut key = [0; 32];
            crate::security::rng_fill(&mut key);
            key
        })
    });
    let hash = blake3::keyed_hash(key, &blob.0);
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap_or_default())
}

pub(super) fn note_made(secret: u64, story: &Story) {
    MADE[secret as usize % MADE.len()].store((secret & !0xFFF) ^ story.id << 1 | 1, Ordering::Relaxed);
}

/// The file is gone. Another one may get its number: it is not theirs because of this one.
fn forget_who_made(secret: u64, story: &Story) {
    let (place, mark) = (&MADE[secret as usize % MADE.len()], (secret & !0xFFF) ^ story.id << 1 | 1);
    // Another file may have the place.
    let _was_there = place.compare_exchange(mark, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok();
}

pub(super) fn was_made_by(secret: u64, story: &Story) -> bool {
    MADE[secret as usize % MADE.len()].load(Ordering::Relaxed) == (secret & !0xFFF) ^ story.id << 1 | 1
}

fn was_read_by(secret: u64, story: &Story) -> bool {
    READ[secret as usize % READ.len()].load(Ordering::Relaxed) == (secret & !0xFFF) ^ story.id << 1 | 1
}

pub(in super::super) fn size_of_file(blob: &BlobId) -> Option<usize> {
    if removable::is_on_a_stick(blob) { removable::size_of_watched(blob) } else { file_ops::blob_len(blob).ok() }
}

pub(in super::super) fn read_file(blob: &BlobId, at: usize, count: usize) -> Option<Vec<u8>> {
    if removable::is_on_a_stick(blob) { removable::read_watched(blob, at, count) } else { file_ops::read_with_memory(blob, at, count).ok() }
}

/// `None`: it is not worth reading a large file from the disk for this.
fn look_at(blob: &BlobId, secret: u64) -> Option<Shape> {
    const LARGE: usize = 4 << 20;
    let size = size_of_file(blob)?;
    if size == 0 {
        return Some(Shape::NOTHING);
    }
    if size > LARGE && !removable::is_on_a_stick(blob) && !crate::fs::exofs::cache::BLOB_CACHE.contains(blob) {
        return None;
    }
    let read = |at: usize, count: usize| read_file(blob, at, count);
    let [second, third] = shape::places(size, secret);
    let [first, second, third] = [read(0, shape::PIECE)?, read(second, shape::PIECE)?, read(third, shape::PIECE)?];
    Some(Shape::of([&first, &second, &third], &read(size.saturating_sub(shape::END), shape::END)?))
}

// ── What the calls tell ──────────────────────────────────────────────────────

/// A program is about to open `path` (normalized, without symbolic links), before anything changes. `existing`: the file that
/// is there. The answer goes with the open file, until it is closed.
pub fn opening(path: &[u8], existing: Option<&BlobId>, reads: bool, writes: bool, pid: u32) -> Option<Shape> {
    if writes {
        written_after_an_attack(path, pid);
        if let Some(blob) = existing.filter(|_| is_looked_at(path, pid)) {
            files::written(path, blob, pid);
        }
    }
    let story = story_of(pid)?;
    let secret = existing.map(secret_of);
    // Its own files are not counted, but one of them may be where the content of others goes, unreadable.
    if let (Some(blob), Some(secret), true) = (existing, secret, writes) {
        if was_made_by(secret, &story) {
            return look_at(blob, secret).filter(|now| !now.is_noise()).map(|_| Shape::NOTHING);
        }
    }
    // A file of somebody else is theirs wherever it was taken to.
    if !is_kept(path) && (!writes || existing.is_none()) {
        return existing.is_none().then_some(Shape::NOTHING);
    }
    note_folder(&story, path);
    let Some(blob) = existing else {
        story.add(Did::Make, 1);
        return Some(Shape::NOTHING);
    };
    if reads {
        story.add(Did::Read, 1);
        story.add(Did::ReadBytes, size_of_file(blob).unwrap_or(0) as u64);
        if let Some(secret) = secret {
            READ[secret as usize % READ.len()].store((secret & !0xFFF) ^ story.id << 1 | 1, Ordering::Relaxed);
        }
    }
    let secret = secret.filter(|_| writes)?;
    story.add(Did::Change, 1);
    let was = look_at(blob, secret)?;
    if was != Shape::NOTHING && !story.is_allowed.load(Ordering::Relaxed) {
        story.kept.keep(path, blob, true);
    }
    take_in_hand(&story, *blob, was, false);
    Some(was)
}

/// Whether `exo_shield` looks at what `pid` writes there: a command of a person, or what a person works with. The servers write
/// what everybody sends them, their journal first: nobody closes it by writing a known attack in it.
fn is_looked_at(path: &[u8], pid: u32) -> bool {
    use crate::security::ipc_policy::{service_class_of, ServiceClass};
    is_kept(path) && (story_of(pid).is_some() || matches!(service_class_of(crate::process::core::pid::Pid(pid)), ServiceClass::Exosh | ServiceClass::ExoCompositor))
}

fn note_folder(story: &Story, path: &[u8]) {
    let end = path.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
    let hash = path[..end].iter().fold(0xCBF2_9CE4_8422_2325u64, |hash, &byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3));
    story.folders.fetch_or(1 << (hash >> 58), Ordering::Relaxed);
}

/// A person goes on with a file that a command, that is held, has spoiled: what they write now is not lost when the file of
/// before comes back.
fn written_after_an_attack(path: &[u8], pid: u32) {
    if !SOME_ARE_HELD.load(Ordering::Acquire) {
        return;
    }
    let own = story_of(pid);
    let others = HELD.lock();
    for story in others.iter().filter(|story| own.as_ref().is_none_or(|own| !Arc::ptr_eq(own, story))) {
        if story.kept.is_written_by_another(path) {
            on_disk::there_is_something_to_save();
        }
    }
}

/// A new file has its number.
pub fn made(path: &[u8], blob: &BlobId, pid: u32) {
    if is_looked_at(path, pid) {
        files::written(path, blob, pid);
    }
    if let Some(story) = story_of(pid) {
        note_made(secret_of(blob), &story);
        if is_kept(path) {
            story.kept.has_put(path, blob);
        }
    }
}

/// A file that could be changed is closed. `was`: what `opening` has answered.
pub fn closed(blob: &BlobId, was: Shape, pid: u32) {
    // Whoever it was: somebody may write in a file without having any story.
    files::closed(blob);
    if let Some(story) = story_of(pid) {
        // By another number, or by one of its children: a file is only done with when nobody can write in it.
        let is_open = if removable::is_on_a_stick(blob) { removable::is_open(blob) } else { OBJECT_TABLE.is_open_to_write(blob) };
        let (was_told, is_free) = {
            let mut in_hand = story.in_hand.lock();
            // One that is not there has left its place to another one.
            in_hand.iter().position(|file| file.blob == *blob).map_or((false, !is_open), |place| {
                let file = &in_hand[place];
                let (was_told, is_free) = (file.is_told, !is_open && !file.is_mapped);
                if is_free {
                    in_hand.swap_remove(place);
                }
                (was_told, is_free)
            })
        };
        // The last one to close it says what has become of it.
        if is_free && !was_told && !compare(&story, blob, was) {
            story.kept.is_well(blob);
        }
    }
}

/// A program maps a file in its memory, and may change it without any call. `was`: what it looked like.
pub fn mapped(blob: BlobId, was: Shape, pid: u32) {
    if let Some(story) = story_of(pid) {
        take_in_hand(&story, blob, was, true);
    }
}

pub fn unmapped(pid: u32) {
    if let Some(story) = story_of(pid).filter(|story| story.in_hand.lock().iter().any(|file| file.is_mapped)) {
        look_at_those_in_hand(&story, usize::MAX);
    }
}

/// The content of `old` goes on under another number: the file of a program that runs never changes.
pub fn has_moved(old: &BlobId, new: BlobId, pid: u32) {
    if let Some(story) = story_of(pid) {
        story.in_hand.lock().iter_mut().filter(|file| file.blob == *old).for_each(|file| file.blob = new);
        story.kept.has_moved(old, &new);
    }
}

fn take_in_hand(story: &Arc<Story>, blob: BlobId, was: Shape, is_mapped: bool) {
    /// Nearly every program has fewer, and costs nothing more.
    const FEW: usize = 6;
    const MOST: usize = 512;
    /// Each file that is opened pays for a few of the others.
    const AT_ONCE: usize = 8;
    if story.in_hand.lock().len() >= FEW {
        // One that never closes anything would never be looked at.
        look_at_those_in_hand(story, AT_ONCE);
    }
    let mut in_hand = story.in_hand.lock();
    if let Some(known) = in_hand.iter_mut().find(|file| file.blob == blob) {
        known.is_mapped |= is_mapped;
        return;
    }
    if in_hand.len() >= MOST {
        in_hand.remove(0);
    }
    if in_hand.try_reserve(1).is_ok() {
        in_hand.push(InHand { blob, was, is_mapped, is_told: false, was_empty: false });
        story.has_some_in_hand.store(true, Ordering::Release);
    }
}

/// Looks at `most` of the files that a program has open, each one in its turn.
pub(super) fn look_at_those_in_hand(story: &Arc<Story>, most: usize) {
    if !story.has_some_in_hand.load(Ordering::Acquire) {
        return;
    }
    // Reading a file may take long: nothing is held meanwhile.
    let files: Vec<InHand> = {
        let in_hand = story.in_hand.lock();
        let count = in_hand.len().min(most);
        let first = story.turn.fetch_add(count, Ordering::Relaxed);
        // The server of the sticks may be slow, or gone: `exo_shield` does not wait for it.
        let is_near = |file: &InHand| most != usize::MAX || !removable::is_on_a_stick(&file.blob);
        (0..count).map(|i| in_hand[(first + i) % in_hand.len()]).filter(|file| !file.is_told && is_near(file)).collect()
    };
    for file in files {
        let Some(now) = look_at(&file.blob, secret_of(&file.blob)) else { continue };
        let happened = what_happened(file.was, now).filter(|_| file.was != Shape::NOTHING);
        // Emptied, it may be about to be written: only one that stays so between two looks of the server.
        let is_only_empty = happened == Some(Did::Erase) && now == Shape::NOTHING && (most != usize::MAX || !file.was_empty);
        let is_told = happened.is_some() && !is_only_empty;
        let mut in_hand = story.in_hand.lock();
        let Some(known) = in_hand.iter_mut().find(|known| known.blob == file.blob && !known.is_told) else { continue };
        known.was_empty |= is_only_empty && most == usize::MAX;
        known.is_told = is_told;
        drop(in_hand);
        if let Some(what) = happened.filter(|_| is_told) {
            story.kept.is_lost(&file.blob);
            story.add(what, 1);
        }
    }
    story.has_some_in_hand.store(!story.in_hand.lock().is_empty(), Ordering::Release);
}

/// Whether a person has lost it.
fn compare(story: &Arc<Story>, blob: &BlobId, was: Shape) -> bool {
    let Some(now) = look_at(blob, secret_of(blob)) else { return false };
    let what = what_happened(was, now).or_else(|| was.is_broken_by(now).then_some(Did::Spoil));
    let Some(what) = what else { return false };
    // Told after that: what is told may be held at once.
    story.kept.is_lost(blob);
    story.add(what, 1);
    what != Did::MakeNoise
}

fn what_happened(was: Shape, now: Shape) -> Option<Did> {
    if was == Shape::NOTHING {
        now.is_noise().then_some(Did::MakeNoise)
    } else if was.is_spoiled_by(now) {
        Some(Did::Spoil)
    } else if was.is_converted_to(now) {
        Some(Did::Convert)
    } else {
        was.is_erased_by(now).then_some(Did::Erase)
    }
}

/// `path` loses its file.
pub fn removing(path: &[u8], blob: &BlobId, pid: u32) {
    files::removed(blob);
    let Some(story) = story_of(pid).filter(|_| is_kept(path)) else { return };
    note_folder(&story, path);
    let secret = secret_of(blob);
    if was_made_by(secret, &story) {
        return forget_who_made(secret, &story);
    }
    if !story.is_allowed.load(Ordering::Relaxed) {
        // Whoever has read it first may have taken its content away. Whoever empties a folder has not.
        story.kept.keep(path, blob, was_read_by(secret, &story));
        story.kept.is_lost(blob);
    }
    story.add(Did::Remove, 1);
}

/// On a stick, a file is known by its name.
pub fn has_another_name(old: &BlobId, new: &BlobId, pid: u32) {
    let Some(story) = story_of(pid) else { return };
    let was_theirs = was_made_by(secret_of(old), &story);
    forget_who_made(secret_of(old), &story);
    forget_who_made(secret_of(new), &story);
    if was_theirs {
        note_made(secret_of(new), &story);
    }
    has_moved(old, *new, pid);
}

/// A file changes its name, and takes the place of `replaced`.
pub fn renaming(old_path: &[u8], path: &[u8], blob: &BlobId, replaced: Option<&BlobId>, pid: u32) {
    written_after_an_attack(path, pid);
    let Some(story) = story_of(pid) else { return };
    if !is_kept(path) {
        // Where nobody looks after it any more: it is as good as removed.
        return removing(old_path, blob, pid);
    }
    note_folder(&story, path);
    let is_theirs = was_made_by(secret_of(blob), &story);
    if !is_theirs {
        story.add(Did::Rename, 1);
    }
    // How careful programs save a file. Those that are not careful with the files of others do it too.
    if let Some(old) = replaced.filter(|old| !was_made_by(secret_of(old), &story)) {
        story.add(Did::Change, 1);
        if let Some(was) = look_at(old, secret_of(old)).filter(|&was| was != Shape::NOTHING) {
            if !story.is_allowed.load(Ordering::Relaxed) {
                story.kept.keep(path, old, true);
            }
            if compare(&story, blob, was) {
                story.kept.is_lost(old);
            } else {
                story.kept.is_well(old);
            }
        }
    }
    if is_theirs {
        story.kept.has_put(path, blob);
    }
}
