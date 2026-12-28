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
//! A fault in the middle of all this gives the recovery itself up. The next one does without what the first one has looked
//! at: the program is ended, then it is only buried.
//!
//! [`runqueue::make_again`]: crate::scheduler::core::runqueue::make_again
//! [`switch::undo_switch`]: crate::scheduler::core::switch::undo_switch

use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::{stall_watch, vote};
use super::task_kill::{self, HaltReason};
use crate::arch::x86_64::exceptions::cpu_faults::df_debug_field;
use crate::arch::x86_64::exceptions::{exception_return_to_user, ExceptionFrame};
use crate::arch::x86_64::exceptions::landing::{self, Landing};
use crate::arch::x86_64::smp::{kernel_lock, percpu};
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::arch::x86_64::terminal::debug_write;
use crate::arch::x86_64::apic;
use crate::process::core::pcb::ProcessControlBlock;
use crate::process::core::pid::{Pid, Tid};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::core::tcb::ProcessThread;
use crate::process::lifecycle::{create, exec, fork};
use crate::process::signal;
use crate::scheduler::core::task::ThreadControlBlock;
use crate::scheduler::core::{preempt, runqueue, switch};
use crate::scheduler::sync::held;
use crate::scheduler::timer;
use crate::syscall::numbers::*;
use crate::syscall::progress::{self, Far};

/// "GIVE" in the ledger; data = pid.
const LEDGER_TAG_GIVEN_UP: u64 = 0x4749_5645;

/// Faults of the same thread, each one less than [`IN_A_ROW_NS`] after the one before.
const IN_A_ROW_NS: u64 = 1_000_000_000;
/// From this one on, the program is ended.
const TOO_MANY: u64 = 4;
/// And from this one on, nothing has helped.
const HOPELESS: u64 = 12;

/// How many recoveries this processor has begun, since the last one that has reached its end.
static AT_WORK: [AtomicU32; percpu::MAX_CPUS] = [const { AtomicU32::new(0) }; percpu::MAX_CPUS];
/// From this one on, only a halt is left.
const LAST_ONE: u32 = 3;
static GIVEN_UP: AtomicU32 = AtomicU32::new(0);

/// How many pieces of work were given up since the start.
pub fn count() -> u32 {
    GIVEN_UP.load(Ordering::Relaxed)
}

/// What becomes of the thread that was at work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    /// The interrupt, or the exception, is over: what it has interrupted goes on.
    GoBack,
    /// The system call has failed (`EIO`).
    Fail,
    /// The program makes the same system call again.
    Again,
    /// The call was over: the program gets its result.
    Result,
    /// The call has done what it had to, or a part of it: the program gets this result.
    Give(u64),
    /// A thread of the kernel starts again from its beginning.
    Restart,
    /// The program is ended.
    End,
    /// It was ending: it goes away without giving anything back.
    Bury,
}

impl Next {
    fn describe(self) -> &'static str {
        match self {
            Self::GoBack => "interruption abandonnée",
            Self::Fail => "appel abandonné, programme prévenu",
            Self::Again => "appel recommencé",
            Self::Result | Self::Give(_) => "appel déjà fini",
            Self::Restart => "tâche du noyau relancée",
            Self::End => "tâche tuée",
            Self::Bury => "fin de tâche abrégée",
        }
    }
}

/// How far a system call was when it was given up.
#[derive(Clone, Copy, Default, Debug)]
struct Call {
    number: u64,
    /// Its result is there.
    is_over: bool,
    /// It was about to wait, so it has done nothing yet.
    has_waited: bool,
    /// What it had done was undone.
    is_undone: bool,
    far: Far,
}

/// Whether a system call that has stopped anywhere can simply be made again.
fn can_start_again(call: Call) -> bool {
    match call.number {
        // They only look, or say how things have to be: twice is the same as once.
        SYS_STAT | SYS_FSTAT | SYS_LSTAT | SYS_NEWFSTATAT | SYS_ACCESS | SYS_POLL | SYS_PPOLL | SYS_PREAD64 | SYS_PWRITE64 | SYS_FSYNC | SYS_FDATASYNC
        | SYS_SYNC | SYS_MMAP | SYS_MUNMAP | SYS_MPROTECT | SYS_MADVISE | SYS_BRK | SYS_RT_SIGACTION | SYS_SCHED_YIELD | SYS_NANOSLEEP
        | SYS_CLOCK_NANOSLEEP | SYS_CLOCK_GETTIME | SYS_GETTIMEOFDAY | SYS_GETPID | SYS_GETPPID | SYS_GETTID | SYS_GETUID | SYS_GETGID
        | SYS_GETCWD | SYS_UNAME | SYS_READLINK => true,
        // What they were waiting for has not come yet.
        SYS_READ | SYS_READV | SYS_FUTEX | SYS_WAIT4 | SYS_EPOLL_WAIT | SYS_EPOLL_PWAIT | SYS_ACCEPT | SYS_RECVFROM | SYS_RECVMSG
        | SYS_SELECT | SYS_PSELECT6 | SYS_PAUSE => call.has_waited,
        SYS_FORK | SYS_VFORK | SYS_CLONE | SYS_EXECVE | SYS_OPEN | SYS_OPENAT | SYS_CLOSE => call.is_undone,
        _ => false,
    }
}

/// Counts one more fault of this thread. Returns how many in a row.
fn one_more(faults: &mut u64, now_ns: u64) -> u64 {
    // The number is in the last byte, and the time in the others.
    const NUMBER: u64 = 0xFF;
    let (count, last) = (*faults & NUMBER, *faults & !NUMBER);
    let count = if count != 0 && now_ns.saturating_sub(last) < IN_A_ROW_NS { (count + 1).min(NUMBER) } else { 1 };
    *faults = now_ns & !NUMBER | count;
    count
}

fn choose(call: Option<Call>, in_a_row: u64) -> Next {
    match call {
        _ if in_a_row >= TOO_MANY => Next::End,
        None => Next::GoBack,
        Some(call) if call.is_over => Next::Result,
        Some(Call { far: Far::Moved(count), .. }) => Next::Give(count),
        Some(Call { far: Far::Done, .. }) => Next::Give(0),
        Some(call) if call.far == Far::Nowhere || call.far == Far::Unknown && can_start_again(call) => Next::Again,
        // Nothing says what the program has: neither the former one, nor the new one.
        Some(Call { number: SYS_EXECVE, .. }) => Next::End,
        Some(_) => Next::Fail,
    }
}

/// Undoes what others would see of a system call that has stopped anywhere.
///
/// # Safety
/// `frame` has the registers of this call, that `own` has made. The processor is alone in the kernel.
unsafe fn undo(frame: *mut SyscallFrame, own: &ProcessThread, pcb: &ProcessControlBlock) -> bool {
    const CLONE_THREAD: u64 = 0x10000;
    const O_EXCL: u64 = 0o200;
    signal::wait::undo_temporary_mask(own);
    // SAFETY: caller's contract.
    let frame = unsafe { &mut *frame };
    match frame.rax {
        SYS_EXECVE => exec::undo(own, pcb),
        // Two threads would have the same stack.
        SYS_CLONE if frame.rdi & CLONE_THREAD != 0 => false,
        // The file is made, or empty, twice: that is the same as once. At worst, a descriptor stays open that nobody knows.
        SYS_OPEN => frame.rsi & O_EXCL == 0,
        SYS_OPENAT => frame.rdx & O_EXCL == 0,
        SYS_CLOSE => {
            let is_still_open = i32::try_from(frame.rdi).is_ok_and(|fd| pcb.files.lock().get(fd).is_some());
            if !is_still_open {
                frame.rax = 0;
                frame.set_over();
            }
            is_still_open
        }
        SYS_FORK | SYS_CLONE | SYS_VFORK => match fork::undo(own) {
            fork::Half::Nothing => true,
            fork::Half::Child(child) => {
                // It has the memory of its parent, that must not go on before it.
                if frame.rax != SYS_VFORK {
                    frame.rax = u64::from(child.0);
                    frame.set_over();
                }
                false
            }
        },
        _ => false,
    }
}

/// What has gone wrong, and where.
#[derive(Clone, Copy)]
pub struct Fault {
    pub cause: &'static str,
    pub rip: u64,
    /// The kernel was still on the stack of the program, or on it again: between `syscall` and the first register that it stores,
    /// or after the last one that it has given back.
    pub is_outside: bool,
}

impl Fault {
    pub fn new(cause: &'static str, rip: u64) -> Self {
        Self { cause, rip, is_outside: false }
    }

    /// That of an exception of the kernel.
    pub fn at(cause: &'static str, frame: &ExceptionFrame) -> Self {
        Self { cause, rip: frame.rip, is_outside: frame.from_kernel() && frame.rsp >> 63 == 0 }
    }
}

/// Gives up what this processor does, after a fault of the kernel. `landing`: where to go back, `None` if what is
/// given up is no interrupt nor exception. Returns only if nothing can go on, and why.
///
/// # Safety
/// Interrupts are off. Nothing that runs on the stack of the current thread since `landing` will run again.
pub unsafe fn give_up(fault: Fault, landing: Option<&'static mut Landing>) -> HaltReason {
    // Before anything else, that may need it.
    let Some(repaired) = vote::repair() else { return HaltReason::CodeUnrepairable };
    if !held::tracking_enabled() {
        return HaltReason::NoUserTask;
    }
    let cpu = percpu::current_cpu_id() as usize;
    let failed = AT_WORK[cpu].fetch_add(1, Ordering::AcqRel);
    if failed >= LAST_ONE {
        return HaltReason::AlreadyDying;
    }
    // Then what this fault has interrupted is the recovery before, and it knows no better place to go back to.
    let landing = landing.filter(|_| failed == 0);
    // No lock can be taken before this.
    // SAFETY: caller's contract. The current thread is alive.
    unsafe {
        if let Some(thread) = switch::current_thread_raw().as_ref() {
            held::mend(thread.held_list, thread.is_idle());
        }
    }
    // The fault may have cut a user copy short: close its SMAP window.
    // SAFETY: Ring 0.
    unsafe { crate::memory::protection::smap::clac() };

    // SAFETY: caller's contract: from here on, the work that is given up does not run any more.
    let (mut landing, undone) = unsafe {
        let undone = switch::undo_switch();
        // The registers of the thread that was about to leave are its own again.
        (if undone == Some(true) { Landing::current() } else { landing }, undone)
    };
    // SAFETY: the current thread is alive, and runs here.
    let Some(thread) = (unsafe { switch::current_thread_raw().as_mut() }) else { return HaltReason::NoUserTask };
    let in_a_row = one_more(&mut thread.faults, timer::monotonic_ns());
    if in_a_row >= HOPELESS {
        return HaltReason::Hopeless;
    }
    // What this interrupt has interrupted in the kernel brings the fault back each time: it is given up as well.
    if in_a_row >= TOO_MANY - 1 {
        // SAFETY: as above.
        landing = unsafe { Landing::in_a_program(landing) };
    }
    let is_interrupt = percpu::irq_depth() != landing.as_ref().map_or(0, |landing| landing.irq_depth);
    // What an interrupt has interrupted in the kernel goes on with what it has.
    let goes_on_inside = landing.as_ref().is_some_and(|landing| landing.frame.from_kernel() && landing.was_inside != 0);
    let (mark, depth, irq_depth) = landing.as_ref().map_or((0, 0, 0), |landing| (landing.held_end, landing.preempt_depth as i32, landing.irq_depth));
    // SAFETY: as above.
    let locks = unsafe {
        let locks = held::give_back_since(mark);
        preempt::set_depth(depth);
        percpu::set_irq_depth(irq_depth);
        percpu::set_landing(landing.as_deref().map_or(0, |landing| core::ptr::from_ref(landing) as u64));
        locks
    };
    if is_interrupt {
        apic::end_all_in_service();
    }
    apic::local_apic::rearm_scheduler_timer_tick();
    kernel_lock::settle();
    stall_watch::no_longer_waiting();
    if !goes_on_inside {
        kernel_lock::be_alone();
        kernel_lock::kernel_lock_enter();
        // It was about to sleep, maybe.
        timer::sleep::cancel_sleep_timer_for_tcb(thread);
        // SAFETY: alone in the kernel, without any lock.
        unsafe {
            switch::stay(thread);
            runqueue::make_again(all_threads);
        }
        // What was given up may have been about to wake somebody: they all look again at what they wait for.
        if failed == 0 {
            crate::syscall::fs_bridge::notify_io_event(None);
        }
    }
    let is_program = !thread.is_kthread() && !thread.is_idle();

    let own = is_program.then(|| own_records(thread)).flatten();
    let call = landing::current_call();
    let next = match (&landing, &own) {
        (Some(landing), _) if landing.frame.from_kernel() => Next::GoBack,
        (_, None) if is_program => return HaltReason::NoUserTask,
        (None, None) => Next::Restart,
        (_, Some((own, _))) if own.is_leaving() => Next::Bury,
        (_, Some((_, pcb))) if failed != 0 && pcb.pid != Pid::INIT => if failed == 1 { Next::End } else { Next::Bury },
        (_, own) => {
            // SAFETY: the registers of a program that is in a system call are at the top of its stack.
            let is_whole = landing.is_some() || !fault.is_outside && unsafe { (*call).is_whole() };
            let stopped = (landing.is_none() && is_whole).then(|| {
                // SAFETY: as above.
                let (number, was_over) = unsafe { ((*call).rax, (*call).is_over()) };
                // SAFETY: alone in the kernel: this is no interrupt.
                let is_undone = !was_over && own.as_ref().is_some_and(|(own, pcb)| unsafe { undo(call, own, pcb) });
                // SAFETY: as above.
                let (is_over, far) = unsafe { ((*call).is_over(), progress::of(&*call)) };
                Call { number, is_over, has_waited: undone.is_some(), is_undone, far }
            });
            match choose(stopped, in_a_row) {
                // Its registers were being stored, or it has none yet: nothing says how it could go on.
                _ if !is_whole => if own.as_ref().is_some_and(|(_, pcb)| pcb.pid == Pid::INIT) { return HaltReason::Hopeless } else { Next::End },
                // Without it, there is no system.
                Next::End if own.as_ref().is_some_and(|(_, pcb)| pcb.pid == Pid::INIT) => if landing.is_some() { Next::GoBack } else { Next::Fail },
                next => next,
            }
        }
    };
    // SAFETY: only read. A program that is not in a call has its last one there.
    let number = if is_program && landing.is_none() { Some(unsafe { (*call).rax }) } else { None };
    report(fault, thread.pid.0, Given { repaired: repaired + vote::found(), locks, number, failed }, next);
    GIVEN_UP.fetch_add(1, Ordering::Relaxed);
    if !goes_on_inside {
        crate::security::exoledger::exo_ledger_append(crate::security::exoledger::ActionTag::Custom { tag: LEDGER_TAG_GIVEN_UP, data: u64::from(thread.pid.0) });
    }
    AT_WORK[cpu].store(0, Ordering::Release);

    // This may be the stack for double faults: the rest is done on that of the thread, where nothing is left.
    // SAFETY: caller's contract.
    unsafe {
        match (next, landing) {
            (Next::End, _) => landing::run_below(call, end),
            (Next::Bury, _) => landing::run_below(call, bury),
            (_, Some(landing)) => landing::run_below(landing, end_of_interrupt),
            (Next::Restart, None) => restart(thread),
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

/// Ends the current program.
///
/// # Safety
/// Nothing of what it did is needed any more, and the processor is alone in the kernel.
unsafe extern "C" fn end(_call: *mut SyscallFrame) -> ! {
    make_whole();
    // SAFETY: caller's contract.
    if let Some((own, pcb)) = unsafe { switch::current_thread_raw().as_ref() }.and_then(own_records) {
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

/// Gives each thread to `f`.
fn all_threads(f: &mut dyn FnMut(NonNull<ThreadControlBlock>)) {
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
unsafe fn restart(thread: &mut ThreadControlBlock) -> HaltReason {
    make_whole();
    if thread.is_idle() {
        kernel_lock::kernel_lock_leave();
        // SAFETY: caller's contract.
        unsafe { crate::arch::x86_64::restart_idle() }
    }
    let Some((stack_top, [entry, argument])) = create::start_of(thread) else { return HaltReason::NoUserTask };
    // SAFETY: caller's contract. What `create_kthread` has put there, for a thread that is alone in the kernel as well.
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

    fn stopped(number: u64) -> Option<Call> {
        Some(Call { number, ..Call::default() })
    }

    #[test]
    fn a_call_is_only_made_again_if_that_changes_nothing() {
        for call in [SYS_STAT, SYS_FSYNC, SYS_MUNMAP, SYS_NANOSLEEP] {
            assert_eq!(choose(stopped(call), 1), Next::Again);
        }
        // Bytes may be gone, or written, or a child made.
        for call in [SYS_READ, SYS_WRITE, SYS_FORK, SYS_WAIT4, SYS_RENAME, SYS_CLOSE, SYS_OPEN] {
            assert_eq!(choose(stopped(call), 1), Next::Fail, "{call}");
        }
        // It was about to sleep: nothing has come yet. A pipe may have taken a part of what is written.
        let asleep = |number| Some(Call { number, has_waited: true, ..Call::default() });
        assert_eq!(choose(asleep(SYS_READ), 1), Next::Again);
        assert_eq!(choose(asleep(SYS_WRITE), 1), Next::Fail);
        for call in [SYS_FORK, SYS_EXECVE] {
            assert_eq!(choose(Some(Call { number: call, is_undone: true, ..Call::default() }), 1), Next::Again);
        }
    }

    /// A pipe has given its bytes: they are not lost, and not asked for twice.
    #[test]
    fn bytes_that_have_moved_are_told() {
        let knows = |number, far| Some(Call { number, far, ..Call::default() });
        for call in [SYS_READ, SYS_WRITE] {
            assert_eq!(choose(knows(call, Far::Nowhere), 1), Next::Again);
            assert_eq!(choose(knows(call, Far::Moved(300)), 1), Next::Give(300));
        }
    }

    /// A read has moved its place in the file, then has waited for the disk: made again, it would skip what it has not given.
    #[test]
    fn a_call_that_is_half_done_fails() {
        for number in [SYS_READ, SYS_STAT] {
            let call = Call { number, has_waited: true, ..Call::default() };
            assert_eq!(choose(Some(call), 1), Next::Again);
            assert_eq!(choose(Some(Call { far: Far::Unsure, ..call }), 1), Next::Fail);
        }
    }

    /// The name is gone: to remove it again would say that it was never there.
    #[test]
    fn a_change_that_is_made_is_a_success() {
        for number in [SYS_UNLINK, SYS_RENAME, SYS_MKDIR, SYS_RMDIR] {
            let stopped = |far| choose(Some(Call { number, far, ..Call::default() }), 1);
            assert_eq!([Far::Nowhere, Far::Done, Far::Unknown].map(stopped), [Next::Again, Next::Give(0), Next::Fail]);
        }
    }

    #[test]
    fn the_result_that_is_there_is_not_lost() {
        assert_eq!(choose(Some(Call { number: SYS_READ, is_over: true, ..Call::default() }), 1), Next::Result);
        assert_eq!(choose(None, 1), Next::GoBack);
    }

    #[test]
    fn half_of_a_new_program_never_runs() {
        assert_eq!(choose(stopped(SYS_EXECVE), 1), Next::End);
    }

    #[test]
    fn a_program_that_never_stops_is_ended() {
        let mut faults = 0;
        let step = IN_A_ROW_NS / 2;
        let counts: alloc::vec::Vec<u64> = (1..=TOO_MANY).map(|i| one_more(&mut faults, i * step)).collect();
        assert_eq!(counts, (1..=TOO_MANY).collect::<alloc::vec::Vec<_>>());
        assert_eq!(choose(stopped(SYS_STAT), TOO_MANY), Next::End);
        assert_eq!(choose(None, TOO_MANY), Next::End);
        // One that has worked meanwhile starts from the beginning.
        assert_eq!(one_more(&mut faults, TOO_MANY * step + IN_A_ROW_NS), 1);
    }
}
