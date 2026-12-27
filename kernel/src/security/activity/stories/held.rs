//! Programs that are stopped until a person has decided.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::process::core::{pcb::ProcessControlBlock, pid::Pid, registry::PROCESS_REGISTRY};
use crate::scheduler::sync::spinlock::SpinLock;
use super::super::{before::{Before, Given, Kept}, on_disk};
use super::NAME;
use super::changes::{CHANGED, secret_of, was_made_by};
use super::codes::last_of;
use super::report::each_process_of;
use super::story::{From, Story, now_ns, story_of};

/// Stories that wait for a person, with what they have made somebody lose: some have ended already.
pub(super) static HELD: SpinLock<Vec<Arc<Story>>> = SpinLock::new(Vec::new());
/// Since the start.
pub(super) static SOME_ARE_HELD: AtomicBool = AtomicBool::new(false);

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
pub(in super::super) fn that_have_lost_something() -> Vec<(Arc<Story>, bool)> {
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
pub(in super::super) fn forget_those_held() {
    HELD.lock().clear();
}

pub(in super::super) fn held(rank: usize) -> Option<Arc<Story>> {
    HELD.lock().get(rank).cloned()
}

/// A command of before the start, that a person has not judged. It has no process any more.
pub(in super::super) fn is_there_again(number: u32, name: [u8; NAME], code: [u8; 32], why: u8, files: Vec<Before>) -> bool {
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
