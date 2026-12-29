//! Detects a processor stuck in the kernel.
//!
//! **Interrupts off.** It no longer sees its own timer, so another one has to notice. All the
//! others soon wait for it to leave the kernel (`kernel_lock.rs`): the first that has seen no sign
//! of life for `STALL_MS` sends it an NMI, which `cli` does not mask. If nobody else can notice, because there is nobody else
//! or because the clocks themselves are stuck, a timer of the board does (`security/exonmi.rs`).
//!
//! **Interrupts on.** Its timer still runs and sees one task stay in the kernel for
//! `STALL_TICKS` ticks, without a system call, a context switch, a piece of a long call or a return to user mode.
//!
//! Either way the interrupt returns into [`stalled_entry`] on the stuck task's own stack, where
//! this work is given up as after a fault (see `recovery`).

use crate::arch::x86_64::apic::{ipi, local_apic};
use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::exceptions::ExceptionFrame;
use crate::arch::x86_64::smp::{init::smp_cpu_count, kernel_lock, percpu};
use crate::arch::x86_64::terminal::debug_write;
use crate::arch::x86_64::halt_cpu;
use crate::arch::x86_64::exceptions::landing::Landing;
use crate::exophoenix::{recovery, task_kill};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

/// Long system calls make room every 2 ms (`scheduler/core/switch/room.rs`): a processor that gives no sign for that long is
/// stuck, or was stopped from outside, with its virtual machine. So it is asked twice: the first NMI only shows that it
/// runs. If it is still in the same piece of work after as long again, this work is given up.
const STALL_MS: u64 = 500;
/// While it waits for a disk, that may have to start.
const DEVICE_MS: u64 = 10_000;
/// A task with its interrupts on is only looked at by the clock of its processor.
const LOOP_MS: u64 = 3_000;
/// The same delay in scheduler ticks.
const STALL_TICKS: u32 = (LOOP_MS * 1_000 / local_apic::SCHEDULER_TICK_US) as u32;

const DEADLOCK: u64 = 0;
const KERNEL_LOOP: u64 = 1;
const NOBODY: u32 = u32::MAX;

static ENABLED: AtomicBool = AtomicBool::new(false);
/// The processor that the NMI on its way is for.
static NMI_TARGET: AtomicU32 = AtomicU32::new(NOBODY);
/// The piece of work that was asked about, plus one, and whether it was asked twice.
static ASKED: AtomicU64 = AtomicU64::new(0);
static IS_SECOND: AtomicBool = AtomicBool::new(false);
static WAITS_FOR_A_DEVICE: [AtomicBool; percpu::MAX_CPUS] = [const { AtomicBool::new(false) }; percpu::MAX_CPUS];

/// Runs a request to a disk: it may take longer than anything else.
pub fn waiting_for_a_device<T>(request: impl FnOnce() -> T) -> T {
    let here = &WAITS_FOR_A_DEVICE[percpu::current_cpu_id() as usize];
    let former = here.swap(true, Ordering::Relaxed);
    let result = request();
    here.store(former, Ordering::Relaxed);
    result
}

pub fn is_waiting_for_a_device(cpu: u32) -> bool {
    WAITS_FOR_A_DEVICE[cpu as usize].load(Ordering::Relaxed)
}

/// Signs that each processor has given by [`still_working`].
static SIGNS: [AtomicU64; percpu::MAX_CPUS] = [const { AtomicU64::new(0) }; percpu::MAX_CPUS];

/// To be said now and then by work that takes long with its interrupts off, and that has an end. Without it, how long is too long
/// would depend on the speed of the machine.
pub fn still_working() {
    let me = percpu::current_cpu_id();
    SIGNS[me as usize].fetch_add(1, Ordering::Relaxed);
    if kernel_lock::owner() == Some(me) {
        kernel_lock::sign_of_life();
    }
}

/// Changes at each sign of this processor.
pub fn signs(cpu: usize) -> u64 {
    SIGNS[cpu].load(Ordering::Relaxed)
}

/// What was given up may have been waiting.
pub fn no_longer_waiting() {
    WAITS_FOR_A_DEVICE[percpu::current_cpu_id() as usize].store(false, Ordering::Relaxed);
}
static KERNEL_STAY: [Mutex<KernelStay>; percpu::MAX_CPUS] = [const { Mutex::new(KernelStay::new()) }; percpu::MAX_CPUS];

/// What changes as soon as a processor does something else than one endless piece of kernel code.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Progress {
    task: u64,
    syscalls: u64,
    switches: u64,
    /// A long system call goes on, and lets the others in.
    rooms: u64,
}

impl Progress {
    /// `None` when the current CPU is idle.
    fn current() -> Option<Self> {
        let task = task_kill::current_tcb()?;
        (!task.is_idle()).then(|| Self {
            task: core::ptr::from_ref(task) as u64,
            syscalls: crate::syscall::dispatch::stats::calls_here(),
            switches: task.switch_count,
            rooms: crate::scheduler::stats::per_cpu::rooms(percpu::current_cpu_id() as usize),
        })
    }
}

/// How long a processor has been in the kernel for the same piece of work.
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

/// Starts the watch. Called by the first processor at the end of boot.
pub fn start() {
    let has_a_timer = crate::security::exonmi::start();
    if smp_cpu_count() <= 1 && !has_a_timer {
        debug_write("[ExoPhoenix] un seul cœur et pas de compteur HPET : blocages non surveillés\n".as_bytes());
        return;
    }
    ENABLED.store(true, Ordering::Release);
}

pub fn is_on() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Ends the watch: the kernel is about to halt on purpose.
pub fn stop() {
    ENABLED.store(false, Ordering::Release);
}

/// Called again and again by a processor that waits since `since` (TSC) for the one in the kernel.
#[inline]
pub fn check_owner(since: u64) {
    if kernel_lock::silence(since) < tsc::tsc_ms_to_cycles(STALL_MS) || !ENABLED.load(Ordering::Acquire) {
        return;
    }
    // Whoever waits may do so for ever because of the code that waits, that nobody else looks at meanwhile.
    super::vote::something_has_failed();
    if let Some(cpu) = kernel_lock::who_is_inside() {
        let is_for_a_device = is_waiting_for_a_device(cpu);
        if is_for_a_device && kernel_lock::silence(since) < tsc::tsc_ms_to_cycles(DEVICE_MS) {
            return;
        }
        let work = u64::from(kernel_lock::stay()) + 1;
        IS_SECOND.store(ASKED.swap(work, Ordering::AcqRel) == work, Ordering::Release);
        // The next one, if this is not enough, in `STALL_MS`.
        kernel_lock::sign_of_life();
        NMI_TARGET.store(cpu, Ordering::Release);
        ipi::send_ipi_nmi(percpu::per_cpu(cpu as usize).lapic_id as u32);
    } else {
        kernel_lock::reopen();
    }
}

/// NMI hook. Returns `true` when the NMI came from [`check_owner`].
pub fn handle_nmi(frame: &mut ExceptionFrame) -> bool {
    let Some(me) = percpu::try_current_cpu_id() else { return false };
    if NMI_TARGET.compare_exchange(me, NOBODY, Ordering::AcqRel, Ordering::Relaxed).is_err() {
        return false;
    }
    // It runs. It may have left the kernel in the meantime.
    if IS_SECOND.load(Ordering::Acquire) && (kernel_lock::owner() == Some(me) || kernel_lock::is_sharing(me)) {
        if frame.from_kernel() {
            return_into_stalled_entry(frame, DEADLOCK);
        } else {
            kernel_lock::say_goodbye();
        }
    }
    true
}

/// For an NMI that has found this processor stuck: what it has interrupted does not go on.
pub fn give_up_what_was_interrupted(frame: &mut ExceptionFrame) {
    return_into_stalled_entry(frame, DEADLOCK);
}

/// Timer interrupt of the processor `cpu`, called once it has left its `InterruptScope`.
pub fn on_tick(cpu: u32, frame: &mut ExceptionFrame) {
    let has_the_kernel = kernel_lock::owner() == Some(cpu);
    if has_the_kernel {
        kernel_lock::sign_of_life();
    }
    let work = if frame.from_kernel() { Progress::current() } else { None };
    if !KERNEL_STAY[cpu as usize].lock().too_long(work) {
        return;
    }
    return_into_stalled_entry(frame, KERNEL_LOOP);
}

/// Makes the interrupt return into [`stalled_entry`] instead of the stuck code.
///
/// Giving up its work from the handler would leave NMIs blocked and the interrupt stack in use. The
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
    // SAFETY: interrupts are off, and the stuck code does not come back. What it has interrupted is where it was.
    let reason = unsafe { recovery::give_up(recovery::Fault { is_stuck: true, ..recovery::Fault::new(cause(kind), rip) }, Landing::current()) };
    task_kill::report_halt(cause(kind), rip, reason);
    ipi::broadcast_ipi_panic();
    halt_cpu()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TASK: Progress = Progress { task: 0x1000, syscalls: 5, switches: 9, rooms: 2 };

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
            Progress { rooms: 3, ..TASK },
            Progress { task: 0x2000, ..TASK },
        ] {
            let mut busy = KernelStay::new();
            assert_eq!(first_report(&mut busy, STALL_TICKS), None);
            assert!(!busy.too_long(Some(next)));
            assert_eq!(first_report(&mut busy, STALL_TICKS), None);
        }
    }
}
