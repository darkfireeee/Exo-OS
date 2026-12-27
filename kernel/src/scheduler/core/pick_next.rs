//! Which thread comes next on this processor: a fixed priority first, then the fair share, then nobody.

use super::preempt::assert_preempt_disabled;
use super::runqueue::PerCpuRunQueue;
use super::task::{TaskState, ThreadControlBlock};
use core::ptr::NonNull;

/// Takes the next thread out of the queue. The idle thread of the processor if no other one is ready, `None` before it
/// has one.
///
/// # Safety
/// `rq` is the queue of the calling processor, and preemption is off.
#[inline(always)]
pub unsafe fn pick_next_task(rq: &mut PerCpuRunQueue) -> Option<NonNull<ThreadControlBlock>> {
    assert_preempt_disabled();
    // One that is not ready any more may still be there for an instant: it leaves the queue, and is not chosen.
    for _ in 0..rq.nr_running_usize() + 32 {
        let next = rq.pick_next()?;
        // SAFETY: a queued thread is alive, and so is the idle one.
        let thread = unsafe { next.as_ref() };
        if thread.is_idle() || thread.state() == TaskState::Runnable {
            return Some(next);
        }
    }
    None
}
