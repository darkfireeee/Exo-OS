//! One command and all that it has started: what is counted, and who waits.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};

use crate::security::capability::files::then;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::process::core::{pcb::ProcessControlBlock, pid::Pid, registry::PROCESS_REGISTRY};
use crate::scheduler::sync::spinlock::SpinLock;
use crate::security::zero_trust::{process_state, restriction_flags::AWAITS_A_LOOK};
use crate::syscall::fs_bridge::{file_ops, removable};
use super::{before::{Before, Given, Kept}, files, on_disk, shape::{self, Shape}};

/// What is counted. The order is that of `exo_shield`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Did {
    /// Programs started.
    Start = 0,
    /// Files opened to be read, and how large they are.
    Read = 1,
    ReadBytes = 2,
    /// New files.
    Make = 3,
    /// Files of somebody else opened to be changed, or replaced.
    Change = 4,
    /// Files of somebody else that made sense, and do not any more.
    Spoil = 5,
    /// Files of somebody else that have another format now.
    Convert = 6,
    /// New files full of noise.
    MakeNoise = 7,
    /// Files of somebody else removed.
    Remove = 8,
    Rename = 9,
    /// Bytes given to the network.
    Send = 10,
    Connect = 11,
    /// Files of somebody else that are empty now, or full of zeros.
    Erase = 12,
}

pub const COUNTERS: usize = 13;
const NAME: usize = crate::process::core::pcb::PROCESS_NAME_LEN;

/// One command and all that it has started.
pub struct Story {
    /// The first process.
    pub pid: u32,
    /// Of the first program: the process may be gone when somebody asks.
    name: SpinLock<[u8; NAME]>,
    /// The programs and scripts of people that it has started, each once.
    code: SpinLock<Codes>,
    /// Why it is held, as `exo_shield` says it: only it knows what the number means.
    why: AtomicU8,
    /// Who shows it questions.
    pub from: From,
    /// Never given twice.
    id: u64,
    since_ns: u64,
    counts: [AtomicU64; COUNTERS],
    /// Which folders it has touched, one bit each: a bit for several of them at worst.
    folders: AtomicU64,
    /// Files of somebody else that it can change now.
    in_hand: SpinLock<Vec<InHand>>,
    has_some_in_hand: AtomicBool,
    /// The one to look at next.
    turn: AtomicUsize,
    /// What it could make a person lose.
    pub(super) kept: Kept,
    /// It is in `CHANGED`.
    is_listed: AtomicBool,
    has_changed: AtomicBool,
    /// `worry` at which `exo_shield` is asked again.
    ask_at: AtomicU64,
    /// How many times it was asked, and has looked.
    asked: AtomicU64,
    looked: AtomicU64,
    /// It waits for a person.
    is_held: AtomicBool,
    /// A person has said that this story may go on.
    is_allowed: AtomicBool,
}

/// Where the person is that has started a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum From {
    Console,
    Desktop,
    /// A command of the administrator: `init` has started it.
    Nobody,
}

#[derive(Clone, Copy)]
struct InHand {
    blob: BlobId,
    /// What it looked like.
    was: Shape,
    /// Closed or not, the program changes it through its memory.
    is_mapped: bool,
    /// It is spoiled, and was counted.
    is_told: bool,
    /// Nothing was left of it the last time.
    was_empty: bool,
}

/// Files spoiled between two looks. A person who protects a few files of theirs never waits.
const PATIENCE: u64 = 6;
/// Longest wait for a look. Without `exo_shield`, a program goes on: slowly, if it is one that spoils files.
const LONGEST_WAIT_MS: u64 = 600;
/// Stories that wait to be read. A new one beyond that takes the place of one that has harmed nothing.
const LISTED: usize = 256;

static CHANGED: SpinLock<Vec<Arc<Story>>> = SpinLock::new(Vec::new());

pub(super) fn now_ns() -> u64 {
    crate::scheduler::timer::clock::monotonic_ns()
}

impl Story {
    fn new(pid: u32, from: From) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            pid,
            name: SpinLock::new([0; NAME]),
            code: SpinLock::new(Codes::default()),
            why: AtomicU8::new(0),
            from,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            since_ns: now_ns(),
            counts: [const { AtomicU64::new(0) }; COUNTERS],
            folders: AtomicU64::new(0),
            in_hand: SpinLock::new(Vec::new()),
            has_some_in_hand: AtomicBool::new(false),
            turn: AtomicUsize::new(0),
            kept: Kept::new(),
            is_listed: AtomicBool::new(false),
            has_changed: AtomicBool::new(false),
            ask_at: AtomicU64::new(PATIENCE),
            asked: AtomicU64::new(0),
            looked: AtomicU64::new(0),
            is_held: AtomicBool::new(false),
            is_allowed: AtomicBool::new(false),
        }
    }

    pub fn count(&self, what: Did) -> u64 {
        self.counts[what as usize].load(Ordering::Relaxed)
    }

    /// How many files a person has lost. A new file full of noise only counts with one that is gone: together, they are a
    /// file that was taken hostage under another name.
    /// Its name, what it is, and why it is held.
    pub(super) fn for_the_disk(&self) -> ([u8; NAME], [u8; 32], u8) {
        (*self.name.lock(), self.code.lock().all, self.why.load(Ordering::Relaxed))
    }

    pub(super) fn damage(&self) -> u64 {
        let [spoiled, converted, noise, removed] = [Did::Spoil, Did::Convert, Did::MakeNoise, Did::Remove].map(|what| self.count(what));
        // All of them may be in a single file.
        let in_one = removed / if noise == 0 { 32 } else { 4 };
        spoiled + converted / 2 + noise.min(removed) + self.count(Did::Erase) / 2 + in_one
    }

    /// When to ask `exo_shield`: each few files that are lost, and each time that twice as much was sent by a program that
    /// has read many files.
    fn worry(&self) -> u64 {
        const MANY: u64 = 12;
        const MUCH: u64 = 64 << 10;
        let much = if self.count(Did::Read) >= MANY && self.count(Did::Connect) != 0 { self.count(Did::Send) / MUCH } else { 0 };
        self.damage() + much.checked_ilog2().map_or(0, |doubled| PATIENCE * (1 + u64::from(doubled)))
    }

    fn add(self: &Arc<Self>, what: Did, how_many: u64) {
        self.counts[what as usize].fetch_add(how_many, Ordering::Relaxed);
        if matches!(what, Did::Spoil | Did::Convert | Did::Erase | Did::MakeNoise) {
            on_disk::there_is_something_to_save();
        }
        if !self.has_changed.swap(true, Ordering::AcqRel) && !self.is_listed.swap(true, Ordering::AcqRel) {
            self.list();
        }
        let worry = self.worry();
        if worry >= self.ask_at.load(Ordering::Relaxed) && !self.is_allowed.load(Ordering::Relaxed) {
            self.ask_at.store(worry + PATIENCE, Ordering::Relaxed);
            self.asked.fetch_add(1, Ordering::AcqRel);
            let current = crate::syscall::fast_path::syscall_current_pid();
            if story_of(current).is_some_and(|its| Arc::ptr_eq(&its, self)) {
                process_state::restrict_process(current, AWAITS_A_LOOK);
            } else {
                // Seen from outside: whichever of them calls next.
                each_process_of(self.pid, |pcb| {
                    process_state::restrict_process(pcb.pid.0, AWAITS_A_LOOK);
                });
            }
        }
    }

    fn list(self: &Arc<Self>) {
        let mut changed = CHANGED.lock();
        if changed.len() >= LISTED {
            let harmless = changed.iter().position(|story| story.damage() == 0 && story.count(Did::Send) == 0);
            // All of them have done something: the first one was read many times already.
            changed.swap_remove(harmless.unwrap_or(0)).is_listed.store(false, Ordering::Release);
        }
        if changed.try_reserve(1).is_ok() {
            changed.push(Arc::clone(self));
        } else {
            self.is_listed.store(false, Ordering::Release);
        }
    }
}

/// The story of a child of `parent`. What a person starts from the shell of the console or from the desktop begins a new one.
/// `None`: a server, whose code comes with the system.
pub fn of_child(parent: &ProcessControlBlock, child: Pid) -> Option<Arc<Story>> {
    use crate::security::{service_class_of, ServiceClass};
    let from = match service_class_of(parent.pid) {
        ServiceClass::Exosh => From::Console,
        ServiceClass::ExoCompositor => From::Desktop,
        _ => return parent.story.get().cloned(),
    };
    Arc::try_new(Story::new(child.0, from)).ok()
}

/// The child of `init` that runs a command of the administrator.
pub fn begin(pcb: &ProcessControlBlock) {
    if let Ok(story) = Arc::try_new(Story::new(pcb.pid.0, From::Nobody)) {
        pcb.story.call_once(|| story);
    }
}

pub fn story_of(pid: u32) -> Option<Arc<Story>> {
    PROCESS_REGISTRY.find_by_pid(Pid(pid))?.story.get().cloned()
}

/// Where programs put what they only need for a while. All the rest belongs to somebody.
fn is_kept(path: &[u8]) -> bool {
    let is_in = |folder: &[u8]| path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest[0] == b'/');
    ![&b"/tmp"[..], b"/var/tmp", b"/run", b"/dev", b"/proc", b"/sys"].into_iter().any(is_in)
}

// ── Who has made which file ──────────────────────────────────────────────────

/// A few thousand files made lately, and by which story. A place taken by another file only makes the first one count as
/// one of somebody else.
static MADE: [AtomicU64; 4096] = [const { AtomicU64::new(0) }; 4096];
/// The same for those that a story has read.
static READ: [AtomicU64; 4096] = [const { AtomicU64::new(0) }; 4096];

/// A number that no program can choose for its files.
pub fn secret_of(blob: &BlobId) -> u64 {
    static KEY: spin::Once<[u8; 32]> = spin::Once::new();
    let key = KEY.call_once(|| {
        let mut key = [0; 32];
        crate::security::rng_fill(&mut key);
        key
    });
    let hash = blake3::keyed_hash(key, &blob.0);
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap_or_default())
}

fn note_made(secret: u64, story: &Story) {
    MADE[secret as usize % MADE.len()].store((secret & !0xFFF) ^ story.id << 1 | 1, Ordering::Relaxed);
}

/// The file is gone. Another one may get its number: it is not theirs because of this one.
fn forget_who_made(secret: u64, story: &Story) {
    let (place, mark) = (&MADE[secret as usize % MADE.len()], (secret & !0xFFF) ^ story.id << 1 | 1);
    // Another file may have the place.
    let _was_there = place.compare_exchange(mark, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok();
}

fn was_made_by(secret: u64, story: &Story) -> bool {
    MADE[secret as usize % MADE.len()].load(Ordering::Relaxed) == (secret & !0xFFF) ^ story.id << 1 | 1
}

fn was_read_by(secret: u64, story: &Story) -> bool {
    READ[secret as usize % READ.len()].load(Ordering::Relaxed) == (secret & !0xFFF) ^ story.id << 1 | 1
}

pub(super) fn size_of_file(blob: &BlobId) -> Option<usize> {
    if removable::is_on_a_stick(blob) { removable::size_of_watched(blob) } else { file_ops::blob_len(blob).ok() }
}

pub(super) fn read_file(blob: &BlobId, at: usize, count: usize) -> Option<Vec<u8>> {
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
    }
    let story = story_of(pid)?;
    let secret = existing.map(secret_of);
    // Its own files are not counted, but one of them may be where the content of others goes, unreadable.
    if let (Some(blob), Some(secret), true) = (existing, secret, writes) {
        if was_made_by(secret, &story) {
            if is_kept(path) {
                files::written(path, blob, pid);
            }
            return look_at(blob, secret).filter(|now| !now.is_noise()).map(|_| Shape::NOTHING);
        }
    }
    // A file of somebody else is theirs wherever it was taken to.
    if !is_kept(path) && (!writes || existing.is_none()) {
        return existing.is_none().then_some(Shape::NOTHING);
    }
    note_folder(&story, path);
    if let Some(blob) = existing.filter(|_| writes) {
        files::written(path, blob, pid);
    }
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
    if let Some(story) = story_of(pid) {
        note_made(secret_of(blob), &story);
        if is_kept(path) {
            story.kept.has_put(path, blob);
            files::written(path, blob, pid);
        }
    }
}

/// A file that could be changed is closed. `was`: what `opening` has answered.
pub fn closed(blob: &BlobId, was: Shape, pid: u32) {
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
        files::closed(blob);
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
fn look_at_those_in_hand(story: &Arc<Story>, most: usize) {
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

pub fn started_a_program(pcb: &ProcessControlBlock) {
    if let Some(story) = pcb.story.get() {
        if story.counts[Did::Start as usize].fetch_add(1, Ordering::Relaxed) == 0 {
            *story.name.lock() = pcb.name_snapshot();
        }
    }
}

/// What a command is, for the answers that a person gives for ever: all that did not come with the system in it. Zeros: only
/// commands of the system.
#[derive(Default)]
struct Codes {
    all: [u8; 32],
    each: Vec<[u8; 32]>,
}

impl Codes {
    fn add(&mut self, code: [u8; 32]) {
        /// With more of them, nothing is accepted for ever.
        const MOST: usize = 32;
        if self.each.contains(&code) {
            return;
        }
        if self.each.len() >= MOST || self.each.try_reserve(1).is_err() {
            self.all = [0; 32];
            return;
        }
        self.each.push(code);
        self.all = if self.each.len() == 1 { code } else { then(self.all, code) };
    }
}

/// A process goes on as this program or this script of a person. `name`: what reads it has another one.
pub fn now_runs(pcb: &ProcessControlBlock, code: [u8; 32], name: Option<[u8; NAME]>) {
    if let Some(story) = pcb.story.get() {
        story.code.lock().add(code);
        // A script that another one starts does not change the name of the command.
        if let Some(name) = name.filter(|_| story.pid == pcb.pid.0) {
            *story.name.lock() = name;
        }
    }
}

/// The command that has this number. That of a process serves again: the last one.
fn last_of(stories: &SpinLock<Vec<Arc<Story>>>, number: u32) -> Option<Arc<Story>> {
    stories.lock().iter().filter(|its| its.pid == number).max_by_key(|its| its.id).cloned()
}

fn find(number: u32) -> Option<Arc<Story>> {
    last_of(&CHANGED, number).or_else(|| last_of(&HELD, number))
}

pub fn code_of(story: u32) -> Option<[u8; 32]> {
    find(story).map(|story| story.code.lock().all)
}

/// The name of a story whose process has ended.
pub fn name_of(story: u32) -> Option<[u8; NAME]> {
    find(story).map(|story| *story.name.lock())
}

/// `is_packet`: without a connection, whoever sends has said to whom. Of the others, one that only answers to those who
/// come to it is a server, and has not chosen.
pub fn sent(pid: u32, bytes: usize, is_packet: bool) {
    if let Some(story) = story_of(pid) {
        if is_packet && story.count(Did::Connect) == 0 {
            story.add(Did::Connect, 1);
        }
        story.add(Did::Send, bytes as u64);
    }
}

pub fn connected(pid: u32) {
    if let Some(story) = story_of(pid) {
        story.add(Did::Connect, 1);
    }
}

// ── What `exo_shield` asks and answers ───────────────────────────────────────

/// One story, as the server reads it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub pid: u32,
    /// How many folders, at least.
    pub folders: u32,
    pub age_ms: u64,
    /// Files lost, as `Story::damage` counts them.
    pub damage: u64,
    pub counts: [u64; COUNTERS],
}

pub const SEEN_SIZE: usize = size_of::<Seen>();

/// Stories that have changed since the last time. Those that have ended are told a last time.
pub fn read(out: &mut [Seen]) -> usize {
    let with_files: Vec<_> = CHANGED.lock().iter().filter(|story| story.has_some_in_hand.load(Ordering::Acquire)).cloned().collect();
    with_files.iter().for_each(|story| look_at_those_in_hand(story, usize::MAX));
    drop(with_files);
    let mut count = 0;
    CHANGED.lock().retain(|story| {
        if count < out.len() && story.has_changed.swap(false, Ordering::AcqRel) {
            out[count] = Seen {
                pid: story.pid,
                folders: story.folders.load(Ordering::Relaxed).count_ones(),
                age_ms: now_ns().saturating_sub(story.since_ns) / 1_000_000,
                damage: story.damage(),
                counts: core::array::from_fn(|i| story.counts[i].load(Ordering::Relaxed)),
            };
            count += 1;
            return true;
        }
        // Nobody has it any more, and everything was told.
        let is_over = Arc::strong_count(story) == 1 && !story.has_changed.load(Ordering::Acquire);
        if is_over {
            story.is_listed.store(false, Ordering::Release);
        }
        !is_over
    });
    count
}

fn each_process_of(story: u32, mut act: impl FnMut(&ProcessControlBlock)) -> bool {
    let mut is_there = false;
    PROCESS_REGISTRY.for_each(|pcb| {
        if pcb.story.get().is_some_and(|its| its.pid == story) {
            is_there = true;
            act(pcb);
        }
    });
    is_there
}

/// `exo_shield` has judged what it has read. Whoever waits goes on, or finds a signal that stops it.
pub fn looked(story: u32) -> bool {
    each_process_of(story, |pcb| {
        if let Some(story) = pcb.story.get() {
            story.looked.store(story.asked.load(Ordering::Acquire), Ordering::Release);
        }
    })
}

/// Stories that wait for a person, with what they have made somebody lose: some have ended already.
static HELD: SpinLock<Vec<Arc<Story>>> = SpinLock::new(Vec::new());
/// Since the start.
static SOME_ARE_HELD: AtomicBool = AtomicBool::new(false);

/// Stops all the processes of a story where they are. Nothing is lost: a person decides what comes next.
///
/// `why`: a number that `exo_shield` gets back after a start.
pub fn pause(story: u32, why: u8) -> bool {
    const MOST: usize = 16;
    if let Some(held) = last_of(&CHANGED, story) {
        held.why.store(why, Ordering::Relaxed);
        on_disk::there_is_something_to_save();
        let another = last_of(&HELD, story).filter(|its| !Arc::ptr_eq(its, &held));
        if let Some(another) = another {
            // Its processes have ended long ago, and a new one has its number: a person could not tell one from the other.
            give_back(&another);
        }
        held.is_held.store(true, Ordering::Release);
        SOME_ARE_HELD.store(true, Ordering::Release);
        let mut all = HELD.lock();
        // One that has ended and has lost nothing for anybody has nothing to wait for.
        all.retain(|its| Arc::ptr_eq(its, &held) || its.pid != story && is_alive(its.pid) || !its.kept.with_all(|files| files.is_empty()));
        if !all.iter().any(|its| Arc::ptr_eq(its, &held)) && all.try_reserve(1).is_ok() {
            all.push(held);
        }
        if all.len() > MOST {
            drop(all);
            // Nobody looks at that many of them, and none of those that wait is forgotten because of others: this one ends now.
            let given = end(story).unwrap_or_default();
            log::warn!("activity: too many commands are held, {story} was ended: {} files back, {} not", given.back, given.not);
            return true;
        }
    }
    signal(story, crate::process::signal::default::Signal::SIGSTOP)
}

fn no_longer_held(story: u32) -> Option<Arc<Story>> {
    let mut held = HELD.lock();
    let place = held.iter().position(|its| its.pid == story)?;
    let story = held.swap_remove(place);
    story.is_held.store(false, Ordering::Release);
    Some(story)
}

/// A signal of another program does not decide in the place of a person.
pub fn is_held(pcb: &ProcessControlBlock) -> bool {
    pcb.story.get().is_some_and(|story| story.is_held.load(Ordering::Acquire))
}

/// Ends all of them, and gives back what they have spoiled. It stays on the list until its files are back, so that a save that
/// comes in between keeps the copies. One whose files could not all come back stays there: a person may try again.
pub fn end(story: u32) -> Option<Given> {
    const LONGEST_NS: u64 = 3_000_000_000;
    const SHORT_NS: u64 = 1_000_000;
    let held = last_of(&HELD, story)?;
    held.is_held.store(false, Ordering::Release);
    signal(story, crate::process::signal::default::Signal::SIGKILL);
    // None of them may write after that.
    let end = now_ns() + LONGEST_NS;
    while is_alive(story) && now_ns() < end {
        crate::scheduler::timer::sleep::sleep_ns(SHORT_NS);
    }
    Some(give_back(&held))
}

fn give_back(held: &Arc<Story>) -> Given {
    held.is_allowed.store(true, Ordering::Release);
    on_disk::there_is_something_to_save();
    let given = held.kept.give_back(|blob| was_made_by(secret_of(blob), held));
    if held.kept.with_all(|files| files.is_empty()) {
        HELD.lock().retain(|its| !Arc::ptr_eq(its, held));
    }
    on_disk::there_is_something_to_save();
    given
}

/// Those whose copies go to the disk, and whether each one waits for a person.
pub(super) fn that_have_lost_something() -> Vec<(Arc<Story>, bool)> {
    let mut all = Vec::new();
    let held: Vec<_> = HELD.lock().iter().cloned().collect();
    let is_known = |story: &Arc<Story>| held.iter().any(|its| Arc::ptr_eq(its, story));
    let has_lost = |story: &&Arc<Story>| story.damage() != 0 && !story.is_allowed.load(Ordering::Relaxed) && !is_known(story);
    let mut others: Vec<_> = CHANGED.lock().iter().filter(has_lost).cloned().collect();
    // One that has ended without being held has done its work.
    others.retain(|story| is_alive(story.pid));
    on_disk::all_of(others, false, &mut all);
    on_disk::all_of(held, true, &mut all);
    all
}

#[cfg(test)]
pub(super) fn forget_those_held() {
    HELD.lock().clear();
}

pub(super) fn held(rank: usize) -> Option<Arc<Story>> {
    HELD.lock().get(rank).cloned()
}

/// A command of before the start, that a person has not judged. It has no process any more.
pub(super) fn is_there_again(number: u32, name: [u8; NAME], code: [u8; 32], why: u8, files: Vec<Before>) -> bool {
    let story = Story { kept: Kept::from_disk(files), ..Story::new(number, From::Nobody) };
    (*story.name.lock(), story.code.lock().all) = (name, code);
    story.why.store(why, Ordering::Relaxed);
    story.is_held.store(true, Ordering::Release);
    let Ok(story) = Arc::try_new(story) else { return false };
    let mut all = HELD.lock();
    let has_room = all.try_reserve(1).is_ok();
    SOME_ARE_HELD.store(true, Ordering::Release);
    if has_room {
        all.push(story);
    }
    has_room
}

/// A person says that it may go on, and it is not asked again.
pub fn allow(story: u32) -> bool {
    // One that a person has accepted for ever is not even held.
    let known = no_longer_held(story).or_else(|| last_of(&CHANGED, story));
    if let Some(known) = &known {
        known.is_allowed.store(true, Ordering::Release);
        known.kept.forget();
        on_disk::there_is_something_to_save();
    }
    signal(story, crate::process::signal::default::Signal::SIGCONT) || known.is_some()
}

/// `asker` has a question: all that it was started with waits for the answer of a person, and whoever has started it is told.
pub fn wait_for_a_person(story: &Arc<Story>, asker: u32) {
    use crate::process::signal::{default::Signal, delivery};
    story.is_held.store(true, Ordering::Release);
    signal_others(story, asker, Signal::SIGSTOP);
    // This one is in the middle of a call: it does not come back to the program before the answer.
    if let Some(pcb) = PROCESS_REGISTRY.find_by_pid(Pid(asker)) {
        delivery::stop_where_it_is(pcb);
    }
}

/// The question has its answer. A story that `exo_shield` holds for another reason stays where it is.
pub fn go_on(story: &Arc<Story>) {
    if HELD.lock().iter().any(|held| Arc::ptr_eq(held, story)) {
        return;
    }
    story.is_held.store(false, Ordering::Release);
    signal_others(story, 0, crate::process::signal::default::Signal::SIGCONT);
}

fn signal_others(story: &Arc<Story>, but: u32, signal: crate::process::signal::default::Signal) {
    let mut processes = Vec::new();
    PROCESS_REGISTRY.for_each(|pcb| {
        if pcb.pid.0 != but && pcb.story.get().is_some_and(|its| Arc::ptr_eq(its, story)) && processes.try_reserve(1).is_ok() {
            processes.push(pcb.pid);
        }
    });
    for pid in processes {
        // It may have ended in the meantime.
        let _was_there = crate::process::signal::delivery::send_signal_to_pid(pid, signal).is_ok();
    }
}

pub fn is_ending(pid: u32) -> bool {
    PROCESS_REGISTRY.find_by_pid(Pid(pid)).is_none_or(crate::process::signal::delivery::is_ending)
}

/// Whether two processes belong to the same command.
pub fn are_together(one: u32, other: u32) -> bool {
    story_of(one).zip(story_of(other)).is_some_and(|(one, other)| Arc::ptr_eq(&one, &other))
}

fn is_alive(story: u32) -> bool {
    use crate::process::core::pcb::ProcessState;
    let mut is_alive = false;
    each_process_of(story, |pcb| is_alive |= !matches!(pcb.state(), ProcessState::Zombie | ProcessState::Dead));
    is_alive
}

fn signal(story: u32, signal: crate::process::signal::default::Signal) -> bool {
    let mut processes = Vec::new();
    // The registry is not to be held while a process is woken.
    let is_there = each_process_of(story, |pcb| {
        if processes.try_reserve(1).is_ok() {
            processes.push(pcb.pid);
        }
    });
    for pid in processes {
        // It may have ended in the meantime.
        let _was_there = crate::process::signal::delivery::send_signal_to_pid(pid, signal).is_ok();
    }
    is_there
}

/// `false`: it is not there.
pub fn wake_the_shield() -> bool {
    use crate::ipc::{channel::raw, core::types::{EndpointId, IpcError}};
    const NOWAIT: u32 = 1;
    let Some(endpoint) = EndpointId::new(crate::security::shield_feed::SHIELD_ENDPOINT) else { return false };
    // Nobody has sent it: it asks nothing, and only says to look. With a full mailbox, the server is awake.
    let message = [0u8; 8];
    raw::has_mailbox(endpoint) && matches!(raw::send_raw_no_auto_open(endpoint, &message, NOWAIT), Ok(_) | Err(IpcError::WouldBlock))
}

/// Called before a system call of a process that has `AWAITS_A_LOOK`: wakes `exo_shield`, and waits until it has looked.
pub fn wait_for_a_look(pid: u32) {
    process_state::lift_restriction(pid, AWAITS_A_LOOK);
    let Some(story) = story_of(pid) else { return };
    if !wake_the_shield() {
        return;
    }
    let mine = story.asked.load(Ordering::Acquire);
    let end = now_ns() + LONGEST_WAIT_MS * 1_000_000;
    while story.looked.load(Ordering::Acquire) < mine && now_ns() < end {
        const SHORT_NS: u64 = 1_000_000;
        // `false`: a signal has arrived.
        if !crate::scheduler::timer::sleep::sleep_ns(SHORT_NS) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn story(pid: u32) -> Arc<Story> {
        Arc::new(Story::new(pid, From::Console))
    }

    fn all_of(pid: u32) -> Option<Seen> {
        let mut seen = [Seen::default(); LISTED];
        let count = read(&mut seen);
        seen[..count].iter().copied().find(|seen| seen.pid == pid)
    }

    static ONE_AT_A_TIME: spin::Mutex<()> = spin::Mutex::new(());

    #[test]
    fn a_story_is_told_when_it_changes_and_once_more_at_its_end() {
        let _guard = ONE_AT_A_TIME.lock();
        let own = story(61_001);
        assert_eq!(all_of(61_001), None);
        own.add(Did::Read, 3);
        own.add(Did::ReadBytes, 5000);
        let seen = all_of(61_001).expect("told");
        assert_eq!((seen.counts[Did::Read as usize], seen.counts[Did::ReadBytes as usize]), (3, 5000));
        assert_eq!(all_of(61_001), None);
        own.add(Did::Send, 9);
        drop(own);
        assert_eq!(all_of(61_001).expect("its end").counts[Did::Send as usize], 9);
        assert_eq!(all_of(61_001), None);
        assert!(!CHANGED.lock().iter().any(|story| story.pid == 61_001));
    }

    #[test]
    fn harmless_stories_do_not_push_out_the_one_that_does_harm() {
        let _guard = ONE_AT_A_TIME.lock();
        let bad = story(61_002);
        bad.add(Did::Spoil, 3);
        let crowd: Vec<_> = (0..3 * LISTED as u32).map(|i| story(62_000 + i)).collect();
        crowd.iter().for_each(|story| story.add(Did::Read, 1));
        assert!(CHANGED.lock().len() <= LISTED);
        assert_eq!(all_of(61_002).map(|seen| seen.damage), Some(3));
        drop(crowd);
        all_of(0);
    }

    #[test]
    fn files_lost_are_counted_whatever_the_way() {
        let lost = |what: &[(Did, u64)]| {
            let story = story(61_003);
            what.iter().for_each(|&(what, count)| {
                story.counts[what as usize].fetch_add(count, Ordering::Relaxed);
            });
            story.damage()
        };
        assert_eq!(lost(&[(Did::Spoil, 10)]), 10);
        // Written elsewhere, then the first one removed.
        assert_eq!(lost(&[(Did::MakeNoise, 10), (Did::Remove, 10)]), 12);
        assert_eq!(lost(&[(Did::MakeNoise, 1), (Did::Remove, 40)]), 11);
        // Random keys, or a cache that is emptied: nothing is lost.
        assert_eq!(lost(&[(Did::MakeNoise, 10)]), 0);
        assert_eq!(lost(&[(Did::Erase, 20)]), 10);
        let sent = |bytes: u64| {
            let story = story(61_003);
            for (what, count) in [(Did::Read, 12), (Did::Connect, 1), (Did::Send, bytes)] {
                story.counts[what as usize].fetch_add(count, Ordering::Relaxed);
            }
            story.worry()
        };
        assert_eq!([60_000, 1 << 16, 1 << 17, (1 << 18) - 1, 1 << 30].map(sent), [0, 6, 12, 12, 90]);
        assert_eq!(lost(&[(Did::Remove, 31)]), 0);
        assert_eq!(lost(&[(Did::Remove, 320)]), 10);
    }

    #[test]
    fn a_file_belongs_to_the_story_that_has_made_it() {
        let [one, other] = [story(61_004), story(61_005)];
        for i in 0..200u64 {
            let secret = secret_of(&BlobId(*blake3::hash(&i.to_le_bytes()).as_bytes()));
            note_made(secret, &one);
            assert!(was_made_by(secret, &one) && !was_made_by(secret, &other));
        }
    }

    #[test]
    fn what_is_only_for_a_while_belongs_to_nobody() {
        for path in [&b"/tmp/a"[..], b"/tmp", b"/run/user/x", b"/dev/null", b"/var/tmp/a"] {
            assert!(!is_kept(path));
        }
        for path in [&b"/home/user/a"[..], b"/tmpfile", b"/mnt/usb/a", b"/", b"/var/log/a"] {
            assert!(is_kept(path));
        }
    }
}
