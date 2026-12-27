//! What the shield reads: one line for each story.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use crate::process::core::{pcb::ProcessControlBlock, registry::PROCESS_REGISTRY};
use crate::security::zero_trust::{process_state, restriction_flags::AWAITS_A_LOOK};
use super::{COUNTERS, LONGEST_WAIT_MS};
use super::changes::{CHANGED, look_at_those_in_hand};
use super::story::{now_ns, story_of};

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

pub(super) fn each_process_of(story: u32, mut act: impl FnMut(&ProcessControlBlock)) -> bool {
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
