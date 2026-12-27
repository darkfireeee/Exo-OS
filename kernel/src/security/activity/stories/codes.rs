//! Which code each program runs: its hash and its name.

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::security::capability::files::then;
use crate::process::core::pcb::ProcessControlBlock;
use crate::scheduler::sync::spinlock::SpinLock;
use super::NAME;
use super::changes::CHANGED;
use super::held::HELD;
use super::story::Story;

/// What a command is, for the answers that a person gives for ever: all that did not come with the system in it. Zeros: only
/// commands of the system.
#[derive(Default)]
pub(super) struct Codes {
    pub(super) all: [u8; 32],
    each: Vec<[u8; 32]>,
}

impl Codes {
    pub(super) fn add(&mut self, code: [u8; 32]) {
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
pub(super) fn last_of(stories: &SpinLock<Vec<Arc<Story>>>, number: u32) -> Option<Arc<Story>> {
    stories.lock().iter().filter(|its| its.pid == number).max_by_key(|its| its.id).cloned()
}

pub(super) fn find(number: u32) -> Option<Arc<Story>> {
    last_of(&CHANGED, number).or_else(|| last_of(&HELD, number))
}

pub fn code_of(story: u32) -> Option<[u8; 32]> {
    find(story).map(|story| story.code.lock().all)
}

/// The name of a story whose process has ended.
pub fn name_of(story: u32) -> Option<[u8; NAME]> {
    find(story).map(|story| *story.name.lock())
}
