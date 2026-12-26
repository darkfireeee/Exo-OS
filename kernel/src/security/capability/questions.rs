//! Questions to a person: may this program have that file?
//!
//! The call of the program gives up before it has touched anything, and starts again once there is an answer
//! (`syscall/dispatch`). `exo_shield` looks first: a person may have answered for ever. Then the program is stopped, with all
//! that it has started, and the shell or the desktop that has started it shows the question.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::files::{self, Files, NAME};
use super::rights::Rights;
use crate::scheduler::sync::spinlock::SpinLock;
use crate::security::activity::{self, From, Story};

/// Never seen by a program: the call has to start again. Not a number of an error.
pub const ASKED: i64 = -600;

const PATH: usize = 192;
/// At the same time, from all the programs.
const MOST: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    New,
    /// `exo_shield` has nothing to say: a person has.
    ForAPerson,
    Answered(bool),
}

struct Question {
    number: u32,
    asker: u32,
    story: Arc<Story>,
    files: Arc<Files>,
    path: Vec<u8>,
    is_folder: bool,
    wanted: Rights,
    step: Step,
}

static QUESTIONS: SpinLock<Vec<Question>> = SpinLock::new(Vec::new());

/// `false`: there is nobody to answer.
pub(super) fn ask(pid: u32, files: &Arc<Files>, path: &[u8], is_folder: bool, wanted: Rights) -> bool {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let Some(story) = activity::story_of(pid).filter(|story| story.from != From::Nobody) else { return false };
    let mut questions = QUESTIONS.lock();
    questions.retain(|question| question.asker != pid);
    // A path that does not fit would be shown in part: nobody says yes to that.
    if path.len() > PATH || questions.len() >= MOST || questions.try_reserve(1).is_err() {
        return false;
    }
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    questions.push(Question { number, asker: pid, story, files: Arc::clone(files), path: path.into(), is_folder, wanted, step: Step::New });
    true
}

/// Called after a call that has given up with `ASKED`. `true`: it may start again.
pub fn wait_for_the_answer(pid: u32) -> bool {
    /// Without `exo_shield`, there is nobody to show the question.
    const PATIENCE_MS: u64 = 3000;
    const SHORT_NS: u64 = 2_000_000;
    const LONG_NS: u64 = 50_000_000;
    let step = || QUESTIONS.lock().iter().find(|question| question.asker == pid).map(|question| (question.step, Arc::clone(&question.story)));
    let forget = || QUESTIONS.lock().retain(|question| question.asker != pid);
    let end = crate::scheduler::timer::clock::monotonic_ns() + PATIENCE_MS * 1_000_000;
    let is_there = activity::wake_the_shield();
    loop {
        match step() {
            Some((Step::New, _)) if is_there && crate::scheduler::timer::clock::monotonic_ns() < end => {}
            Some((Step::ForAPerson, story)) => {
                activity::wait_for_a_person(&story, pid);
                break;
            }
            Some((Step::Answered(is_yes), _)) => {
                forget();
                return is_yes;
            }
            _ => {
                forget();
                return false;
            }
        }
        if !crate::scheduler::timer::sleep::sleep_ns(SHORT_NS) && activity::is_ending(pid) {
            forget();
            return false;
        }
    }
    loop {
        match step() {
            Some((Step::Answered(is_yes), story)) => {
                forget();
                activity::go_on(&story);
                return is_yes;
            }
            Some(_) if !activity::is_ending(pid) => {}
            _ => {
                forget();
                return false;
            }
        }
        // A signal ends the sleep, and not the question.
        let _was_whole = crate::scheduler::timer::sleep::sleep_ns(LONG_NS);
    }
}

/// One question, as the server reads it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Shown {
    pub number: u32,
    /// The first process of what was started.
    pub story: u32,
    /// `files::{READ, CHANGE, MAKE}`.
    pub wanted: u32,
    pub flags: u32,
    pub code: [u8; 32],
    pub name: [u8; NAME],
    pub path: [u8; PATH],
}

const _: () = assert!(size_of::<Shown>() == 256);

impl Shown {
    pub const IS_FOLDER: u32 = 1;
    pub const FROM_THE_DESKTOP: u32 = 2;
    pub const FOR_A_PERSON: u32 = 4;
}

/// The question number `rank`, the oldest first.
pub fn shown(rank: usize) -> Option<Shown> {
    let questions = QUESTIONS.lock();
    let question = questions.iter().filter(|question| !matches!(question.step, Step::Answered(_))).nth(rank)?;
    let (code, name) = question.files.code_and_name();
    let mut path = [0; PATH];
    path[..question.path.len()].copy_from_slice(&question.path);
    let flag = |is_set: bool, flag: u32| if is_set { flag } else { 0 };
    let flags = flag(question.is_folder, Shown::IS_FOLDER)
        | flag(question.story.from == From::Desktop, Shown::FROM_THE_DESKTOP)
        | flag(question.step == Step::ForAPerson, Shown::FOR_A_PERSON);
    Some(Shown { number: question.number, story: question.story.pid, wanted: question.wanted.bits(), flags, code, name, path })
}

/// What `exo_shield` says, for itself or for a person. 0: no. 1: yes, for this file; of a folder, the names that are in it. 2:
/// yes, for all that is in the folder; of a file, the one that it is in. 3: ask a person.
pub fn answer(number: u32, verdict: u64) -> bool {
    let mut questions = QUESTIONS.lock();
    let Some(question) = questions.iter_mut().find(|question| question.number == number && !matches!(question.step, Step::Answered(_))) else { return false };
    let folder = || question.path.iter().rposition(|&byte| byte == b'/').map(|at| &question.path[..at.max(1)]);
    let (path, is_folder) = match verdict {
        0 | 1 => (Some(&question.path[..]), false),
        2 if question.is_folder => (Some(&question.path[..]), true),
        2 => (folder(), true),
        3 => {
            question.step = Step::ForAPerson;
            return true;
        }
        _ => return false,
    };
    let Some(path) = path else { return false };
    // Whoever makes one file and is told yes for its folder makes others there.
    let is_yes = question.files.answer(path, is_folder, question.wanted, verdict != 0);
    question.step = Step::Answered(is_yes);
    true
}

/// The program is dying: nobody has to answer any more.
pub fn forget(pid: u32) {
    QUESTIONS.lock().retain(|question| question.asker != pid);
}

/// Rights that `exo_files` may be asked for.
pub fn rights_from(bits: u64) -> Option<Rights> {
    let all = files::READ.union(files::CHANGE).union(files::MAKE);
    u32::try_from(bits).ok().and_then(Rights::from_bits).filter(|rights| !rights.is_empty() && rights.is_subset_of(all))
}
