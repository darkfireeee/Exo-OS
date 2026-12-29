// kernel/src/process/lifecycle/wait.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// waitpid() — Waiting for child process termination (Exo-OS Layer 1.5)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Implementation:
//   • Scan registry to find Zombie child.
//   • If not found and WNOHANG absent: block on wait_queue.
//   • SIGCHLD handler wakes up wait_queue.
//   • Return terminated PID + exit code.
// ═══════════════════════════════════════════════════════════════════════════════

use crate::arch::x86_64::smp::kernel_lock;
use crate::process::core::pcb::{ProcessControlBlock, ProcessState};
use crate::process::core::pid::{Pid, PID_ALLOCATOR};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::lifecycle::fork::AddressSpaceCloner;
use core::sync::atomic::Ordering;

// ─────────────────────────────────────────────────────────────────────────────
// Types
// ─────────────────────────────────────────────────────────────────────────────

/// What a call waits for. The numbers are those of Linux.
#[derive(Copy, Clone, Default, Debug)]
pub struct WaitOptions(pub u32);

impl WaitOptions {
    /// Immediate return if no child has terminated.
    pub const WNOHANG: u32 = 1 << 0;
    /// Reported when a child is stopped (SIGSTOP).
    pub const WUNTRACED: u32 = 1 << 1;
    /// Reported when a child has ended. `wait4` always asks for it, `waitid` only if the program does.
    pub const WEXITED: u32 = 1 << 2;
    /// Reported when a child resumes (SIGCONT).
    pub const WCONTINUED: u32 = 1 << 3;
    /// Only to look: the child can still be waited for.
    pub const WNOWAIT: u32 = 1 << 24;
    /// Not from a program: whoever asks calls [`collect`] itself, for a child that has ended, once the status is where it belongs.
    pub const COLLECTS_LATER: u32 = 1 << 4;

    pub fn has(self, flag: u32) -> bool {
        self.0 & flag != 0
    }
}

/// Result of a successful waitpid.
#[derive(Debug, Clone, Copy)]
pub struct WaitResult {
    /// Terminated (or stopped/continued) child PID.
    pub pid: Pid,
    /// Raw exit status (POSIX wstatus: exit_code << 8).
    pub wstatus: u32,
    /// Termination reason.
    pub reason: WaitReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    /// Normal termination (exit()).
    Exited,
    /// Killed by a signal.
    Signaled,
    /// Stopped (SIGSTOP).
    Stopped,
    /// Resumed (SIGCONT).
    Continued,
}

/// waitpid error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitError {
    /// No matching child (ECHILD).
    NoChild,
    /// No terminated child and WNOHANG set (EAGAIN).
    WouldBlock,
    /// Wait interrupted by signal (EINTR).
    Interrupted,
}

impl WaitResult {
    /// Encodes a normal exit code (exit_code << 8, signal=0).
    pub fn exited(pid: Pid, code: u8) -> Self {
        Self {
            pid,
            wstatus: (code as u32) << 8,
            reason: WaitReason::Exited,
        }
    }

    /// Encodes a termination code by signal (POSIX code).
    pub fn signaled(pid: Pid, sig: u8, core_dumped: bool) -> Self {
        let dump_bit = if core_dumped { 0x80u32 } else { 0 };
        Self {
            pid,
            wstatus: (sig as u32) | dump_bit,
            reason: WaitReason::Signaled,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WaitTable — waiting parents table
// ─────────────────────────────────────────────────────────────────────────────

use crate::scheduler::sync::wait_queue::WaitQueue;

static WAIT_TABLE: WaitQueue = WaitQueue::new();

// ─────────────────────────────────────────────────────────────────────────────
// do_waitpid
// ─────────────────────────────────────────────────────────────────────────────

/// Waits for a child process to terminate.
///
/// # Arguments
/// * `caller_pid` — calling process PID.
/// * `wait_pid` — which children, as for `waitpid`: see `is_asked`.
/// * `opts` — wait flags.
/// * `caller_tcb` — calling thread TCB (for blocking).
pub fn do_waitpid(
    caller_pid: Pid,
    wait_pid: i32,
    opts: WaitOptions,
    caller_tcb: &crate::scheduler::core::task::ThreadControlBlock,
) -> Result<WaitResult, WaitError> {
    let ended = || opts.has(WaitOptions::WEXITED).then(|| ended_child(caller_pid, wait_pid, opts.has(WaitOptions::WNOWAIT | WaitOptions::COLLECTS_LATER))).flatten();
    let news = || ended().or_else(|| stopped_child(caller_pid, wait_pid, opts));
    if let Some(r) = news() {
        return Ok(r);
    }
    loop {
        // One that is not there, or is the child of somebody else, will never say anything.
        if !has_children(caller_pid, wait_pid) {
            return Err(WaitError::NoChild);
        }
        if opts.has(WaitOptions::WNOHANG) {
            return Err(WaitError::WouldBlock);
        }
        // Any signal but SIGCHLD.
        if caller_tcb.has_signal_pending() {
            return Err(WaitError::Interrupted);
        }
        // SAFETY: the thread that calls. Nothing else is in the kernel since `news`: whoever ends will find it here.
        unsafe { WAIT_TABLE.wait(core::ptr::NonNull::from(caller_tcb), || false) };
        // Another child may have woken it up.
        if let Some(r) = news() {
            return Ok(r);
        }
    }
}

/// Wakes the threads of `parent` that wait for a child. `false` if there is none.
pub fn wake_waiting_parent(parent: Pid) -> bool {
    WAIT_TABLE.notify(|waiter| waiter.pid.0 == parent.0) != 0
}

#[derive(Clone, Copy)]
struct ZombieCandidate {
    pid: Pid,
    code: u32,
}

/// A child that was stopped or goes on, if the parent asks for it. Told once.
fn stopped_child(parent_pid: Pid, wait_pid: i32, opts: WaitOptions) -> Option<WaitResult> {
    use crate::process::signal::delivery::CONTINUED;
    if !opts.has(WaitOptions::WUNTRACED) && !opts.has(WaitOptions::WCONTINUED) {
        return None;
    }
    PROCESS_REGISTRY.find(|pcb| {
        if pcb.ppid() != parent_pid || !is_asked(pcb, parent_pid, wait_pid) {
            return None;
        }
        let news = pcb.stop_news.load(Ordering::Acquire);
        let (wanted, wstatus, reason) = match news {
            0 => return None,
            CONTINUED => (WaitOptions::WCONTINUED, CONTINUED, WaitReason::Continued),
            signal => (WaitOptions::WUNTRACED, signal << 8 | 0x7F, WaitReason::Stopped),
        };
        let is_told = opts.has(wanted) && (opts.has(WaitOptions::WNOWAIT) || pcb.stop_news.compare_exchange(news, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok());
        is_told.then_some(WaitResult { pid: pcb.pid, wstatus, reason })
    })
}

fn ended_child(parent_pid: Pid, wait_pid: i32, stays: bool) -> Option<WaitResult> {
    let candidate = scan_zombie_children(parent_pid, wait_pid)?;
    if !stays && !collect(candidate.pid, parent_pid) {
        return None;
    }

    let raw_code = candidate.code;
    let wait_res = if raw_code & 0x8000_0000 != 0 {
        let sig = (raw_code & 0x7F) as u8;
        let core = (raw_code & 0x80) != 0;
        WaitResult::signaled(candidate.pid, sig, core)
    } else {
        WaitResult::exited(candidate.pid, (raw_code & 0xFF) as u8)
    };
    Some(wait_res)
}

/// Takes a dead child of `parent` away, with all that was left of it. Its number may serve again.
pub fn collect(pid: Pid, parent: Pid) -> bool {
    let Ok(pcb) = PROCESS_REGISTRY.remove(pid) else { return false };
    if pcb.ppid() != parent || pcb.state() != ProcessState::Zombie {
        let _ = PROCESS_REGISTRY.insert(pcb);
        return false;
    }
    let addr_space_ptr = pcb.address_space.load(Ordering::Acquire);
    if alloc::sync::Arc::strong_count(&pcb.files) == 1 {
        crate::process::core::pcb::close_all_files(pcb.pid.0, &pcb.files);
    }
    if let Some(parent) = PROCESS_REGISTRY.find_by_pid(parent) {
        parent.children_ns.fetch_add(pcb.time_used_ns() + pcb.children_ns.load(Ordering::Acquire), Ordering::AcqRel);
    }
    pcb.set_state(ProcessState::Dead);
    // The last one of a command takes the copies of its files away.
    let is_shared = |others: Option<usize>| others.is_none_or(|count| count > 1);
    let is_light = is_shared(pcb.story.get().map(alloc::sync::Arc::strong_count)) && is_shared(pcb.given_files.lock().as_ref().map(alloc::sync::Arc::strong_count));
    let forget = || {
        drop(pcb);
        crate::memory::virt::address_space::fork_impl::KERNEL_AS_CLONER.leave_addr_space(addr_space_ptr, None);
        // The next process that has this number starts without restrictions, and without a past.
        crate::security::zero_trust::clear_process_restrictions(pid.0);
        crate::security::shield_feed::forget(pid.0);
        PID_ALLOCATOR.free(pid.0);
    };
    // Nobody finds it any more.
    if is_light { kernel_lock::with_others(forget) } else { forget() }
    true
}

/// Scans registry to find a Zombie child of parent.
fn scan_zombie_children(
    parent_pid: Pid,
    wait_pid: i32,
) -> Option<ZombieCandidate> {
    let zombie = |pcb: &ProcessControlBlock| {
        let is_ours = pcb.ppid() == parent_pid && pcb.state() == ProcessState::Zombie && is_asked(pcb, parent_pid, wait_pid);
        is_ours.then(|| ZombieCandidate { pid: pcb.pid, code: pcb.exit_code.load(Ordering::Acquire) })
    };
    if wait_pid > 0 {
        PROCESS_REGISTRY.find_by_pid(Pid(wait_pid as u32)).and_then(zombie)
    } else {
        PROCESS_REGISTRY.find(zombie)
    }
}

/// What `wait_pid` means: a child, all of them (-1), those of a group (`-group`), or of the group of the parent (0).
fn is_asked(child: &ProcessControlBlock, parent_pid: Pid, wait_pid: i32) -> bool {
    match wait_pid {
        -1 => true,
        0 => PROCESS_REGISTRY.find_by_pid(parent_pid).is_some_and(|parent| parent.pgroup_id() == child.pgroup_id()),
        1.. => child.pid.0 == wait_pid as u32,
        _ => child.pgroup_id() == wait_pid.unsigned_abs(),
    }
}

/// Whether the parent has a child, dead or alive, among those that it waits for.
fn has_children(parent_pid: Pid, wait_pid: i32) -> bool {
    PROCESS_REGISTRY.find(|pcb| (pcb.ppid() == parent_pid && is_asked(pcb, parent_pid, wait_pid)).then_some(())).is_some()
}
