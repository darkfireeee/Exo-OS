// kernel/src/process/thread/join.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// pthread_join / thread_join — waiting for thread termination (futex-based)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Mechanism:
//   • ProcessThread::join_done: AtomicBool indicating completion.
//   • Joiner: poll join_done. If false -> wait via wait_queue.
//   • Terminated thread: sets join_result + join_done=true + wake_all.
//
// join() is CONSIDERED INTERRUPTIBLE by signals.
// ═══════════════════════════════════════════════════════════════════════════════

use crate::scheduler::sync::wait_queue::WaitQueue;

/// Join table: one WaitQueue for all possible TIDs.
/// Used by do_exit_thread() to wake joiners.
static JOIN_WAIT: WaitQueue = WaitQueue::new();

/// Wakes all joiners of a thread (called by do_exit_thread).
pub fn wake_joiners() {
    JOIN_WAIT.notify_all();
}
