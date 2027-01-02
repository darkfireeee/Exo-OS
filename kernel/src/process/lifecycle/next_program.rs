//! The second half of an `execve`: what the process is becomes that of the new program.
//!
//! The former one is gone by then: this can only go on. What it needs is kept in the record of the process, so that a fault of the
//! kernel in the middle does not end the program: [`become_it`] is called again (`exophoenix/recovery.rs`). What would be wrong
//! twice is counted, and the rest is the same twice as once.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::exec::ElfLoadResult;
use super::fork::{notify_vfork_completion, AddressSpaceCloner};
use crate::process::core::pcb::{process_flags, ProcessControlBlock, ProcessState};
use crate::process::core::tcb::{ProcessThread, ThreadAddress};
use crate::process::signal::mask::reset_signals_on_exec;
use crate::security::ipc_policy::{program_started, ServiceClass};

/// All that is known of the new program, once its memory is ready.
pub struct NextProgram {
    pub image: ElfLoadResult,
    pub path: String,
    pub arguments: Vec<String>,
    /// The signals that the former one did not want: neither does this one.
    pub mask: u64,
    /// That of the former one.
    pub former_memory: usize,
    /// Those of [`Once`] that have begun, or are over.
    steps: u32,
}

/// What is wrong twice.
#[derive(Clone, Copy)]
#[repr(u32)]
enum Once {
    /// Made again if it was cut.
    TellShield,
    Announce,
    Files,
    /// Not made again: what is left of it is lost.
    LeaveMemory,
}

impl NextProgram {
    pub fn new(image: ElfLoadResult, path: &str, arguments: &[&str], mask: u64, former_memory: usize) -> Self {
        Self { image, path: path.into(), arguments: arguments.iter().map(|&argument| argument.into()).collect(), mask, former_memory, steps: 0 }
    }

    /// Whether `step` was already made: from now on, it was.
    fn is_made(&mut self, step: Once) -> bool {
        let bit = 1 << step as u32;
        let is_made = self.steps & bit != 0;
        self.steps |= bit;
        is_made
    }

    fn once(&mut self, step: Once, work: impl FnOnce(&Self)) {
        if self.steps & 1 << step as u32 == 0 {
            work(self);
            self.steps |= 1 << step as u32;
        }
    }
}

/// Whether the process is between two programs.
pub fn is_under_way(pcb: &ProcessControlBlock) -> bool {
    pcb.flags.load(Ordering::Acquire) & process_flags::HALF_NEW != 0
}

/// The process ends before it has become the next program, whose data may be damaged: they are left where they are.
pub fn forget(pcb: &ProcessControlBlock) {
    if is_under_way(pcb) {
        core::mem::forget(pcb.next_program.lock().take());
        pcb.flags.fetch_and(!process_flags::HALF_NEW, Ordering::Release);
    }
}

/// The process becomes `next`, that nothing stops any more.
pub fn begin(thread: &mut ProcessThread, pcb: &ProcessControlBlock, next: Box<NextProgram>) {
    *pcb.next_program.lock() = Some(next);
    pcb.flags.fetch_or(process_flags::HALF_NEW, Ordering::AcqRel);
    become_it(thread, pcb);
}

/// Goes on from anywhere, if [`is_under_way`]. `thread` is the current one, and the only one of its process.
pub fn become_it(thread: &mut ProcessThread, pcb: &ProcessControlBlock) {
    let next = pcb.next_program.lock().as_deref_mut().map(core::ptr::from_mut);
    // SAFETY: only the last thread of the process uses it, and it stays in its box until the end of this function.
    let Some(next) = next.and_then(|next| unsafe { next.as_mut() }) else { return };
    crate::process::alarms::forget(pcb.pid.0, false);
    next.once(Once::TellShield, |_| tell_shield(pcb));
    change_thread(thread, next);
    change_process(pcb, next);

    // Before `EXEC_DONE`, that the parent of a `vfork` waits for.
    if next.former_memory != next.image.addr_space_ptr && !next.is_made(Once::LeaveMemory) {
        crate::process::oom::give_back(|pause| {
            crate::memory::virt::address_space::fork_impl::KERNEL_AS_CLONER.leave_addr_space(next.former_memory, Some(pause));
        });
    }
    pcb.flags.fetch_or(process_flags::EXEC_DONE | process_flags::VFORK_DONE, Ordering::Release);
    pcb.set_state(ProcessState::Running);
    // ExoLedger: immutable trace of each binary load (identity change).
    crate::security::exoledger::exo_ledger_append(crate::security::exoledger::ActionTag::Custom {
        tag: 0x6578_6563, // b"exec"
        data: pcb.pid.0 as u64,
    });
    notify_vfork_completion(pcb.pid);
    pcb.flags.fetch_and(!(process_flags::EXECING | process_flags::REPLACED | process_flags::HALF_NEW), Ordering::Release);
    pcb.next_program.lock().take();
}

fn tell_shield(pcb: &ProcessControlBlock) {
    if crate::syscall::net_bridge::has_the_network_as_a_terminal(pcb.pid.0) {
        // Nothing of the system starts a program like that: it is the usual end of a break-in.
        use crate::security::shield_feed::{event_type, push_event, severity};
        push_event(pcb.pid.0, event_type::PROCESS, severity::CRITICAL, 0, 0, 0);
    }
}

fn change_thread(thread: &mut ProcessThread, next: &NextProgram) {
    // An address of the program before: at the end, the kernel would write there in this one.
    thread.clear_child_tid.store(0, Ordering::Release);
    // The handlers go with the program. The signals that wait stay, as POSIX wants it: one of them may be the order to end.
    reset_signals_on_exec(&thread.sched_tcb);
    thread.sched_tcb.signal_mask.store(next.mask, Ordering::Release);
    thread.mask_before.store(crate::process::signal::wait::NO_SAVED_MASK, Ordering::Release);

    // Update address space in scheduler TCB.
    thread.sched_tcb.cr3_phys = next.image.cr3;
    thread.sched_tcb.fs_base = next.image.tls_base;
    thread.sched_tcb.user_gs_base = 0;

    // Update thread addresses.
    thread.addresses = ThreadAddress {
        entry_point: next.image.entry_point,
        initial_rsp: next.image.initial_stack_top,
        tls_base: next.image.tls_base,
        entry_arg0: next.image.entry_arg0,
        sigaltstack_base: 0,
        sigaltstack_size: 0,
    };
    thread
        .tls_gs_base
        .store(next.image.tls_base, Ordering::Release);

    // P1-05 / PROC-01: execve() does not replace the kernel stack of current thread,
    // but we explicitly republish this kstack in local arch slots to keep
    // TSS.RSP0 / GS:[0x00] invariant visible and self-documented.
    #[cfg(target_os = "none")]
    unsafe {
        let cpu_id = crate::arch::x86_64::smp::percpu::current_cpu_id() as usize;
        let kstack_top = thread.sched_tcb.kstack_top();
        crate::memory::virt::address_space::KERNEL_AS
            .sync_kernel_half_into(crate::memory::core::PhysAddr::new(next.image.cr3));
        crate::arch::x86_64::smp::percpu::set_kernel_rsp(kstack_top);
        crate::arch::x86_64::tss::update_rsp0(cpu_id, kstack_top);
        if crate::arch::x86_64::spectre::kpti::kpti_enabled() {
            crate::arch::x86_64::spectre::kpti::set_current_cr3(next.image.cr3, thread.sched_tcb.kpti_user_cr3());
        }
        crate::arch::x86_64::write_cr3(next.image.cr3);
    }

    // BUG-04 / PROC-01 fix: write IA32_FS_BASE MSR immediately.
    // do_execve() executes in kernel context on current CPU of thread;
    // new TLS base must be active before first userspace instruction.
    // Without this WRMSR, %fs points to old base -> userspace crash upon
    // first TLS access (thread_local!, pthread_self...).
    #[cfg(target_os = "none")]
    unsafe {
        // SAFETY: WRMSR on MSR_FS_BASE = 0xC000_0100 is always defined on
        // x86_64 (AMD64 v0), and MSR is writable from Ring 0. Context
        // is that of the current thread on this CPU — local effect, no contention.
        crate::arch::x86_64::cpu::msr::write_msr(
            crate::arch::x86_64::cpu::msr::MSR_FS_BASE,
            next.image.tls_base,
        );
        // execve() starts fresh: do not re-inject old userspace GS.
        crate::arch::x86_64::cpu::msr::write_msr(
            crate::arch::x86_64::cpu::msr::MSR_KERNEL_GS_BASE,
            0,
        );
    }
}

fn change_process(pcb: &ProcessControlBlock, next: &mut NextProgram) {
    // While the old memory is still that of the process.
    crate::drivers::take_back_memory(pcb.pid.0);

    // Update PCB with new address space while serializing against remote AS pins.
    {
        let _as_guard = pcb.as_lock.lock();
        pcb.cr3.store(next.image.cr3, Ordering::Release);
        pcb.address_space
            .store(next.image.addr_space_ptr, Ordering::Release);
    }
    pcb.signal_tcb_vaddr
        .store(next.image.signal_tcb_vaddr, Ordering::Release);
    pcb.brk_start.store(next.image.brk_start, Ordering::Release);
    pcb.brk_current
        .store(next.image.brk_start, Ordering::Release);
    pcb.set_name_from_path(next.path.as_bytes());
    pcb.set_image_id(next.image.image_id);
    next.once(Once::Files, |next| {
        crate::security::activity::started_a_program(pcb);
        let arguments: Vec<&str> = next.arguments.iter().map(String::as_str).collect();
        crate::security::capability::files::starting(pcb, next.path.as_bytes(), &arguments, next.image.image_id, !next.image.is_of_the_system);
    });
    pcb.flags.fetch_and(!process_flags::FORKED, Ordering::Release);
    next.once(Once::Announce, |_| {
        let announced = pcb.next_service.load(Ordering::Acquire);
        program_started(pcb.pid, ServiceClass::from_number(announced.into()).unwrap_or(ServiceClass::Unknown));
    });
    // Not for the program that it may start in its turn.
    pcb.next_service.store(ServiceClass::Unknown as u8, Ordering::Release);
}
