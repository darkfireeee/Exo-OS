//! After a fault of the kernel, its work is given up, and everything else goes on.
//!
//! Whoever was at work is not the one to blame: the program that made the system call goes on as well. It is told that the call
//! has failed, or makes it once more if that changes nothing. An interrupt goes back to what it has interrupted. A thread
//! of the kernel starts again from its beginning. Only a program that brings the kernel to a fault again and again is ended.
//!
//! What a piece of work leaves behind when it stops anywhere:
//!
//! - its locks, and its places in the lines of those who wait: `scheduler/sync/held.rs` knows them all;
//! - what these locks protect, maybe in the middle of a change: the queues of threads are made again from the threads
//!   themselves ([`runqueue::make_again`]);
//! - the change of thread that it was about to make ([`switch::undo_switch`]);
//! - the interrupt that it has not acknowledged, the next tick of the clock that it has not asked for;
//! - memory that nobody gives back: a few pages, that are lost.
//!
//! Where a lock was cut, what it protects can be made again from somewhere else, for some of them: the thread whose work was
//! given up does it before anything else ([`make_whole`]).
//!
//! The code comes first: if it was damaged, it is repaired (`vote.rs`) before anybody runs it again.
//!
//! A fault in the middle of all this gives the recovery itself up, and the next one does without the step that has brought it
//! ([`AtWork`]).
//!
//! [`runqueue::make_again`]: crate::scheduler::core::runqueue::make_again
//! [`switch::undo_switch`]: crate::scheduler::core::switch::undo_switch

use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::calls::{choose, far_of, one_more, undo, Call, Next, TOO_MANY};
use super::{doors, handoff, spare, stall_watch, vote};
use super::task_kill::{self, HaltReason};
use crate::arch::x86_64::exceptions::cpu_faults::df_debug_field;
use crate::arch::x86_64::exceptions::{exception_return_to_user, ExceptionFrame};
use crate::arch::x86_64::exceptions::landing::{self, Landing};
use crate::arch::x86_64::smp::{init::smp_cpu_count, kernel_lock, percpu};
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::arch::x86_64::terminal::debug_write;
use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::apic;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::memory::virt::address_space::{tlb, UserAddressSpace};
use crate::memory::virt::mmap::end_of_munmap;
use crate::process::core::pcb::ProcessControlBlock;
use crate::process::core::pid::{Pid, Tid};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::core::tcb::{ProcessThread, KSTACK_SIZE};
use crate::process::lifecycle::{create, next_program};
use crate::scheduler::core::task::{CpuId, ThreadControlBlock};
use crate::scheduler::core::{preempt, runqueue, switch};
use crate::scheduler::sync::held;
use crate::scheduler::timer;
use crate::syscall::numbers::*;
use crate::syscall::progress::Far;

/// "GIVE" in the ledger; data = pid.
const LEDGER_TAG_GIVEN_UP: u64 = 0x4749_5645;

/// And from this one on, nothing has helped.
const HOPELESS: u64 = 12;

/// The recoveries that a processor has begun, since the last one that has reached its end.
struct AtWork {
    count: AtomicU32,
    /// The step that it is at, as a bit, and those that have brought a fault themselves: they are not tried again.
    step: AtomicU32,
    skipped: AtomicU32,
    /// Where the first one was going back to.
    target: AtomicU64,
}

static AT_WORK: [AtWork; percpu::MAX_CPUS] =
    [const { AtWork { count: AtomicU32::new(0), step: AtomicU32::new(0), skipped: AtomicU32::new(0), target: AtomicU64::new(0) } }; percpu::MAX_CPUS];
/// From this one on, only a halt is left: more than there are steps.
const LAST_ONE: u32 = 14;

/// The faults of all the processors, whether something was done about them or not: a recovery that starts again and again helps
/// nobody.
struct Storm {
    /// When the first one of this period came (TSC).
    since: AtomicU64,
    count: AtomicU32,
}

static STORM: Storm = Storm::new();
const STORM_MS: u64 = 2_000;
/// So many of them in [`STORM_MS`]: only another kernel can help.
const STORM_FAULTS: u32 = 60;
/// Processors that were stuck, for a second each time: whatever holds them is still there.
static STUCK: Storm = Storm::new();
const STUCK_MS: u64 = 20_000;
const STUCK_FAULTS: u32 = 5;

/// Faults of the same instruction, whoever comes there: something that it uses is damaged, and stays so.
static PLACE: (AtomicU64, Storm) = (AtomicU64::new(0), Storm::new());
const PLACE_MS: u64 = 10_000;
const PLACE_FAULTS: u32 = 10;

/// Counts one more. Whether nothing can be done here any more.
fn is_hopeless(fault: &Fault, now: u64) -> bool {
    let period = tsc::tsc_ms_to_cycles;
    let (place, there) = &PLACE;
    if place.swap(fault.rip, Ordering::Relaxed) != fault.rip {
        there.count.store(0, Ordering::Relaxed);
    }
    let is_a_storm = STORM.is_there(now, period(STORM_MS), STORM_FAULTS);
    let is_always_there = !fault.is_stuck && there.is_there(now, period(PLACE_MS), PLACE_FAULTS);
    let is_always_stuck = fault.is_stuck && STUCK.is_there(now, period(STUCK_MS), STUCK_FAULTS);
    is_a_storm || is_always_there || is_always_stuck
}

impl Storm {
    const fn new() -> Self {
        Self { since: AtomicU64::new(0), count: AtomicU32::new(0) }
    }

    /// Counts one more. `true` if there are more than `most` in a `period`.
    fn is_there(&self, now: u64, period: u64, most: u32) -> bool {
        if now.wrapping_sub(self.since.load(Ordering::Relaxed)) > period {
            self.since.store(now, Ordering::Relaxed);
            self.count.store(0, Ordering::Relaxed);
        }
        self.count.fetch_add(1, Ordering::Relaxed) >= most
    }
}

/// What a recovery can do without, if it has to.
#[derive(Clone, Copy)]
enum Step {
    Locks,
    Change,
    Interrupts,
    Door,
    /// Processors that a switch of ExoPhoenix has stopped.
    Switch,
    Addresses,
    Sleep,
    Queues,
    Sleepers,
    Wake,
    /// To look at the program, and at its call. Without it, the program is ended.
    Look,
    Ledger,
}

impl AtWork {
    fn has_failed(&self, step: Step) -> bool {
        self.skipped.load(Ordering::Relaxed) & 1 << step as u32 != 0
    }

    /// Runs a step, unless it has brought a fault before.
    fn run<T>(&self, step: Step, work: impl FnOnce() -> T) -> Option<T> {
        if self.has_failed(step) {
            return None;
        }
        self.step.store(1 << step as u32, Ordering::Release);
        let result = work();
        self.step.store(0, Ordering::Release);
        Some(result)
    }

    /// One more. Returns how many there were before.
    fn begin(&self) -> u32 {
        self.skipped.fetch_or(self.step.swap(0, Ordering::AcqRel), Ordering::AcqRel);
        self.count.fetch_add(1, Ordering::AcqRel)
    }

    fn end(&self) {
        self.skipped.store(0, Ordering::Relaxed);
        self.count.store(0, Ordering::Release);
    }
}
static GIVEN_UP: AtomicU32 = AtomicU32::new(0);

/// How many pieces of work were given up since the start.
pub fn count() -> u32 {
    GIVEN_UP.load(Ordering::Relaxed)
}

/// What has gone wrong, and where.
#[derive(Clone, Copy)]
pub struct Fault {
    pub cause: &'static str,
    pub rip: u64,
    /// The kernel was still on the stack of the program, or on it again: between `syscall` and the first register that it stores,
    /// or after the last one that it has given back.
    pub is_outside: bool,
    /// Nothing has failed: this work has no end.
    pub is_stuck: bool,
    /// Where all that the processor had is, if it was an exception. Not a copy: `memcpy` may be what is damaged, and nothing is
    /// repaired yet.
    pub registers: Option<NonNull<ExceptionFrame>>,
}

impl Fault {
    pub fn new(cause: &'static str, rip: u64) -> Self {
        Self { cause, rip, is_outside: false, is_stuck: false, registers: None }
    }

    /// That of an exception of the kernel.
    pub fn at(cause: &'static str, frame: &ExceptionFrame) -> Self {
        Self { cause, rip: frame.rip, is_outside: frame.from_kernel() && frame.rsp >> 63 == 0, is_stuck: false, registers: Some(NonNull::from(frame)) }
    }
}

/// Gives up what this processor does, after a fault of the kernel. `landing`: where to go back, `None` if what is
/// given up is no interrupt nor exception. Returns only if nothing can go on, and why.
///
/// # Safety
/// Interrupts are off. Nothing that runs on the stack of the current thread since `landing` will run again.
pub unsafe fn give_up(mut fault: Fault, landing: Option<&'static mut Landing>) -> HaltReason {
    if super::heritage::is_at_work() {
        // This kernel is leaving: only what it was writing is given up.
        super::heritage::say_that_it_is_cut(fault.cause, fault.rip);
        super::spare::take_over();
    }
    // Before anything else, that may need them. This function never returns to one that has the former guard.
    crate::security::stack_protector::mend();
    // Another watch may be about to find this processor stuck as well, in what comes next.
    stall_watch::still_working();
    if is_hopeless(&fault, tsc::read_tsc()) {
        return HaltReason::Hopeless;
    }
    let Some(repaired) = vote::repair() else { return HaltReason::CodeUnrepairable };
    let repaired = repaired + vote::found();
    if !held::tracking_enabled() {
        return HaltReason::NoUserTask;
    }
    let Some(cpu) = percpu::mend_number() else { return HaltReason::NoUserTask };
    // SAFETY: the queue of this processor, that nobody else changes: only read.
    unsafe {
        let queue = runqueue::run_queue(CpuId(cpu as u32)).current.map_or(0, |thread| thread.as_ptr() as u64);
        percpu::mend_current(cpu, queue);
    }
    let at_work = &AT_WORK[cpu];
    let failed = at_work.begin();
    if failed >= LAST_ONE {
        return HaltReason::AlreadyDying;
    }
    // What a fault of the recovery has interrupted is the recovery before.
    // SAFETY: caller's contract, for the first one.
    let landing = if failed == 0 { landing } else { unsafe { Landing::from_address(at_work.target.load(Ordering::Relaxed)) } };
    let note = |landing: &Option<&'static mut Landing>| at_work.target.store(Landing::address(landing), Ordering::Relaxed);
    note(&landing);
    // No lock can be taken before this.
    // SAFETY: caller's contract. The current thread is alive.
    at_work.run(Step::Locks, || unsafe {
        if let Some(thread) = switch::current_thread_raw().as_ref() {
            held::mend(thread.held_list, thread.is_idle());
        }
    });
    // The fault may have cut a user copy short: close its SMAP window.
    // SAFETY: Ring 0.
    unsafe { crate::memory::protection::smap::clac() };

    // SAFETY: caller's contract: from here on, the work that is given up does not run any more.
    let undone = at_work.run(Step::Change, || unsafe { switch::undo_switch() }).flatten();
    // The registers of the thread that was about to leave are its own again.
    // SAFETY: as above.
    let mut landing = if undone == Some(true) { unsafe { Landing::current() } } else { landing };
    // SAFETY: the current thread is alive, and runs here.
    let Some(thread) = (unsafe { switch::current_thread_raw().as_mut() }) else { return HaltReason::NoUserTask };
    let in_a_row = if failed == 0 { one_more(&mut thread.faults, timer::monotonic_ns()) } else { 1 };
    // A thread of the kernel waits longer and longer instead, and the others go on without it.
    if in_a_row >= HOPELESS && (!thread.is_kthread() || thread.is_idle()) {
        return HaltReason::Hopeless;
    }
    // The top of its stack, where its registers are: one of the two that say it may be damaged.
    let (here, top) = (core::ptr::from_ref(&fault) as u64, thread.kstack_top());
    if percpu::kernel_rsp() != top && (top.wrapping_sub(KSTACK_SIZE as u64)..top).contains(&here) {
        // SAFETY: the stack of this thread, that this function runs on.
        unsafe { percpu::set_kernel_rsp(top) };
    }
    // A program whose registers were on their way has them again. Not if an instruction was wrong, that may have moved them, but one
    // that has failed itself: it has changed nothing.
    let is_right = |registers: &ExceptionFrame| repaired == 0 || repaired == 1 && vote::was_damaged_at(registers.rip);
    // SAFETY: the exception of this fault is not over: its registers are still on the stack.
    let registers = fault.registers.map(|registers| unsafe { registers.as_ref() }).filter(|registers| landing.is_none() && failed == 0 && registers.from_kernel() && is_right(registers));
    if let Some(registers) = registers.filter(|_| !thread.is_kthread() && !thread.is_idle()) {
        // SAFETY: caller's contract. The program of this thread is the only one that this processor had.
        if let Some(interrupted) = unsafe { doors::put_back(registers, thread) } {
            (fault.is_outside, landing) = (false, interrupted);
        }
    }
    // What this interrupt has interrupted in the kernel brings the fault back each time: it is given up as well.
    if in_a_row >= TOO_MANY - 1 {
        // SAFETY: as above.
        landing = unsafe { Landing::in_a_program(landing) };
    }
    note(&landing);
    // What an interrupt has interrupted in the kernel goes on with what it has.
    let goes_on_inside = landing.as_ref().is_some_and(|landing| landing.frame.from_kernel() && landing.was_inside != 0);
    let (mark, depth, irq_depth) = landing.as_ref().map_or((0, 0, 0), |landing| (landing.held_end, landing.preempt_depth as i32, landing.irq_depth));
    // SAFETY: as above.
    let locks = unsafe {
        // Each of them is struck out before it is given back: one that brings a fault is not tried again.
        let locks = held::give_back_since(mark);
        preempt::set_depth(depth);
        percpu::set_irq_depth(irq_depth);
        percpu::set_landing(Landing::address(&landing));
        locks
    };
    at_work.run(Step::Interrupts, || {
        // The fault may have come before the handler had said anything: neither that it runs, nor that it has seen the interrupt.
        // One that nobody acknowledges keeps the clock out for ever.
        apic::end_all_in_service();
        apic::local_apic::rearm_scheduler_timer_tick();
    });
    at_work.run(Step::Door, kernel_lock::settle);
    stall_watch::no_longer_waiting();
    if !goes_on_inside {
        kernel_lock::be_alone();
        kernel_lock::kernel_lock_enter();
        at_work.run(Step::Switch, || handoff::end_what_was_cut(core::ptr::from_ref(&*thread) as u64));
        // Pages that were being taken away may still be known by some processors: whoever comes next at these addresses would find
        // what was there before.
        // SAFETY: alone in the kernel. Forgetting addresses is always allowed.
        at_work.run(Step::Addresses, || unsafe { tlb::shootdown_sync(tlb::TlbFlushType::Global, smp_cpu_count()) });
        // It was about to sleep, maybe.
        at_work.run(Step::Sleep, || timer::sleep::cancel_sleep_timer_for_tcb(thread));
        // SAFETY: alone in the kernel, without any lock.
        unsafe {
            switch::stay(thread);
            at_work.run(Step::Queues, || runqueue::make_again(all_threads));
            at_work.run(Step::Sleepers, || timer::sleep::all_look_again(smp_cpu_count() as usize, all_threads));
        }
        // What was given up may have been about to wake somebody: they all look again at what they wait for.
        at_work.run(Step::Wake, || crate::syscall::fs_bridge::notify_io_event(None));
    }
    let is_program = !thread.is_kthread() && !thread.is_idle();

    let own = is_program.then(|| own_records(thread)).flatten();
    let call = landing::current_call();
    let next = match (&landing, &own) {
        (Some(landing), _) if landing.frame.from_kernel() => Next::GoBack,
        (_, None) if is_program => return HaltReason::NoUserTask,
        (None, None) => Next::Restart,
        (_, Some((own, _))) if own.is_leaving() => Next::Bury,
        (_, Some((_, pcb))) if at_work.has_failed(Step::Look) && pcb.pid != Pid::INIT => Next::End,
        (_, own) => match at_work.run(Step::Look, || {
            // SAFETY: the registers of a program that is in a system call are at the top of its stack.
            let is_whole = landing.is_some() || !fault.is_outside && unsafe { (*call).is_whole() };
            let stopped = (landing.is_none() && is_whole).then(|| {
                // SAFETY: as above.
                let (number, was_over) = unsafe { ((*call).rax, (*call).is_over()) };
                // SAFETY: alone in the kernel: this is no interrupt.
                let is_undone = !was_over && own.as_ref().is_some_and(|(own, pcb)| unsafe { undo(call, own, pcb) });
                // SAFETY: as above.
                let (is_over, far) = unsafe { ((*call).is_over(), own.as_ref().map_or(Far::Unknown, |(own, _)| far_of(&*call, own))) };
                let becomes = own.as_ref().is_some_and(|(_, pcb)| next_program::is_under_way(pcb));
                Call { number, is_over, has_waited: undone.is_some(), is_undone, far, becomes }
            });
            // SAFETY: the memory of the current process, that is alive.
            if let Some(memory) = own.as_ref().and_then(|(_, pcb)| unsafe { pcb.address_space_ptr().cast::<UserAddressSpace>().as_ref() }) {
                memory.mend();
                end_of_munmap(memory);
            }
            Some(match choose(stopped, in_a_row) {
                // Its registers were being stored, or it has none yet: nothing says how it could go on.
                _ if !is_whole => if own.as_ref().is_some_and(|(_, pcb)| pcb.pid == Pid::INIT) { return None } else { Next::End },
                // Without it, there is no system.
                Next::End if own.as_ref().is_some_and(|(_, pcb)| pcb.pid == Pid::INIT) => if landing.is_some() { Next::GoBack } else { Next::Fail },
                next => next,
            })
        }) {
            Some(Some(next)) => next,
            Some(None) => return HaltReason::Hopeless,
            // It is the first one of all the programs: it goes on with what there is.
            None => Next::Fail,
        },
    };
    if next == Next::End && in_a_row >= TOO_MANY && spare::may_be_asked() {
        // What brings the fault back each time is what the kernel has, and not what the program does: another kernel has it anew.
        return HaltReason::Hopeless;
    }
    // SAFETY: only read. A program that is not in a call has its last one there.
    let number = if is_program && landing.is_none() { Some(unsafe { (*call).rax }) } else { None };
    report(fault, thread.pid.0, Given { repaired, locks, number, failed }, next);
    GIVEN_UP.fetch_add(1, Ordering::Relaxed);
    if !goes_on_inside {
        let given_up = crate::security::exoledger::ActionTag::Custom { tag: LEDGER_TAG_GIVEN_UP, data: u64::from(thread.pid.0) };
        at_work.run(Step::Ledger, || crate::security::exoledger::exo_ledger_append(given_up));
    }
    at_work.end();

    // This may be the stack for double faults: the rest is done on that of the thread, where nothing is left.
    // SAFETY: caller's contract.
    unsafe {
        match (next, landing) {
            (Next::End, _) => landing::run_below(call, end),
            (Next::Bury, _) => landing::run_below(call, bury),
            (Next::Become, _) => landing::run_below(call, become_the_next),
            (_, Some(landing)) => landing::run_below(landing, end_of_interrupt),
            (Next::Restart, None) => restart(thread, in_a_row),
            (_, None) => {
                match next {
                    // `syscall` is two bytes long.
                    Next::Again => (*call).rcx -= 2,
                    Next::Fail => (*call).rax = EIO as u64,
                    Next::Give(result) => (*call).rax = result,
                    _ => {}
                }
                // If a fault comes in what is left to do, this is what the program gets.
                (*call).set_over();
                landing::run_below(call, end_of_call)
            }
        }
    }
}

/// # Safety
/// `landing` is where this processor goes back, and nothing below it is needed any more.
unsafe extern "C" fn end_of_interrupt(landing: *mut Landing) -> ! {
    // SAFETY: caller's contract.
    unsafe {
        // Work of the kernel that goes on has its locks, and an interrupt changes nothing of what is made again.
        if (*landing).was_inside == 0 {
            make_whole();
        }
        if (*landing).frame.from_userspace() {
            exception_return_to_user(&mut (*landing).frame);
        }
        if (*landing).was_inside == 0 {
            kernel_lock::kernel_lock_leave();
        }
        landing::go_back(landing)
    }
}

/// The rest of a system call that was given up.
///
/// # Safety
/// `frame` has the registers of the program of the current thread, and nothing below them is needed any more.
unsafe extern "C" fn end_of_call(frame: *mut SyscallFrame) -> ! {
    make_whole();
    // SAFETY: caller's contract.
    unsafe {
        crate::syscall::dispatch::post_dispatch(&mut *frame);
        crate::arch::x86_64::syscall::prepare_return(&mut *frame);
        landing::go_back_to_program(frame)
    }
}

/// The rest of an `execve` that has no former program to go back to.
///
/// # Safety
/// As for [`end_of_call`].
unsafe extern "C" fn become_the_next(call: *mut SyscallFrame) -> ! {
    // SAFETY: caller's contract.
    unsafe {
        crate::syscall::dispatch::finish_execve(&mut *call);
        end_of_call(call)
    }
}

/// Ends the current program.
///
/// # Safety
/// Nothing of what it did is needed any more, and the processor is alone in the kernel.
unsafe extern "C" fn end(_call: *mut SyscallFrame) -> ! {
    make_whole();
    // SAFETY: caller's contract.
    if let Some((own, pcb)) = unsafe { switch::current_thread_raw().as_ref() }.and_then(own_records) {
        next_program::forget(pcb);
        // SAFETY: as above.
        unsafe { task_kill::end_program(own, pcb) };
    }
    unreachable!("a program that is over goes on")
}

/// # Safety
/// As for [`end`].
unsafe extern "C" fn bury(_call: *mut SyscallFrame) -> ! {
    make_whole();
    // SAFETY: caller's contract.
    match unsafe { switch::current_thread_raw().as_ref() }.and_then(own_records) {
        Some((own, pcb)) => crate::process::lifecycle::exit::bury(own, pcb),
        None => unreachable!("its records stay until its parent collects it"),
    }
}

/// When an idle processor looks at the threads again (TSC).
static NEXT_LOOK: AtomicU64 = AtomicU64::new(0);
const LOOK_MS: u64 = 250;

/// For a processor that has nothing to do, with its interrupts off: looks after threads that everybody has forgotten
/// (`runqueue::find_the_lost`). Now and then, one processor at a time.
pub fn look_after_the_threads() {
    let (now, next) = (tsc::read_tsc(), NEXT_LOOK.load(Ordering::Relaxed));
    if now < next || NEXT_LOOK.compare_exchange(next, now + tsc::tsc_ms_to_cycles(LOOK_MS), Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    kernel_lock::kernel_lock_enter();
    // SAFETY: alone in the kernel, without any lock.
    if held::tracking_enabled() && unsafe { runqueue::find_the_lost(all_threads) } {
        debug_write("\n[ExoPhoenix] des tâches n'étaient plus dans aucune file : remises\n".as_bytes());
    }
    if timer::sleep::is_somebody_late(all_threads) {
        debug_write("\n[ExoPhoenix] des minuteries étaient perdues : refaites\n".as_bytes());
        timer::hrtimer::make_again(smp_cpu_count() as usize, all_threads);
    }
    kernel_lock::kernel_lock_leave();
}

/// Gives each thread to `f`.
pub(super) fn all_threads(f: &mut dyn FnMut(NonNull<ThreadControlBlock>)) {
    PROCESS_REGISTRY.for_each(|pcb| {
        pcb.for_each_thread_ptr(|thread| {
            // SAFETY: those that a process has are alive.
            if let Some(tcb) = unsafe { thread.as_ref() }.and_then(|thread| NonNull::new(thread.tcb_ptr())) {
                f(tcb);
            }
        });
    });
    create::for_each_kthread(f);
}

type Records = (&'static mut ProcessThread, &'static ProcessControlBlock);

/// What `process/` knows of this thread.
fn own_records(thread: &ThreadControlBlock) -> Option<Records> {
    let pcb = PROCESS_REGISTRY.find_by_pid(Pid(thread.pid.0))?;
    // SAFETY: a thread of this process, that runs here: both stay as long as it does.
    unsafe {
        let own = pcb.find_thread_by_tid(Tid(thread.tid as u32)).as_mut()?;
        Some((own, &*core::ptr::from_ref(pcb)))
    }
}

/// Starts a thread of the kernel again, on its stack.
///
/// # Safety
/// The current thread is this one, and nothing that is on its stack is needed any more.
unsafe fn restart(thread: &mut ThreadControlBlock, in_a_row: u64) -> HaltReason {
    make_whole();
    if thread.is_idle() {
        kernel_lock::kernel_lock_leave();
        // SAFETY: caller's contract.
        unsafe { crate::arch::x86_64::restart_idle() }
    }
    let Some((stack_top, [entry, argument])) = create::start_of(thread) else { return HaltReason::NoUserTask };
    // SAFETY: caller's contract. What `create_kthread` has put there, for a thread that is alone in the kernel as well.
    unsafe {
        if in_a_row < TOO_MANY {
            switch::start_again(stack_top, entry, argument)
        }
        (stack_top as *mut u64).sub(1).write(in_a_row);
        switch::start_again(stack_top - 16, late_start as *const () as u64, stack_top)
    }
}

/// The start of a thread of the kernel that has met one fault after the other: a second later, then two, then four...
///
/// # Safety
/// `stack_top` is that of its stack, with what [`restart`] has put there.
unsafe extern "C" fn late_start(stack_top: u64) -> ! {
    const LONGEST: u64 = 6;
    // SAFETY: caller's contract.
    let (in_a_row, [entry, argument]) = unsafe { ((stack_top as *const u64).sub(1).read(), (stack_top as *const [u64; 2]).read()) };
    crate::scheduler::timer::sleep_ns(1_000_000_000 << (in_a_row - TOO_MANY).min(LONGEST));
    // SAFETY: as in `restart`: nothing of this function is needed any more.
    unsafe { switch::start_again(stack_top, entry, argument) }
}

/// Makes again, from what is still sure, what somebody was changing when the fault has come. By the thread whose work was given
/// up, that has nothing else to do: a fault in here gives up no more than this.
fn make_whole() {
    static IS_AT_IT: AtomicBool = AtomicBool::new(false);
    // The fault has come in here: whoever needs it will see that it was cut.
    if IS_AT_IT.swap(true, Ordering::AcqRel) {
        IS_AT_IT.store(false, Ordering::Release);
        return;
    }
    // Even if nobody was changing it: what the fault has spoilt may have been stored before it was noticed.
    BLOB_CACHE.count_again();
    if crate::fs::exofs::store::read_again_if_cut().is_err() {
        debug_write("\n[ExoPhoenix] le disque n'a pas pu être relu\n".as_bytes());
    }
    IS_AT_IT.store(false, Ordering::Release);
}

struct Given {
    /// Words of the code that were wrong.
    repaired: usize,
    locks: u32,
    /// The system call.
    number: Option<u64>,
    /// Recoveries that have met a fault themselves, just before.
    failed: u32,
}

fn report(Fault { cause, rip, .. }: Fault, pid: u32, given: Given, next: Next) {
    let Given { repaired, locks, number, failed } = given;
    debug_write("\n[ExoPhoenix] Faute Ring 0 : ".as_bytes());
    debug_write(cause.as_bytes());
    df_debug_field(b" pid=0x", u64::from(pid));
    df_debug_field(b" rip=0x", rip);
    if let Some(number) = number {
        df_debug_field(" appel=0x".as_bytes(), number);
    }
    debug_write(b" -> ");
    if failed != 0 {
        df_debug_field("reprises manquées : 0x".as_bytes(), u64::from(failed));
        debug_write(b", ");
    }
    if repaired != 0 {
        df_debug_field("code noyau réparé (mots: 0x".as_bytes(), repaired as u64);
        debug_write(b"), ");
    }
    if locks != 0 {
        df_debug_field("verrous rendus : 0x".as_bytes(), u64::from(locks));
        debug_write(b", ");
    }
    debug_write(next.describe().as_bytes());
    debug_write(", noyau maintenu\n".as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Faults that come one after the other for ever are found, and many of them in a long time are not.
    #[test]
    fn a_storm_of_faults_is_seen() {
        const PERIOD: u64 = 1000;
        let (storm, rain) = (Storm::new(), Storm::new());
        let first = (0..1000).find(|&at| storm.is_there(5_000 + at, PERIOD, STORM_FAULTS));
        assert_eq!(first, Some(u64::from(STORM_FAULTS)));
        assert!(!(0..10_000).any(|i| rain.is_there(5_000 + i * PERIOD / 40, PERIOD, STORM_FAULTS)));
        // It ends with the period.
        assert!(!storm.is_there(5_000 + 2 * PERIOD, PERIOD, STORM_FAULTS));
    }}
