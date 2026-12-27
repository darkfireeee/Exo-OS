//! What one program and its children have done to files, since when, and from what.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};

use crate::process::core::{pcb::ProcessControlBlock, pid::Pid, registry::PROCESS_REGISTRY};
use crate::scheduler::sync::spinlock::SpinLock;
use crate::security::zero_trust::{process_state, restriction_flags::AWAITS_A_LOOK};
use super::super::{before::Kept, on_disk};
use super::{COUNTERS, LISTED, NAME, PATIENCE};
use super::changes::{CHANGED, InHand};
use super::codes::Codes;
use super::report::each_process_of;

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

/// One command and all that it has started.
pub struct Story {
    /// The first process.
    pub pid: u32,
    /// Of the first program: the process may be gone when somebody asks.
    pub(super) name: SpinLock<[u8; NAME]>,
    /// The programs and scripts of people that it has started, each once.
    pub(super) code: SpinLock<Codes>,
    /// Why it is held, as `exo_shield` says it: only it knows what the number means.
    pub(super) why: AtomicU8,
    /// Who shows it questions.
    pub from: From,
    /// Never given twice.
    pub(super) id: u64,
    pub(super) since_ns: u64,
    pub(super) counts: [AtomicU64; COUNTERS],
    /// Which folders it has touched, one bit each: a bit for several of them at worst.
    pub(super) folders: AtomicU64,
    /// Files of somebody else that it can change now.
    pub(super) in_hand: SpinLock<Vec<InHand>>,
    pub(super) has_some_in_hand: AtomicBool,
    /// The one to look at next.
    pub(super) turn: AtomicUsize,
    /// What it could make a person lose.
    pub(in super::super) kept: Kept,
    /// It is in `CHANGED`.
    pub(super) is_listed: AtomicBool,
    pub(super) has_changed: AtomicBool,
    /// `worry` at which `exo_shield` is asked again.
    pub(super) ask_at: AtomicU64,
    /// How many times it was asked, and has looked.
    pub(super) asked: AtomicU64,
    pub(super) looked: AtomicU64,
    /// It waits for a person.
    pub(super) is_held: AtomicBool,
    /// A person has said that this story may go on.
    pub(super) is_allowed: AtomicBool,
}

/// Where the person is that has started a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum From {
    Console,
    Desktop,
    /// A command of the administrator: `init` has started it.
    Nobody,
}

pub(in super::super) fn now_ns() -> u64 {
    crate::scheduler::timer::clock::monotonic_ns()
}

impl Story {
    pub(super) fn new(pid: u32, from: From) -> Self {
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
    pub(in super::super) fn for_the_disk(&self) -> ([u8; NAME], [u8; 32], u8) {
        (*self.name.lock(), self.code.lock().all, self.why.load(Ordering::Relaxed))
    }

    pub(in super::super) fn damage(&self) -> u64 {
        let [spoiled, converted, noise, removed] = [Did::Spoil, Did::Convert, Did::MakeNoise, Did::Remove].map(|what| self.count(what));
        // All of them may be in a single file.
        let in_one = removed / if noise == 0 { 32 } else { 4 };
        spoiled + converted / 2 + noise.min(removed) + self.count(Did::Erase) / 2 + in_one
    }

    /// When to ask `exo_shield`: each few files that are lost, and each time that twice as much was sent by a program that
    /// has read many files.
    pub(super) fn worry(&self) -> u64 {
        const MANY: u64 = 12;
        const MUCH: u64 = 64 << 10;
        let much = if self.count(Did::Read) >= MANY && self.count(Did::Connect) != 0 { self.count(Did::Send) / MUCH } else { 0 };
        self.damage() + much.checked_ilog2().map_or(0, |doubled| PATIENCE * (1 + u64::from(doubled)))
    }

    pub(super) fn add(self: &Arc<Self>, what: Did, how_many: u64) {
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
pub(super) fn is_kept(path: &[u8]) -> bool {
    let is_in = |folder: &[u8]| path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest[0] == b'/');
    ![&b"/tmp"[..], b"/var/tmp", b"/run", b"/dev", b"/proc", b"/sys"].into_iter().any(is_in)
}

pub fn started_a_program(pcb: &ProcessControlBlock) {
    if let Some(story) = pcb.story.get() {
        if story.counts[Did::Start as usize].fetch_add(1, Ordering::Relaxed) == 0 {
            *story.name.lock() = pcb.name_snapshot();
        }
    }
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
