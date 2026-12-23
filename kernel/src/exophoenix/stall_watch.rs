//! Detects a boot CPU stuck in Ring 0 with interrupts off.
//!
//! Such a CPU no longer sees its own timer, so another one has to notice. All tasks run on the
//! BSP; the first AP, otherwise idle, checks every second that the BSP heartbeat moves. After
//! `STALL_CHECKS` checks without progress it sends an NMI, which `cli` does not mask. The NMI
//! returns into [`stalled_entry`] on the stuck task's own stack, where the usual policy applies:
//! kill the task, or halt with a reason (see `task_kill`).
//!
//! A machine with a single CPU has no watcher: the boot log says so.

use crate::arch::x86_64::apic::{ipi, local_apic};
use crate::arch::x86_64::exceptions::ExceptionFrame;
use crate::arch::x86_64::smp::{init::smp_cpu_count, percpu};
use crate::arch::x86_64::terminal::debug_write;
use crate::arch::x86_64::{halt_cpu, idt};
use crate::exophoenix::{ssr, task_kill};
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

const WATCHED_CPU: u32 = 0;
const WATCHER_CPU: u32 = 1;
const CHECK_PERIOD_US: u64 = 1_000_000;
/// A whole system call runs with interrupts off, so the threshold must exceed the longest one.
/// 10 s is also the threshold of the Linux hard lockup detector.
const STALL_CHECKS: u32 = 10;

static ENABLED: AtomicBool = AtomicBool::new(false);
static NMI_PENDING: AtomicBool = AtomicBool::new(false);
static HEARTBEAT: Mutex<Heartbeat> = Mutex::new(Heartbeat::new());

/// Progress of the BSP heartbeat, seen by the watcher.
struct Heartbeat {
    last: Option<u64>,
    /// `None` until the heartbeat moves for the first time.
    unchanged: Option<u32>,
}

impl Heartbeat {
    const fn new() -> Self {
        Self { last: None, unchanged: None }
    }

    /// Records one check. Returns `true` once per stall, when the threshold is reached.
    fn stalled(&mut self, beat: u64) -> bool {
        match self.last.replace(beat) {
            None => {}
            Some(last) if last != beat => self.unchanged = Some(0),
            Some(_) => self.unchanged = self.unchanged.map(|n| n.saturating_add(1)),
        }
        self.unchanged == Some(STALL_CHECKS)
    }
}

/// Starts the watch. Called by the BSP at the end of boot.
pub fn start() {
    if smp_cpu_count() <= WATCHER_CPU {
        debug_write("[ExoPhoenix] un seul cœur : blocages non surveillés\n".as_bytes());
        return;
    }
    ENABLED.store(true, Ordering::Release);
    ipi::send_ipi_wakeup(percpu::per_cpu(WATCHER_CPU as usize).lapic_id as u32);
}

/// Ends the watch: the kernel is about to halt on purpose.
pub fn stop() {
    ENABLED.store(false, Ordering::Release);
}

/// True when `cpu_id` must start its watch timer.
pub fn wants_watcher(cpu_id: u32) -> bool {
    cpu_id == WATCHER_CPU && ENABLED.load(Ordering::Acquire)
}

/// Arms the first check on the current CPU.
pub fn arm_watcher() {
    local_apic::init_timer(idt::VEC_IRQ_TIMER, CHECK_PERIOD_US);
}

/// Timer interrupt of the watcher CPU.
pub fn on_timer() {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    if HEARTBEAT.lock().stalled(ssr::read_kernel_a_heartbeat()) {
        NMI_PENDING.store(true, Ordering::Release);
        ipi::send_ipi_nmi(percpu::per_cpu(WATCHED_CPU as usize).lapic_id as u32);
    }
    local_apic::rearm_timer_us(CHECK_PERIOD_US);
}

/// NMI hook. Returns `true` when the NMI came from the watcher.
pub fn handle_nmi(frame: &mut ExceptionFrame) -> bool {
    if percpu::try_current_cpu_id() != Some(WATCHED_CPU)
        || !NMI_PENDING.swap(false, Ordering::AcqRel)
    {
        return false;
    }
    if frame.from_kernel() {
        // Killing a task from the NMI stack would leave NMIs blocked and that stack in use.
        // Return from the NMI into the task's own stack instead: the kernel has no red zone, and
        // the stack is aligned as after a `call`. Interrupts stay off (only reserved bit 1 set).
        frame.rdi = frame.rip;
        frame.rip = stalled_entry as *const () as u64;
        frame.rsp = (frame.rsp & !0xF) - 8;
        frame.rflags = 0x2;
    }
    true
}

extern "C" fn stalled_entry(rip: u64) -> ! {
    task_kill::kill_faulting_task("blocage, interruptions coupées", rip);
    ipi::broadcast_ipi_panic();
    halt_cpu()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds the same heartbeat `n` times and returns how many times a stall was reported.
    fn repeat(watch: &mut Heartbeat, beat: u64, n: u32) -> usize {
        (0..n).filter(|_| watch.stalled(beat)).count()
    }

    #[test]
    fn moving_heartbeat_is_never_a_stall() {
        let mut watch = Heartbeat::new();
        assert_eq!((0..100).filter(|&beat| watch.stalled(beat)).count(), 0);
    }

    #[test]
    fn frozen_heartbeat_is_reported_once_at_the_threshold() {
        let mut watch = Heartbeat::new();
        assert!(!watch.stalled(1) && !watch.stalled(2));
        assert_eq!(repeat(&mut watch, 2, STALL_CHECKS - 1), 0);
        assert!(watch.stalled(2));
        assert_eq!(repeat(&mut watch, 2, 100), 0);
    }

    #[test]
    fn a_second_stall_is_reported_after_a_recovery() {
        let mut watch = Heartbeat::new();
        assert!(!watch.stalled(1) && !watch.stalled(2));
        assert_eq!(repeat(&mut watch, 2, 50), 1);
        assert!(!watch.stalled(3));
        assert_eq!(repeat(&mut watch, 3, 50), 1);
    }

    #[test]
    fn heartbeat_that_never_started_is_not_a_stall() {
        // Whatever the SSR held before the scheduler timer started.
        let mut watch = Heartbeat::new();
        assert_eq!(repeat(&mut watch, 0xDEAD_BEEF, 100), 0);
    }
}
