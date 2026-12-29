//! The end of a program that the kernel cannot serve any more, and the reports of a fault.

use crate::arch::x86_64::exceptions::cpu_faults::df_debug_field;
use crate::arch::x86_64::smp::percpu;
use crate::arch::x86_64::terminal::debug_write;
use crate::process::core::pcb::ProcessControlBlock;
use crate::process::core::tcb::ProcessThread;
use crate::process::signal::default::Signal;
use crate::scheduler::core::task::ThreadControlBlock;

/// "OOPS" in ExoLedger custom entries; data = pid.
const LEDGER_TAG_TASK_KILLED: u64 = 0x4F4F_5053;

/// Why the machine must stop: see `recovery.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaltReason {
    NoUserTask,
    AlreadyDying,
    CodeUnrepairable,
    Hopeless,
}

impl HaltReason {
    fn describe(self) -> &'static str {
        match self {
            Self::NoUserTask => "aucune tâche à qui revenir",
            Self::AlreadyDying => "seconde faute pendant la reprise",
            Self::CodeUnrepairable => "code noyau irréparable",
            Self::Hopeless => "trop de fautes de suite",
        }
    }
}

/// Says why this kernel stops, after a fault that nothing could make up for. Its copy takes its place; this only returns if there
/// is none.
pub fn report_halt(cause: &str, rip: u64, reason: HaltReason) {
    report(cause, rip);
    debug_write("arrêt, ".as_bytes());
    debug_write(reason.describe().as_bytes());
    debug_write(b"\n");
    super::spare::take_over();
}

/// Task running on this CPU, `None` before the scheduler publishes one.
pub fn current_tcb() -> Option<&'static ThreadControlBlock> {
    // SAFETY: Ring 0; checks the GS base before reading the slot. A non-null `current_tcb` is the
    // live TCB of the task running on this CPU.
    unsafe { (percpu::try_read_current_tcb()? as *const ThreadControlBlock).as_ref() }
}

/// Ends a program whose system calls bring the kernel to a fault again and again. Does not come back.
///
/// # Safety
/// `thread` is the current one, the processor is alone in the kernel, and what the thread did is given up.
pub unsafe fn end_program(thread: &mut ProcessThread, pcb: &ProcessControlBlock) {
    crate::security::exoledger::exo_ledger_append(crate::security::exoledger::ActionTag::Custom { tag: LEDGER_TAG_TASK_KILLED, data: u64::from(pcb.pid.0) });
    crate::process::signal::delivery::terminate_by_signal(thread, pcb, Signal::SIGKILL.number(), false);
}

fn report(cause: &str, rip: u64) {
    let pid = current_tcb().map_or(0, |tcb| tcb.pid.0);
    debug_write("\n[ExoPhoenix] Faute Ring 0 : ".as_bytes());
    debug_write(cause.as_bytes());
    df_debug_field(b" pid=0x", pid as u64);
    df_debug_field(b" rip=0x", rip);
    debug_write(b" -> ");
}
