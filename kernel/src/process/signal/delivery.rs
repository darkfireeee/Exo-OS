// kernel/src/process/signal/delivery.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// POSIX signal delivery — Exo-OS Layer 1.5
// RULE SIGNAL-01: handle_pending_signals called ONLY on syscall return.
// ═══════════════════════════════════════════════════════════════════════════════

use super::default::{default_action, SigAction, SigActionKind, Signal};
use super::queue::SigInfo;
use crate::memory::core::VirtAddr;
use crate::memory::phys_to_virt;
use crate::memory::virt::UserAddressSpace;
use crate::process::core::pcb::{ProcessControlBlock, ProcessState};
use crate::process::core::pid::{Pid, Tid};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::scheduler::core::task::ThreadControlBlock;
use core::sync::atomic::Ordering;

/// Signals supported by TCB's `AtomicU64` mask.
///
/// Bit 0 remains reserved for invalid signal 0; standard signals occupy
/// 1..31 and real-time signals 32..63 inclusive. A hypothetical signal 64
/// cannot be represented without widening the mask.
pub const MAX_SIGNAL_NUMBER: u8 = 63;
pub const RT_SIGNAL_MIN: u8 = 32;
#[cfg(test)]
pub const RT_SIGNAL_MAX: u8 = MAX_SIGNAL_NUMBER;
const RT_SIGNAL_MASK_SHIFT: u8 = RT_SIGNAL_MIN - 1;
pub const NON_BLOCKABLE: u64 =
    (1u64 << (Signal::SIGKILL as u8 - 1)) | (1u64 << (Signal::SIGSTOP as u8 - 1));

#[inline]
fn signal_is_unmasked(thread: &crate::process::core::tcb::ProcessThread, sig_n: u8) -> bool {
    if sig_n == 0 || sig_n > MAX_SIGNAL_NUMBER {
        return false;
    }
    let bit = 1u64 << (sig_n - 1);
    let mask = thread.sched_tcb.signal_mask.load(Ordering::Acquire) & !NON_BLOCKABLE;
    (mask & bit) == 0
}

/// True for a signal that would do nothing: it must not end a sleep either, nor be kept. A blocked
/// signal is always kept: `sigtimedwait` or `signalfd` may ask for it.
fn is_discarded(pcb: &ProcessControlBlock, thread: &crate::process::core::tcb::ProcessThread, sig_n: u8) -> bool {
    signal_is_unmasked(thread, sig_n)
        && pcb.sig_handlers.lock().get(sig_n).kind == SigActionKind::Ignore
        && !has_handler_in_its_page(pcb, sig_n)
}

/// True if the program handles this signal itself.
pub fn is_handled(pcb: &ProcessControlBlock, sig: Signal) -> bool {
    let kind = pcb.sig_handlers.lock().get(sig.number()).kind;
    kind == SigActionKind::User || has_handler_in_its_page(pcb, sig.number())
}

/// A program may also write a handler in a page of its own, without telling the kernel.
fn has_handler_in_its_page(pcb: &ProcessControlBlock, sig_n: u8) -> bool {
    let page = VirtAddr::new(pcb.signal_tcb_vaddr.load(Ordering::Acquire));
    let space = pcb.address_space_ptr() as *const UserAddressSpace;
    if page.as_u64() == 0 || !page.as_u64().is_multiple_of(4096) || !page.is_user() || space.is_null() {
        return false;
    }
    // SAFETY: the process is alive: its address space exists while its PCB says where it is, and the
    // lock of the kernel keeps both.
    let Some(frame) = (unsafe { (*space).translate(page) }) else { return false };
    // SAFETY: a whole page of this process, seen through the physmap; its fields are atomics.
    let actions = unsafe { &*(phys_to_virt(frame).as_u64() as *const super::tcb::SignalTcb) };
    actions.atomic_get_action(sig_n).is_some_and(|action| action.is_user())
}

/// Recomputes `signal_pending` from queued standard + RT signals against `mask`.
pub fn sync_pending_after_unblock(
    thread: &crate::process::core::tcb::ProcessThread,
    signal_mask: u64,
) {
    let eff_mask = signal_mask & !NON_BLOCKABLE;
    let remaining_std = thread.sig_queue.pending.load(Ordering::Acquire) & !eff_mask;
    let remaining_rt = (thread.rt_sig_queue.pending_mask.load(Ordering::Acquire) as u32)
        & !rt_mask_from_signal_mask(eff_mask);
    if remaining_std != 0 || remaining_rt != 0 {
        thread.raise_signal_pending();
    } else {
        clear_signal_pending(thread);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// Non-existent target PID.
    NoSuchProcess,
    /// Invalid signal number.
    InvalidSignal,
    /// Permission denied (EPERM).
    PermissionDenied,
}

// ─────────────────────────────────────────────────────────────────────────────
// Signal sending from kernel (kill(2), raise, SIGCHLD...)
// ─────────────────────────────────────────────────────────────────────────────

/// FIX-SIGWAKE (bisect hang boot): wakes up a sleeping thread that receives a
/// signal.
///
/// Prior to this fix, `raise_signal_pending()` only set the
/// `signal_pending` + NEED_RESCHED bits on the **target** TCB. If the target is
/// sleeping (nanosleep, futex, wait IPC), this NEED_RESCHED is invisible:
/// no one consults it as long as the thread is not running. The signal
/// therefore remained pending indefinitely and an interrupted `nanosleep` never
/// returned (lost wake). Linux does the equivalent via
/// `signal_wake_up()` → `wake_up_state(TASK_INTERRUPTIBLE)`.
///
/// Here: transition Sleeping → Runnable + enqueue into thread's CPU
/// runqueue. No double-enqueue possible (enqueue checks try_mark_queued).
fn wake_thread_for_signal(sched: &ThreadControlBlock) {
    use crate::scheduler::core::preempt::{IrqGuard, MAX_CPUS};
    use crate::scheduler::core::runqueue::run_queue;
    use crate::scheduler::core::task::{CpuId, TaskState};
    use core::ptr::NonNull;

    let cpu_raw = sched.cpu_id.load(Ordering::Relaxed) as usize;
    if cpu_raw >= MAX_CPUS {
        return;
    }
    let _irq = IrqGuard::new();
    if !sched.try_transition(TaskState::Sleeping, TaskState::Runnable) {
        // Already Runnable/Running (signal will be delivered at next syscall
        // return) — still kick target CPU if remote so it notices promptly.
        // SAFETY: scheduler per-CPU state is initialized before signal delivery wakes threads.
        unsafe {
            crate::scheduler::core::switch::notify_cpu_reschedule(cpu_raw);
        }
        return;
    }
    // SAFETY: cpu_raw is bounded by MAX_CPUS and comes from CPU assigned to TCB;
    // IRQs and preemption are disabled by run_queue guard.
    {
        let mut rq = unsafe { run_queue(CpuId(cpu_raw as u32)) };
        let nn = NonNull::from(sched);
        rq.enqueue(nn);
    }
    // SAFETY: scheduler per-CPU state is initialized before signal delivery wakes threads.
    unsafe {
        crate::scheduler::core::switch::notify_cpu_reschedule(cpu_raw);
    }
}

/// Sends a signal to a target process by PID.
/// Called by do_exit() (SIGCHLD), kill(2), etc.
///
/// Algorithm:
/// 1. Look up PCB in PROCESS_REGISTRY.
/// 2. For standard signal: set bit in pending_signals of TCB
///    of "main" thread (thread 0) of process.
/// 3. For RT signal: push into thread's RTSigQueue.
/// 4. Request preemption via raise_signal_pending().
pub fn send_signal_to_pid(pid: Pid, sig: Signal) -> Result<(), SendError> {
    send_signal_number_to_pid(pid, sig.number())
}

/// Sends a numerical signal to a target process by PID.
///
/// Unlike [`send_signal_to_pid`], this path also accepts real-time signals
/// 32..63, which do not have a variant in the standard POSIX signal enum.
pub fn send_signal_number_to_pid(pid: Pid, sig_n: u8) -> Result<(), SendError> {
    if sig_n == 0 || sig_n > MAX_SIGNAL_NUMBER {
        return Err(SendError::InvalidSignal);
    }
    let pcb = PROCESS_REGISTRY
        .find_by_pid(pid)
        .ok_or(SendError::NoSuchProcess)?;

    // A zombie process can no longer receive signals (except ignored SIGCHLD).
    let state = pcb.state();
    if state == ProcessState::Zombie || state == ProcessState::Dead {
        return Ok(());
    }

    if sig_n == Signal::SIGCONT.number() {
        go_on(pcb);
    }

    // Retrieve an alive thread from the target process.
    let thread_ptr = pcb.find_alive_thread();
    if thread_ptr.is_null() {
        return Err(SendError::NoSuchProcess);
    }

    // SAFETY: thread_ptr is valid as long as PCB is alive; under PCB
    // spinlock (write_lock) -- here read-only access to pointer is sufficient.
    let thread = unsafe { &*thread_ptr };
    if is_discarded(pcb, thread, sig_n) {
        return Ok(());
    }

    // Enqueue signal.
    if sig_n < RT_SIGNAL_MIN {
        thread.sig_queue.enqueue(sig_n);
    } else {
        let info = SigInfo::kernel(sig_n);
        thread.rt_sig_queue.enqueue(sig_n, info);
    }

    // Notify scheduler only if the signal is not currently masked on the target thread.
    if signal_is_unmasked(thread, sig_n) {
        thread.raise_signal_pending();
        // FIX-SIGWAKE: wake up target if sleeping, otherwise signal is
        // never seen (sleeping thread does not go through syscall return).
        wake_thread_for_signal(&thread.sched_tcb);
    }
    Ok(())
}

/// Sends a signal caused by an instruction to the thread that ran it: no other one can do anything
/// about it. Blocked or ignored, it kills: going back to the instruction would never end.
pub fn force_signal(pid: Pid, tid: u64, sig: Signal) {
    let Some(pcb) = PROCESS_REGISTRY.find_by_pid(pid) else { return };
    let thread_ptr = pcb.find_thread_by_tid(Tid(tid as u32));
    if thread_ptr.is_null() {
        return;
    }
    // SAFETY: the thread that runs on this processor, inside its own exception.
    let thread = unsafe { &*thread_ptr };
    let sig_n = sig.number();
    let is_ignored = pcb.sig_handlers.lock().get(sig_n).kind == SigActionKind::Ignore;
    let is_useless = !signal_is_unmasked(thread, sig_n) || is_ignored && !has_handler_in_its_page(pcb, sig_n);
    let sent = if is_useless { Signal::SIGKILL.number() } else { sig_n };
    send_signal_to_tcb(thread, sent, SigInfo::kernel(sig_n));
}

/// Sends a signal directly to a known scheduler TCB.
/// Used when we already have the TCB pointer (e.g. exception delivery).
pub fn send_signal_to_tcb(
    thread: &crate::process::core::tcb::ProcessThread,
    sig: u8,
    info: SigInfo,
) {
    if sig == 0 || sig > MAX_SIGNAL_NUMBER {
        return;
    }
    if sig < RT_SIGNAL_MIN {
        thread.sig_queue.enqueue(sig);
    } else {
        thread.rt_sig_queue.enqueue(sig, info);
    }
    if signal_is_unmasked(thread, sig) {
        thread.raise_signal_pending();
        // FIX-SIGWAKE: wake up sleeping target (cf. send_signal_number_to_pid).
        wake_thread_for_signal(&thread.sched_tcb);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// handle_pending_signals — RULE SIGNAL-01: called only on syscall return
// ─────────────────────────────────────────────────────────────────────────────

/// Syscall return context (pointers to saved registers).
/// Populated by asm syscall-entry and passed here to allow handler
/// to modify user registers (rip, rsp, rax...).
#[repr(C)]
pub struct SyscallFrame {
    pub user_rsp: u64,
    pub user_rip: u64,
    pub user_rflags: u64,
    pub user_rax: u64, // syscall return value
    pub user_rdi: u64,
    pub user_rsi: u64,
    pub user_rdx: u64,
    pub user_rcx: u64,
    pub user_r8: u64,
    pub user_r9: u64,
    pub user_r10: u64,
    pub user_r11: u64,
    pub user_r12: u64,
    pub user_r13: u64,
    pub user_r14: u64,
    pub user_r15: u64,
    pub user_rbx: u64,
    pub user_rbp: u64,
    pub user_fs_base: u64,
    pub user_gs_base: u64,
    pub user_cs: u64,
    pub user_ss: u64,
}

/// Processes all pending unblocked signals.
/// **Called ONLY on return from a syscall** (RULE SIGNAL-01).
///
/// Algorithm for each dequeued signal:
/// 1. Check mask -> skip if blocked.
/// 2. Read SigAction in PCB table.
/// 3. Dispatch according to kind: User | Ignore | Term | Core | Stop | Cont.
/// 4. SA_RESETHAND: reset handler after delivery.
pub fn handle_pending_signals(
    thread: &mut crate::process::core::tcb::ProcessThread,
    frame: &mut SyscallFrame,
) {
    use crate::process::core::pid::Pid;

    // No signal_pending? Fast exit.
    if !thread.sched_tcb.has_signal_pending() {
        return;
    }

    // SIG-08 / SIG-24: Acquire fence before reading signal state / SignalTcb.
    core::sync::atomic::fence(Ordering::Acquire);

    let pid = Pid(thread.sched_tcb.pid.0);

    // Read handler table from PCB.
    let pcb = match PROCESS_REGISTRY.find_by_pid(pid) {
        Some(p) => p,
        None => {
            clear_signal_pending(thread);
            return;
        }
    };

    // Another thread has received the signal that stops them all.
    stay_stopped(thread, pcb);

    const USER_SPACE_TOP: u64 = 0x0000_7FFF_FFFF_F000;
    let sig_tcb_vaddr = pcb.signal_tcb_vaddr.load(Ordering::Acquire);
    let sig_tcb_opt = if (0x1000..USER_SPACE_TOP).contains(&sig_tcb_vaddr) {
        // SAFETY: resolved via kernel physmap alias (SMAP-safe, CoW-safe).
        crate::syscall::validation::resolve_user_page_kernel_alias(sig_tcb_vaddr, true)
            .ok()
            .map(|alias| unsafe { &*(alias as *const super::tcb::SignalTcb) })
    } else {
        None
    };

    let pcb_threads = pcb.thread_count.load(Ordering::Acquire);
    let mask = thread.sched_tcb.signal_mask.load(Ordering::Acquire) & !NON_BLOCKABLE;
    if pcb_threads <= 1 {
        if let Some(stcb) = sig_tcb_opt {
            let q_pending = thread.sig_queue.pending.load(Ordering::Acquire);
            if q_pending != 0 {
                stcb.pending.fetch_or(q_pending, Ordering::AcqRel);
            }
        }
    }

    // Delivery loop: process until nothing remains.
    loop {
        // Dequeue from standard queue.
        let maybe = thread.sig_queue.dequeue(mask);
        let (sig_n, info) = if let Some(pair) = maybe {
            pair
        } else {
            // Try RT queue.
            let rt_mask = rt_mask_from_signal_mask(mask);
            if let Some(pair) = thread.rt_sig_queue.dequeue(rt_mask) {
                pair
            } else {
                break; // Nothing else.
            }
        };

        if pcb_threads <= 1 {
            if let Some(stcb) = sig_tcb_opt {
                stcb.consume(sig_n);
            }
        }

        let mut action = {
            let handlers = pcb.sig_handlers.lock();
            handlers.get(sig_n)
        };
        if let Some(stcb) = sig_tcb_opt {
            if let Some(entry) = stcb.atomic_get_action(sig_n) {
                if entry.is_ign() && sig_n != Signal::SIGKILL as u8 && sig_n != Signal::SIGSTOP as u8 {
                    action = SigAction::IGN;
                } else if entry.is_user() && sig_n != Signal::SIGKILL as u8 && sig_n != Signal::SIGSTOP as u8 {
                    action = SigAction {
                        kind: SigActionKind::User,
                        handler: entry.handler_vaddr,
                        flags: entry.flags,
                        mask: entry.mask,
                        restorer: entry.restorer,
                    };
                }
            }
        }

        deliver_one(thread, frame, sig_n, info, action, pcb);

        // SA_RESETHAND: handler → SIG_DFL after first delivery.
        if action.flags & SigAction::SA_RESETHAND != 0 {
            let def = default_action(sig_n);
            let mut handlers = pcb.sig_handlers.lock();
            handlers.set(sig_n, def);
            if let Some(stcb) = sig_tcb_opt {
                let _ = stcb.atomic_set_action(sig_n, super::tcb::SigactionEntry::default_dfl());
            }
        }

        // If a user handler was just installed on return frame,
        // deliver a single signal per return to Ring 3 (next one delivered on sigreturn).
        if action.kind == SigActionKind::User {
            break;
        }
    }

    // A call changed the mask for its duration, and no handler will give the former one back.
    let mask = match super::wait::take_saved_mask(thread) {
        Some(saved) => {
            thread.sched_tcb.signal_mask.store(saved, Ordering::Release);
            saved
        }
        None => mask,
    };

    // Clear flag if nothing deliverable remains.
    sync_pending_after_unblock(thread, mask);
}

#[inline]
pub(super) fn rt_mask_from_signal_mask(mask: u64) -> u32 {
    (mask >> RT_SIGNAL_MASK_SHIFT) as u32
}

#[cfg(test)]
mod tests {
    use super::{rt_mask_from_signal_mask, RT_SIGNAL_MAX, RT_SIGNAL_MIN};

    #[test]
    fn rt_mask_maps_signal_32_to_first_rt_slot() {
        let signal_32_mask = 1u64 << (RT_SIGNAL_MIN - 1);

        assert_eq!(rt_mask_from_signal_mask(signal_32_mask), 1);
    }

    #[test]
    fn rt_mask_maps_signal_63_to_last_rt_slot() {
        let signal_63_mask = 1u64 << (RT_SIGNAL_MAX - 1);

        assert_eq!(rt_mask_from_signal_mask(signal_63_mask), 1u32 << 31);
    }
}

/// Delivers a single signal.
fn deliver_one(
    thread: &mut crate::process::core::tcb::ProcessThread,
    frame: &mut SyscallFrame,
    sig_n: u8,
    info: SigInfo,
    action: SigAction,
    pcb: &crate::process::core::pcb::ProcessControlBlock,
) {
    use super::handler::setup_signal_frame;

    match action.kind {
        SigActionKind::Ignore => {
            // Nothing to do.
        }
        SigActionKind::User => {
            // Build a user frame to execute the handler.
            // RULE SIGNAL-01: setup_signal_frame modifies frame->user_rip / user_rsp.
            if !setup_signal_frame(thread, frame, sig_n, &info, &action) {
                terminate_by_signal(thread, pcb, Signal::SIGSEGV.number(), true);
            }
        }
        SigActionKind::Stop => {
            stop_all(thread, pcb, sig_n);
            stay_stopped(thread, pcb);
        }
        // `go_on` has done it when the signal was sent.
        SigActionKind::Cont => {}
        SigActionKind::Term | SigActionKind::Core => {
            let is_core = matches!(action.kind, SigActionKind::Core);
            terminate_by_signal(thread, pcb, sig_n, is_core);
        }
    }
}

/// What `stop_news` says of a process that goes on.
pub const CONTINUED: u32 = 0xFFFF;

/// Stops a process: each of its threads, the next time that it comes back to the program.
fn stop_all(thread: &crate::process::core::tcb::ProcessThread, pcb: &ProcessControlBlock, sig_n: u8) {
    if pcb.state() != ProcessState::Running {
        return;
    }
    pcb.set_state(ProcessState::Stopped);
    pcb.stop_news.store(sig_n.into(), Ordering::Release);
    pcb.for_each_thread_ptr(|other| {
        if !core::ptr::eq(other, thread) {
            // SAFETY: a thread of the list of a live process.
            let other = unsafe { &*other };
            other.raise_signal_pending();
            wake_thread_for_signal(&other.sched_tcb);
        }
    });
    tell_parent(pcb);
}

/// Stops a process that waits in the middle of a call: see `security/capability/questions.rs`.
pub fn stop_where_it_is(pcb: &ProcessControlBlock) {
    if pcb.state() == ProcessState::Running {
        pcb.set_state(ProcessState::Stopped);
        pcb.stop_news.store(Signal::SIGSTOP.number().into(), Ordering::Release);
        pcb.for_each_thread_ptr(|thread| {
            // SAFETY: a thread of the list of a live process.
            unsafe { &*thread }.raise_signal_pending();
        });
        tell_parent(pcb);
    }
}

/// A process that somebody kills does not wait for anything.
pub fn is_ending(pcb: &ProcessControlBlock) -> bool {
    use crate::process::core::pcb::process_flags::GROUP_EXITING;
    const KILL: u64 = 1 << (Signal::SIGKILL as u8 - 1);
    let mut is_killed = pcb.flags.load(Ordering::Acquire) & GROUP_EXITING != 0;
    pcb.for_each_thread_ptr(|thread| {
        // SAFETY: a thread of the list of a live process.
        is_killed |= unsafe { &*thread }.sig_queue.pending.load(Ordering::Acquire) & KILL != 0;
    });
    is_killed
}

fn tell_parent(pcb: &ProcessControlBlock) {
    let parent = pcb.ppid();
    if parent.0 != 0 {
        // It may have ended.
        let _was_there = send_signal_to_pid(parent, Signal::SIGCHLD).is_ok();
        crate::process::lifecycle::wait::wake_waiting_parents(pcb.pid, parent);
    }
}

/// Nothing of the program runs until somebody says that it may go on, or ends it.
fn stay_stopped(thread: &crate::process::core::tcb::ProcessThread, pcb: &ProcessControlBlock) {
    use crate::process::core::pcb::process_flags::GROUP_EXITING;
    const KILL: u64 = 1 << (Signal::SIGKILL as u8 - 1);
    // A wake that was missed costs this much, once.
    const LONGEST_NS: u64 = 200_000_000;
    loop {
        // Other signals wait too. The caller looks again at what there is.
        thread.sched_tcb.clear_signal_pending();
        let is_ending = thread.sig_queue.pending.load(Ordering::Acquire) & KILL != 0 || pcb.flags.load(Ordering::Acquire) & GROUP_EXITING != 0;
        if pcb.state() != ProcessState::Stopped || is_ending {
            return;
        }
        crate::scheduler::timer::sleep::sleep_ns(LONGEST_NS);
    }
}

/// `SIGCONT` acts when it is sent: a process that is stopped looks at nothing.
fn go_on(pcb: &ProcessControlBlock) {
    if pcb.state() != ProcessState::Stopped {
        return;
    }
    if crate::security::activity::is_held(pcb) {
        // By `exo_shield`: only a person lets it go on. Whoever has asked is told that it is still stopped.
        pcb.stop_news.store(Signal::SIGSTOP.number().into(), Ordering::Release);
        return tell_parent(pcb);
    }
    pcb.set_state(ProcessState::Running);
    pcb.stop_news.store(CONTINUED, Ordering::Release);
    pcb.for_each_thread_ptr(|thread| {
        // SAFETY: a thread of the list of a live process.
        wake_thread_for_signal(unsafe { &(*thread).sched_tcb });
    });
    tell_parent(pcb);
}

/// Terminates the whole process of the current `thread` as if `sig_n` had killed it.
///
/// Exit status: bit 31 = signal, bit 7 = core dump, bits 0..6 = signal number.
pub(crate) fn terminate_by_signal(
    thread: &mut crate::process::core::tcb::ProcessThread,
    pcb: &crate::process::core::pcb::ProcessControlBlock,
    sig_n: u8,
    is_core: bool,
) {
    let exit_status: u32 = 0x8000_0000 | ((sig_n as u32) & 0x7F) | if is_core { 0x80 } else { 0 };
    let self_ptr = thread as *const crate::process::core::tcb::ProcessThread as *mut _;
    let prev_flags = pcb.flags.fetch_or(
        crate::process::core::pcb::process_flags::GROUP_EXITING,
        Ordering::AcqRel,
    );
    if (prev_flags & crate::process::core::pcb::process_flags::GROUP_EXITING) == 0 {
        pcb.set_exiting();
        pcb.exit_code.store(exit_status, Ordering::Release);
        if pcb.thread_count.load(Ordering::Acquire) > 1 {
            let sigkill = Signal::SIGKILL.number();
            pcb.for_each_thread_ptr(|tptr| {
                if tptr == self_ptr {
                    return;
                }
                let sib = unsafe { &mut *tptr };
                sib.join_result.store(exit_status as u64, Ordering::Release);
                sib.join_done.store(true, Ordering::Release);
                crate::scheduler::timer::sleep::cancel_sleep_timer_for_tcb(&sib.sched_tcb);
                send_signal_to_tcb(sib, sigkill, SigInfo::kernel(sigkill));
            });
            crate::process::thread::join::wake_joiners();
        }
    }
    crate::process::lifecycle::exit::do_exit(thread, pcb, exit_status);
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal helpers
// ─────────────────────────────────────────────────────────────────────────────

#[inline(always)]
fn clear_signal_pending(thread: &crate::process::core::tcb::ProcessThread) {
    thread.sched_tcb.clear_signal_pending();
}

// ─────────────────────────────────────────────────────────────────────────────
// Bridge arch/ → process/: signal delivery on exception return
// ─────────────────────────────────────────────────────────────────────────────

/// Exact mirror of `arch::x86_64::exceptions::ExceptionFrame` (repr(C)).
/// Used to access without circular dependency from this module.
/// INVARIANT: any change in ExceptionFrame MUST be reflected here.
#[repr(C)]
struct ExcFrame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rbp: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rbx: u64,
    rax: u64,
    error_code: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

/// C ABI bridge for signal delivery on exception return.
///
/// Called from `arch::x86_64::exceptions::exception_return_to_user()` via
/// `extern "C"`. Current TCB is at `GS:[0x20]`, exception frame is
/// passed directly.
///
/// # Contract RULE SIGNAL-01
/// - Only executes on return to Ring 3 (from_userspace() checked by caller).
/// - `handle_pending_signals` is never called from scheduler (RULE SWITCH-02).
///
/// # NOTE multi-thread
/// At this stage (single-threaded kernel per process), `main_thread_ptr()` IS the
/// current thread. In future multi-threading, a per-CPU register `current_thread_ptr`
/// must replace this passage through PCB.
///
/// # Safety
/// `tcb_ptr` and `excframe_ptr` must point to valid and non-shared structures:
/// - `tcb_ptr`: pointer to current `ThreadControlBlock` (GS:[0x20]).
/// - `excframe_ptr`: pointer to `ExceptionFrame` on kernel stack.
#[no_mangle]
pub unsafe extern "C" fn proc_signal_on_exception_return(tcb_ptr: *mut u8, excframe_ptr: *mut u8) {
    if tcb_ptr.is_null() || excframe_ptr.is_null() {
        return;
    }

    // Fast read of signal_pending flag — avoids PROCESS_REGISTRY lookup
    // if no signal is pending.
    let sched_tcb = &*(tcb_ptr as *const ThreadControlBlock);
    if !sched_tcb.has_signal_pending() {
        return;
    }

    // Look up PCB by pid (needed for handlers and mask).
    let pid = Pid(sched_tcb.pid.0);
    let pcb = match PROCESS_REGISTRY.find_by_pid(pid) {
        Some(p) => p,
        None => {
            // Unknown process — clear orphan flag and exit.
            sched_tcb.clear_signal_pending();
            return;
        }
    };

    // Resolve the interrupting/current ProcessThread by TID (fallback to main thread).
    let tid = crate::process::core::pid::Tid(sched_tcb.tid as u32);
    let mut thread_ptr = pcb.find_thread_by_tid(tid);
    if thread_ptr.is_null() {
        thread_ptr = pcb.main_thread_ptr();
    }
    if thread_ptr.is_null() {
        return;
    }
    let thread = &mut *thread_ptr;

    // Build a SyscallFrame from ExceptionFrame to reuse
    // handle_pending_signals() (which normalizes userspace frames).
    let exc = &*(excframe_ptr as *const ExcFrame);
    let mut frame = SyscallFrame {
        user_rsp: exc.rsp,
        user_rip: exc.rip,
        user_rflags: exc.rflags,
        user_rax: exc.rax,
        user_rdi: exc.rdi,
        user_rsi: exc.rsi,
        user_rdx: exc.rdx,
        user_rcx: exc.rcx,
        user_r8: exc.r8,
        user_r9: exc.r9,
        user_r10: exc.r10,
        user_r11: exc.r11,
        user_r12: exc.r12,
        user_r13: exc.r13,
        user_r14: exc.r14,
        user_r15: exc.r15,
        user_rbx: exc.rbx,
        user_rbp: exc.rbp,
        user_fs_base: thread.sched_tcb.fs_base,
        user_gs_base: thread.sched_tcb.user_gs_base,
        user_cs: exc.cs,
        user_ss: exc.ss,
    };

    // Effective delivery — modifies frame if a user handler is installed.
    handle_pending_signals(thread, &mut frame);

    // Reflect potentially modified registers (e.g. RIP redirected to
    // signal handler, RSP to sigaltstack) in actual frame.
    let exc_mut = &mut *(excframe_ptr as *mut ExcFrame);
    exc_mut.rsp = frame.user_rsp;
    exc_mut.rip = frame.user_rip;
    exc_mut.rflags = frame.user_rflags;
    exc_mut.rax = frame.user_rax;
    exc_mut.rdi = frame.user_rdi;
    exc_mut.rsi = frame.user_rsi;
    exc_mut.rdx = frame.user_rdx;
    exc_mut.rcx = frame.user_rcx;
    exc_mut.r8 = frame.user_r8;
    exc_mut.r9 = frame.user_r9;
    exc_mut.r10 = frame.user_r10;
    exc_mut.r11 = frame.user_r11;
    exc_mut.r12 = frame.user_r12;
    exc_mut.r13 = frame.user_r13;
    exc_mut.r14 = frame.user_r14;
    exc_mut.r15 = frame.user_r15;
    exc_mut.rbx = frame.user_rbx;
    exc_mut.rbp = frame.user_rbp;
    exc_mut.cs = frame.user_cs;
    exc_mut.ss = frame.user_ss;
}
