//! Survival policy for a real Ring 0 fault: kill the faulting task, keep the kernel running.
//!
//! The kernel does not unwind, so killing a task in the middle of a system call leaks what it
//! owned, and is only safe when nothing it held can block the others. [`check`] lists the cases
//! where continuing would be worse than stopping: the caller must then halt.
//!
//! The fault may come from corrupted kernel code, so `.text` and `.rodata` are compared with the
//! golden mirror, and repaired, before any other task can run them.

use crate::arch::x86_64::exceptions::cpu_faults::df_debug_field;
use crate::arch::x86_64::smp::percpu;
use crate::arch::x86_64::terminal::debug_write;
use crate::exophoenix::golden_mirror;
use crate::process::core::pid::{Pid, Tid};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::signal::default::Signal;
use crate::scheduler::core::preempt::PreemptGuard;
use crate::scheduler::core::task::ThreadControlBlock;
use crate::scheduler::sync::held;

const INIT_PID: u32 = 1;
/// "OOPS" in ExoLedger custom entries; data = pid.
const LEDGER_TAG_TASK_KILLED: u64 = 0x4F4F_5053;

/// Everything the decision depends on, captured at the time of the fault.
#[derive(Debug, Clone, Copy)]
pub struct FaultContext {
    /// 0 for idle and kernel threads.
    pub pid: u32,
    pub irq_depth: u64,
    pub preempt_depth: i32,
    pub held_locks: u32,
    pub exiting: bool,
}

/// Why the machine must stop instead of killing the current task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaltReason {
    NoUserTask,
    Init,
    Interrupt,
    LockHeld,
    AlreadyDying,
    CodeUnrepairable,
}

impl HaltReason {
    fn describe(self) -> &'static str {
        match self {
            Self::NoUserTask => "aucune tâche utilisateur en cause",
            Self::Init => "PID 1 est indispensable",
            Self::Interrupt => "faute dans un gestionnaire d'interruption",
            Self::LockHeld => "verrou noyau tenu",
            Self::AlreadyDying => "seconde faute pendant la terminaison",
            Self::CodeUnrepairable => "code noyau irréparable",
        }
    }
}

/// `Ok` when the current task can be killed without endangering the rest of the system.
pub fn check(ctx: &FaultContext) -> Result<(), HaltReason> {
    if ctx.irq_depth != 0 {
        return Err(HaltReason::Interrupt);
    }
    if ctx.pid == 0 {
        return Err(HaltReason::NoUserTask);
    }
    if ctx.pid == INIT_PID {
        return Err(HaltReason::Init);
    }
    if ctx.exiting {
        return Err(HaltReason::AlreadyDying);
    }
    if ctx.held_locks != 0 || ctx.preempt_depth != 0 {
        return Err(HaltReason::LockHeld);
    }
    Ok(())
}

/// Kills the current task after a Ring 0 fault and switches to another one.
///
/// Returns only when that would be unsafe; the caller must then halt.
pub fn kill_faulting_task(cause: &str, rip: u64) {
    let Err(reason) = try_kill(cause, rip) else {
        return;
    };
    report(cause, rip);
    debug_write("arrêt, ".as_bytes());
    debug_write(reason.describe().as_bytes());
    debug_write(b"\n");
}

/// Reports a stuck task that cannot be killed but may still finish by itself.
pub fn report_left_alone(cause: &str, rip: u64, reason: HaltReason) {
    report(cause, rip);
    debug_write("tâche laissée en place, ".as_bytes());
    debug_write(reason.describe().as_bytes());
    debug_write(b"\n");
}

/// Task running on this CPU, `None` before the scheduler publishes one.
pub fn current_tcb() -> Option<&'static ThreadControlBlock> {
    // SAFETY: Ring 0; checks the GS base before reading the slot. A non-null `current_tcb` is the
    // live TCB of the task running on this CPU.
    unsafe { (percpu::try_read_current_tcb()? as *const ThreadControlBlock).as_ref() }
}

/// `Ok` when the current task can be killed without endangering the rest of the system.
pub fn can_kill_current() -> Result<(), HaltReason> {
    let tcb = current_tcb().filter(|_| held::tracking_enabled()).ok_or(HaltReason::NoUserTask)?;
    let user_task = !tcb.is_kthread() && !tcb.is_idle();
    check(&FaultContext {
        pid: if user_task { tcb.pid.0 } else { 0 },
        irq_depth: percpu::irq_depth(),
        preempt_depth: PreemptGuard::depth(),
        held_locks: tcb.held_locks(),
        exiting: tcb.is_exiting(),
    })
}

fn try_kill(cause: &str, rip: u64) -> Result<(), HaltReason> {
    can_kill_current()?;
    // It holds no lock that the others that share the kernel could wait for.
    crate::arch::x86_64::smp::kernel_lock::be_alone();
    let tcb = current_tcb().ok_or(HaltReason::NoUserTask)?;
    let pcb = PROCESS_REGISTRY.find_by_pid(Pid(tcb.pid.0)).ok_or(HaltReason::NoUserTask)?;
    let thread_ptr = pcb.find_thread_by_tid(Tid(tcb.tid as u32));
    if thread_ptr.is_null() {
        return Err(HaltReason::NoUserTask);
    }

    // From here on, a nested fault must halt instead of coming back.
    tcb.mark_exiting();
    // The fault may have cut a user copy short: close its SMAP window.
    // SAFETY: Ring 0.
    unsafe { crate::memory::protection::smap::clac() };

    let repaired = golden_mirror::repair_after_fault().map_err(|_| HaltReason::CodeUnrepairable)?;

    report(cause, rip);
    if repaired != 0 {
        df_debug_field("code noyau réparé (octets: 0x".as_bytes(), repaired as u64);
        debug_write(b"), ");
    }
    debug_write("tâche tuée, noyau maintenu\n".as_bytes());
    crate::security::exoledger::exo_ledger_append(crate::security::exoledger::ActionTag::Custom {
        tag: LEDGER_TAG_TASK_KILLED,
        data: tcb.pid.0 as u64,
    });

    // SAFETY: thread of the current task, found in its own PCB; it runs on this CPU only.
    let thread = unsafe { &mut *thread_ptr };
    crate::process::signal::delivery::terminate_by_signal(
        thread,
        pcb,
        Signal::SIGKILL.number(),
        false,
    );
    Ok(())
}

fn report(cause: &str, rip: u64) {
    let pid = current_tcb().map_or(0, |tcb| tcb.pid.0);
    debug_write("\n[ExoPhoenix] Faute Ring 0 : ".as_bytes());
    debug_write(cause.as_bytes());
    df_debug_field(b" pid=0x", pid as u64);
    df_debug_field(b" rip=0x", rip);
    debug_write(b" -> ");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A user task faulting in a plain system call: the case that must be survived.
    const SYSCALL: FaultContext = FaultContext {
        pid: 23,
        irq_depth: 0,
        preempt_depth: 0,
        held_locks: 0,
        exiting: false,
    };

    #[test]
    fn plain_syscall_fault_kills_only_the_task() {
        assert_eq!(check(&SYSCALL), Ok(()));
    }

    #[test]
    fn held_lock_halts() {
        let ctx = FaultContext { held_locks: 1, ..SYSCALL };
        assert_eq!(check(&ctx), Err(HaltReason::LockHeld));
    }

    #[test]
    fn disabled_preemption_halts() {
        let ctx = FaultContext { preempt_depth: 1, ..SYSCALL };
        assert_eq!(check(&ctx), Err(HaltReason::LockHeld));
    }

    #[test]
    fn interrupt_handler_fault_halts_instead_of_blaming_the_interrupted_task() {
        let ctx = FaultContext { irq_depth: 1, ..SYSCALL };
        assert_eq!(check(&ctx), Err(HaltReason::Interrupt));
    }

    #[test]
    fn kernel_thread_halts() {
        let ctx = FaultContext { pid: 0, ..SYSCALL };
        assert_eq!(check(&ctx), Err(HaltReason::NoUserTask));
    }

    #[test]
    fn init_halts() {
        let ctx = FaultContext { pid: 1, ..SYSCALL };
        assert_eq!(check(&ctx), Err(HaltReason::Init));
    }

    #[test]
    fn second_fault_while_dying_halts() {
        let ctx = FaultContext { exiting: true, ..SYSCALL };
        assert_eq!(check(&ctx), Err(HaltReason::AlreadyDying));
    }
}
