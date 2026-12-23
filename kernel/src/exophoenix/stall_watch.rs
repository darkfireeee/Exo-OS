//! Detects a boot CPU stuck in Ring 0 (all tasks run on the BSP).
//!
//! **Interrupts off.** The BSP no longer sees its own timer, so another CPU has to notice. The
//! first AP, otherwise idle, checks every second that the BSP heartbeat moves. After
//! `STALL_CHECKS` checks without progress it sends an NMI, which `cli` does not mask. A machine
//! with a single CPU has no watcher: the boot log says so.
//!
//! **Interrupts on.** The BSP timer still runs and sees one task stay in the kernel for
//! `STALL_TICKS` ticks, without a system call, a context switch or a return to user mode.
//!
//! Either way the interrupt returns into [`stalled_entry`] on the stuck task's own stack, where
//! the usual policy applies: kill the task, or halt with a reason (see `task_kill`). With
//! interrupts on, a task that cannot be killed is reported and left alone, as it may still finish.

use crate::arch::x86_64::apic::{ipi, local_apic};
use crate::arch::x86_64::exceptions::ExceptionFrame;
use crate::arch::x86_64::smp::{init::smp_cpu_count, percpu};
use crate::arch::x86_64::terminal::debug_write;
use crate::arch::x86_64::{halt_cpu, idt, syscall};
use crate::exophoenix::{ssr, task_kill};
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

const WATCHED_CPU: u32 = 0;
const WATCHER_CPU: u32 = 1;
const CHECK_PERIOD_US: u64 = 1_000_000;
/// A whole system call runs with interrupts off, so the threshold must exceed the longest one.
/// 10 s is also the threshold of the Linux hard lockup detector.
const STALL_CHECKS: u32 = 10;
/// The same delay in scheduler ticks.
const STALL_TICKS: u32 = (STALL_CHECKS as u64 * CHECK_PERIOD_US / local_apic::SCHEDULER_TICK_US) as u32;

const DEADLOCK: u64 = 0;
const KERNEL_LOOP: u64 = 1;

static ENABLED: AtomicBool = AtomicBool::new(false);
static NMI_PENDING: AtomicBool = AtomicBool::new(false);
static HEARTBEAT: Mutex<Heartbeat> = Mutex::new(Heartbeat::new());
static KERNEL_STAY: Mutex<KernelStay> = Mutex::new(KernelStay::new());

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

/// What changes as soon as the BSP does something else than one endless piece of kernel code.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Progress {
    task: u64,
    syscalls: u64,
    switches: u64,
}

impl Progress {
    /// `None` when the current CPU is idle.
    fn current() -> Option<Self> {
        let task = task_kill::current_tcb()?;
        (!task.is_idle()).then(|| Self {
            task: core::ptr::from_ref(task) as u64,
            syscalls: syscall::syscall_count(),
            switches: task.switch_count,
        })
    }
}

/// How long the BSP has been in the kernel for the same piece of work.
struct KernelStay {
    work: Option<Progress>,
    ticks: u32,
}

impl KernelStay {
    const fn new() -> Self {
        Self { work: None, ticks: 0 }
    }

    /// Records one tick; `None` when it found the CPU idle or in user mode.
    /// Returns `true` once per stall, when the threshold is reached.
    fn too_long(&mut self, now: Option<Progress>) -> bool {
        if now.is_none() || now != self.work {
            *self = Self { work: now, ticks: 0 };
            return false;
        }
        self.ticks = self.ticks.saturating_add(1);
        self.ticks == STALL_TICKS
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
        return_into_stalled_entry(frame, DEADLOCK);
    }
    true
}

/// Timer interrupt of the BSP, called once it has left its `InterruptScope`.
pub fn on_bsp_tick(frame: &mut ExceptionFrame) {
    let work = if frame.from_kernel() { Progress::current() } else { None };
    if !KERNEL_STAY.lock().too_long(work) {
        return;
    }
    match task_kill::can_kill_current() {
        Ok(()) => return_into_stalled_entry(frame, KERNEL_LOOP),
        Err(reason) => task_kill::report_left_alone(cause(KERNEL_LOOP), frame.rip, reason),
    }
}

/// Makes the interrupt return into [`stalled_entry`] instead of the stuck code.
///
/// Killing the task from the handler would leave NMIs blocked and the interrupt stack in use. The
/// task's own stack is free to use: the kernel has no red zone. It is aligned as after a `call`,
/// and interrupts stay off (only reserved bit 1 of RFLAGS is set).
fn return_into_stalled_entry(frame: &mut ExceptionFrame, kind: u64) {
    frame.rdi = frame.rip;
    frame.rsi = kind;
    frame.rip = stalled_entry as *const () as u64;
    frame.rsp = (frame.rsp & !0xF) - 8;
    frame.rflags = 0x2;
}

fn cause(kind: u64) -> &'static str {
    if kind == DEADLOCK {
        "blocage, interruptions coupées"
    } else {
        "boucle du noyau, interruptions actives"
    }
}

extern "C" fn stalled_entry(rip: u64, kind: u64) -> ! {
    task_kill::kill_faulting_task(cause(kind), rip);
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

    const TASK: Progress = Progress { task: 0x1000, syscalls: 5, switches: 9 };

    /// Ticks spent in the kernel without progress before a report, over `n` ticks.
    fn first_report(busy: &mut KernelStay, n: u32) -> Option<u32> {
        (1..=n).find(|_| busy.too_long(Some(TASK)))
    }

    #[test]
    fn endless_kernel_loop_is_reported_once() {
        let mut busy = KernelStay::new();
        assert_eq!(first_report(&mut busy, STALL_TICKS * 2), Some(STALL_TICKS + 1));
        assert_eq!(first_report(&mut busy, STALL_TICKS * 2), None);
    }

    #[test]
    fn leaving_the_kernel_restarts_the_count() {
        let mut busy = KernelStay::new();
        assert_eq!(first_report(&mut busy, STALL_TICKS), None);
        assert!(!busy.too_long(None));
        assert_eq!(first_report(&mut busy, STALL_TICKS), None);
    }

    #[test]
    fn a_new_system_call_or_switch_is_progress() {
        for next in [
            Progress { syscalls: 6, ..TASK },
            Progress { switches: 10, ..TASK },
            Progress { task: 0x2000, ..TASK },
        ] {
            let mut busy = KernelStay::new();
            assert_eq!(first_report(&mut busy, STALL_TICKS), None);
            assert!(!busy.too_long(Some(next)));
            assert_eq!(first_report(&mut busy, STALL_TICKS), None);
        }
    }

    #[test]
    fn heartbeat_that_never_started_is_not_a_stall() {
        // Whatever the SSR held before the scheduler timer started.
        let mut watch = Heartbeat::new();
        assert_eq!(repeat(&mut watch, 0xDEAD_BEEF, 100), 0);
    }
}
