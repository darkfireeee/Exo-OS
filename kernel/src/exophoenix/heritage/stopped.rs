//! Where the programs were when their processors were stopped for good.
//!
//! `INIT` leaves nothing of the registers of a processor. So each of them is first asked by an NMI: it writes down those of the
//! program that it was running, and waits. For a program that was in a system call, or that was waiting for its turn, they are on
//! its stack in the kernel.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::arch::x86_64::apic::ipi;
use crate::arch::x86_64::cpu::{msr, tsc};
use crate::arch::x86_64::exceptions::landing;
use crate::arch::x86_64::exceptions::ExceptionFrame;
use crate::arch::x86_64::smp::percpu;
use crate::scheduler::core::switch::current_thread_raw;

const RUNS: u32 = 0;
const IN_THE_KERNEL: u32 = 1;
const IN_A_PROGRAM: u32 = 2;

struct Place {
    state: AtomicU32,
    frame: UnsafeCell<Option<ExceptionFrame>>,
}

// SAFETY: a processor writes its own frame, then its state. The others only read the frame after that.
unsafe impl Sync for Place {}

static PLACES: [Place; percpu::MAX_CPUS] = [const { Place { state: AtomicU32::new(RUNS), frame: UnsafeCell::new(None) } }; percpu::MAX_CPUS];

/// Writes down what the current program has in this processor. `frame`: what was interrupted.
///
/// # Safety
/// Nothing of this kernel will run on this processor again, but the last steps. Interrupts are off.
pub unsafe fn write_down(frame: Option<&ExceptionFrame>) {
    let Some(place) = PLACES.get(percpu::current_cpu_id() as usize).filter(|place| place.state.load(Ordering::Relaxed) == RUNS) else { return };
    // SAFETY: the current thread is alive, and it runs here only.
    if let Some(thread) = unsafe { current_thread_raw().as_mut() }.filter(|thread| !thread.is_kthread() && !thread.is_idle()) {
        // As a change of thread does. The kernel does not use these registers: they are those of the program, wherever it was.
        // SAFETY: Ring 0, on the processor that has them.
        unsafe {
            if thread.fpu_loaded() {
                crate::scheduler::fpu::save_restore::xsave_current(thread);
            }
            thread.fs_base = msr::read_msr(msr::MSR_FS_BASE);
            thread.user_gs_base = msr::read_msr(msr::MSR_KERNEL_GS_BASE);
        }
        thread.held_end = percpu::held_end();
        thread.landing = percpu::landing();
    }
    let frame = frame.filter(|frame| frame.from_userspace()).copied();
    let state = if frame.is_some() { IN_A_PROGRAM } else { IN_THE_KERNEL };
    // SAFETY: nobody reads it yet, and nobody else writes it.
    unsafe { *place.frame.get() = frame };
    place.state.store(state, Ordering::Release);
}

/// Whether this processor is entering the kernel, or leaving it: for some instructions, where its program is was not noted yet, or
/// is not any more. It is asked again a moment later. `frame`: what the NMI that asks has interrupted.
pub fn is_at_a_door(frame: &ExceptionFrame) -> bool {
    extern "C" {
        static __entry_text_start: u8;
        static __entry_text_end: u8;
    }
    if !frame.from_kernel() {
        return false;
    }
    if (&raw const __entry_text_start as u64..&raw const __entry_text_end as u64).contains(&frame.rip) {
        return true;
    }
    // SAFETY: the current thread is alive.
    let has_a_program = unsafe { current_thread_raw().as_ref() }.is_some_and(|thread| !thread.is_kthread() && !thread.is_idle());
    // That of the interrupt under way, if there is one: an NMI leaves none.
    let is_noted = percpu::landing() != 0;
    // SAFETY: the top of the stack of the current thread, that is mapped.
    has_a_program && !is_noted && !unsafe { &*landing::current_call() }.is_whole()
}

/// Asks all the other processors, up to `count`, to write it down, and waits for them: not longer than one that is lost would need.
pub fn ask_the_others(count: u32) {
    const PATIENCE_MS: u64 = 100;
    let (me, start) = (percpu::current_cpu_id(), tsc::read_tsc());
    let limit = tsc::tsc_ms_to_cycles(PATIENCE_MS);
    let is_ready = |cpu: u32| PLACES[cpu as usize].state.load(Ordering::Acquire) != RUNS;
    while tsc::read_tsc().wrapping_sub(start) < limit {
        let mut are_ready = true;
        for cpu in (0..count).filter(|&cpu| cpu != me && !is_ready(cpu)) {
            are_ready = false;
            ipi::send_ipi_nmi(percpu::per_cpu(cpu as usize).lapic_id as u32);
        }
        if are_ready {
            break;
        }
        tsc::tsc_delay_ms(1);
    }
}

/// Whether this processor has said what it had. Otherwise the program that it was running cannot go on.
pub fn is_known(cpu: u32) -> bool {
    PLACES.get(cpu as usize).is_some_and(|place| place.state.load(Ordering::Acquire) != RUNS)
}

/// The registers of the program that this processor was running, if it was not in the kernel for it.
pub fn in_a_program(cpu: u32) -> Option<ExceptionFrame> {
    let place = PLACES.get(cpu as usize).filter(|place| place.state.load(Ordering::Acquire) == IN_A_PROGRAM)?;
    // SAFETY: written before the state, and never again.
    unsafe { *place.frame.get() }
}
