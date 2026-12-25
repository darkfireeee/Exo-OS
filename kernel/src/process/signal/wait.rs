//! signal/wait.rs — Calls that wait for a signal, or change the mask for their duration.

use core::sync::atomic::Ordering;

use super::delivery::{rt_mask_from_signal_mask, sync_pending_after_unblock, NON_BLOCKABLE};
use super::queue::SigInfo;
use crate::process::core::pcb::ProcessControlBlock;
use crate::process::core::tcb::ProcessThread;
use crate::scheduler::timer::{monotonic_ns, sleep::sleep_ns_if};

/// No mask to give back. A real mask never holds `SIGKILL`.
pub const NO_SAVED_MASK: u64 = u64::MAX;
/// Signals for another thread of the process do not wake the caller: it looks again this often.
const LOOK_AGAIN_NS: u64 = 10_000_000;

/// Signals waiting for this thread, blocked ones included.
fn waiting(thread: &ProcessThread) -> u64 {
    let standard = thread.sig_queue.pending.load(Ordering::Acquire);
    standard | (thread.rt_sig_queue.pending_mask.load(Ordering::Acquire) & 0xFFFF_FFFF) << 31
}

/// Another mask until the end of a call. If a signal comes that only this mask lets in, its
/// handler runs first, and the former mask comes back when it returns.
pub struct TemporaryMask<'a> {
    thread: &'a ProcessThread,
    before: u64,
}

impl<'a> TemporaryMask<'a> {
    pub fn enter(thread: &'a ProcessThread, mask: u64) -> Self {
        let mask = mask & !NON_BLOCKABLE;
        let before = thread.sched_tcb.signal_mask.swap(mask, Ordering::AcqRel);
        sync_pending_after_unblock(thread, mask);
        Self { thread, before }
    }
}

impl Drop for TemporaryMask<'_> {
    fn drop(&mut self) {
        let mask = &self.thread.sched_tcb.signal_mask;
        if waiting(self.thread) & !mask.load(Ordering::Acquire) != 0 {
            self.thread.saved_mask.store(self.before, Ordering::Release);
        } else {
            mask.store(self.before, Ordering::Release);
            sync_pending_after_unblock(self.thread, self.before);
        }
    }
}

/// Takes the mask that has to come back after the next handler, if a call left one.
pub fn take_saved_mask(thread: &ProcessThread) -> Option<u64> {
    let saved = thread.saved_mask.swap(NO_SAVED_MASK, Ordering::AcqRel);
    (saved != NO_SAVED_MASK).then_some(saved)
}

/// Signals of the process that are waiting, for `sigpending`.
pub fn pending(process: &ProcessControlBlock) -> u64 {
    let mut found = 0;
    // SAFETY: the threads of the current process are alive.
    process.for_each_thread_ptr(|thread| found |= waiting(unsafe { &*thread }));
    found
}

/// Takes one signal of `wanted`, sent to any thread of the process.
pub fn take(process: &ProcessControlBlock, wanted: u64) -> Option<(u8, SigInfo)> {
    let others = !(wanted & !NON_BLOCKABLE);
    let mut taken = None;
    process.for_each_thread_ptr(|thread| {
        // SAFETY: as above.
        let thread = unsafe { &*thread };
        if taken.is_none() {
            taken = thread.sig_queue.dequeue(others).or_else(|| thread.rt_sig_queue.dequeue(rt_mask_from_signal_mask(others)));
        }
    });
    taken
}

#[derive(Debug, PartialEq, Eq)]
pub enum WaitEnd {
    TimedOut,
    /// Another signal came, whose handler has to run.
    Interrupted,
}

/// Waits for a signal of `wanted`, until `deadline` on the monotonic clock if there is one.
pub fn wait_for(process: &ProcessControlBlock, wanted: u64, deadline: Option<u64>) -> Result<(u8, SigInfo), WaitEnd> {
    loop {
        if let Some(signal) = take(process, wanted) {
            return Ok(signal);
        }
        let left = deadline.map_or(LOOK_AGAIN_NS, |end| end.saturating_sub(monotonic_ns()).min(LOOK_AGAIN_NS));
        if left == 0 {
            return Err(WaitEnd::TimedOut);
        }
        if !sleep_ns_if(left, || pending(process) & wanted == 0) {
            return take(process, wanted).ok_or(WaitEnd::Interrupted);
        }
    }
}

/// Waits until a signal has to be delivered to this thread.
pub fn wait_for_delivery(thread: &ProcessThread) {
    let nothing_yet = || waiting(thread) & !thread.sched_tcb.signal_mask.load(Ordering::Acquire) == 0;
    while nothing_yet() {
        let _ = sleep_ns_if(1_000_000_000, nothing_yet);
    }
}
