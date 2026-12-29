//! # arch/x86_64 — x86_64 Architecture Implementation
//!
//! Entry point for all x86_64-specific logic.
//! Exports primitives used by higher layers.

pub mod acpi;
pub mod apic;
pub mod boot;
pub mod boot_display;
pub mod cpu;
pub mod cpu_ops;
pub mod exceptions;
pub mod framebuffer_early;
pub mod gdt;
pub mod idt;
mod blocks;
pub mod image_words;
pub mod irq;
mod irqs_off;
pub mod memory_iface;
pub mod power;
pub mod sched_iface; // FFI bridge arch → scheduler (C ABI exports)
pub mod smp;
pub mod spectre;
pub mod syscall;
pub mod together;
pub mod user_store;
pub mod terminal;
pub mod time;
pub mod tss;
pub mod vga_early;
pub mod virt;

pub use irqs_off::irqs_off;
pub use cpu_ops::*;

use core::sync::atomic::{AtomicBool, Ordering};

// ── Global Constants ─────────────────────────────────────────────────────────

/// First canonical address of the kernel high-half.
pub use crate::arch::constants::KERNEL_BASE;

// ── Global Architecture State ───────────────────────────────────────────────

static ARCH_INITIALIZED: AtomicBool = AtomicBool::new(false);

#[inline]
pub(crate) fn mark_arch_initialized() {
    ARCH_INITIALIZED.store(true, Ordering::Release);
}

#[inline]
pub fn arch_initialized() -> bool {
    ARCH_INITIALIZED.load(Ordering::Acquire)
}

/// Halts the current CPU (irreversible halt)
///
/// # SAFETY
/// Called only from the kernel panic handler or idle loop.
#[inline(never)]
pub fn halt_cpu() -> ! {
    loop {
        // SAFETY: atomic cli+hlt; IF=0 so never awakened — intentional infinite loop.
        unsafe {
            core::arch::asm!("cli", "hlt", options(nomem, nostack));
        }
    }
}

/// What the idle loop and those before it may use of their stack.
const IDLE_STACK: u64 = 512;

/// Starts the idle loop of this processor again.
///
/// # Safety
/// The idle thread is the current one, and what it did is given up.
pub unsafe fn restart_idle() -> ! {
    let stack = smp::percpu::per_cpu(smp::percpu::current_cpu_id() as usize).idle_rsp & !0xF;
    // SAFETY: caller's contract: nothing below is in use. The address that `call` pushes is never used.
    unsafe { core::arch::asm!("mov rsp, {}", "call {}", "ud2", in(reg) stack, sym run_scheduler_idle_from_asm, options(noreturn)) }
}

extern "C" fn run_scheduler_idle_from_asm() -> ! {
    run_scheduler_idle()
}

/// Goes on at `entry`, with this stack and this argument, and with interrupts.
///
/// # Safety
/// Nothing that is on the current stack is needed any more, nor on the new one. `entry` never returns.
pub unsafe fn leave_for(stack_top: u64, entry: u64, argument: u64) -> ! {
    // SAFETY: caller's contract.
    unsafe {
        core::arch::asm!("mov rsp, {}", "sti", "jmp {}", in(reg) stack_top, in(reg) entry, in("rdi") argument, options(noreturn));
    }
}

/// End-of-boot idle loop with active scheduler and IRQs.
///
/// To be used after `kernel_init()`: the boot idle TCB is published, run
/// queues exist, and waiting kthreads/processes must be able to take
/// the CPU. Unlike `halt_cpu()`, this loop keeps interrupts
/// active and attempts explicit scheduling before each `hlt`.
pub fn run_scheduler_idle() -> ! {
    // Where it starts again, if what it does is given up after a fault.
    // SAFETY: Ring 0, and the area of this processor is its own.
    unsafe {
        let here: u64;
        core::arch::asm!("mov {}, rsp", out(reg) here, options(nomem, nostack, preserves_flags));
        smp::percpu::per_cpu_mut(smp::percpu::current_cpu_id() as usize).idle_rsp = here - IDLE_STACK;
    }
    loop {
        // With interrupts off, nothing can be made ready between the search and `hlt`: `sti` only
        // takes effect once `hlt` has started, so the interrupt that tells about it ends `hlt`.
        disable_interrupts();
        crate::exophoenix::recovery::look_after_the_threads();
        let here = crate::scheduler::core::task::CpuId(smp::percpu::current_cpu_id());
        // The clock wakes this processor again and again: it leaves the kernel to the others if nobody waits anywhere.
        if someone_waits(here) {
            smp::kernel_lock::kernel_lock_enter();
            // SAFETY: the calling processor has its idle task, its queue, its IDT and its LAPIC.
            unsafe {
                while crate::scheduler::core::switch::schedule_idle_cpu_once(here)
                    || crate::scheduler::smp::placement::take_from_the_busiest(1)
                {
                    interrupt_window();
                }
            }
            smp::kernel_lock::kernel_lock_leave();
        }
        // SAFETY: idle task: nothing is held, and any interrupt may come.
        unsafe {
            core::arch::asm!("sti", "hlt", options(nomem, nostack));
        }
    }
}

/// True if a thread waits for this processor, or for another one that has too many.
fn someone_waits(here: crate::scheduler::core::task::CpuId) -> bool {
    use crate::scheduler::core::runqueue::{most_waiting_elsewhere, waiting};
    // SAFETY: Ring 0. The task of a processor that has nothing to do is there for good.
    let idle = unsafe { (smp::percpu::read_current_tcb() as *const crate::scheduler::core::task::ThreadControlBlock).as_ref() };
    let is_asked = idle.is_none_or(|idle| idle.need_resched());
    is_asked || waiting(here) != 0 || most_waiting_elsewhere(here) != 0
}

/// Short spin-loop delay (in approximate nanoseconds)
#[inline(always)]
pub fn spin_delay_cycles(cycles: u64) {
    let start = cpu::tsc::read_tsc();
    while cpu::tsc::read_tsc().wrapping_sub(start) < cycles {
        core::hint::spin_loop();
    }
}

/// Full memory barrier (mfence)
#[inline(always)]
pub fn memory_barrier() {
    // SAFETY: architectural instruction without hazardous side effects
    unsafe {
        core::arch::asm!("mfence", options(nostack, preserves_flags));
    }
}

/// Write barrier (sfence)
#[inline(always)]
pub fn store_fence() {
    // SAFETY: same as above
    unsafe {
        core::arch::asm!("sfence", options(nostack, preserves_flags));
    }
}

/// Invalidates a TLB line for the given virtual address
#[inline(always)]
pub fn invlpg(virt_addr: u64) {
    // SAFETY: invlpg is safe — only invalidates a local TLB entry
    unsafe {
        core::arch::asm!(
            "invlpg [{addr}]",
            addr = in(reg) virt_addr,
            options(nostack, preserves_flags)
        );
    }
}

/// Reads CR3 (PML4 Physical address + PCID flags)
#[inline(always)]
pub fn read_cr3() -> u64 {
    let val: u64;
    // SAFETY: reading CR3 — required Ring 0 privilege guaranteed by kernel context
    unsafe {
        core::arch::asm!("mov {val}, cr3", val = out(reg) val, options(nostack, nomem));
    }
    val
}

/// Writes CR3 (triggers TLB flush if PCID != 0 and bit 63 = 0)
///
/// # SAFETY
/// Caller must ensure that `cr3_val` points to a valid PML4
/// and that the return address remains mapped in the new table.
#[inline(always)]
pub unsafe fn write_cr3(cr3_val: u64) {
    crate::memory::virt::address_space::note_root(smp::percpu::try_current_cpu_id().unwrap_or(0) as usize, cr3_val);
    // SAFETY: verification delegated to caller
    unsafe {
        core::arch::asm!("mov cr3, {val}", val = in(reg) cr3_val, options(nostack, nomem));
    }
}

/// Reads CR2 (page fault address)
#[inline(always)]
pub fn read_cr2() -> u64 {
    let val: u64;
    // SAFETY: reading control register — no side effects
    unsafe {
        core::arch::asm!("mov {val}, cr2", val = out(reg) val, options(nostack, nomem));
    }
    val
}

/// Reads CR4 (advanced control flags)
#[inline(always)]
pub fn read_cr4() -> u64 {
    let val: u64;
    // SAFETY: reading control register
    unsafe {
        core::arch::asm!("mov {val}, cr4", val = out(reg) val, options(nostack, nomem));
    }
    val
}

/// Writes CR4
///
/// # SAFETY
/// Caller is responsible for not disabling critical protections
/// (SMEP, SMAP, PCIDE, etc.) without having properly disabled them beforehand.
#[inline(always)]
pub unsafe fn write_cr4(cr4_val: u64) {
    // SAFETY: delegated to caller
    unsafe {
        core::arch::asm!("mov cr4, {val}", val = in(reg) cr4_val, options(nostack, nomem));
    }
}

/// Disables interrupts (cli)
#[inline(always)]
pub fn disable_interrupts() {
    // SAFETY: cli is safe in Ring 0 — only modifies IF in RFLAGS
    unsafe {
        core::arch::asm!("cli", options(nostack, nomem));
    }
}

/// Reads RFLAGS
#[inline(always)]
pub fn read_rflags() -> u64 {
    let flags: u64;
    // SAFETY: reading status register — no side effects
    unsafe {
        core::arch::asm!(
            "pushfq",
            "pop {flags}",
            flags = out(reg) flags,
            options(nostack)
        );
    }
    flags
}

/// Performs an OUT byte to an I/O port
///
/// # SAFETY
/// Caller guarantees that `port` is a valid I/O port and that
/// writing at this moment is coherent with the driver.
#[inline(always)]
pub unsafe fn outb(port: u16, val: u8) {
    // SAFETY: delegated to caller
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") val,
            options(nostack, nomem)
        );
    }
}

/// Performs an IN byte from an I/O port
///
/// # SAFETY
/// Caller guarantees that `port` is a valid I/O port.
#[inline(always)]
pub unsafe fn inb(port: u16) -> u8 {
    let val: u8;
    // SAFETY: delegated to caller
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") port,
            out("al") val,
            options(nostack, nomem)
        );
    }
    val
}

/// Performs an OUT word (16-bit) to an I/O port
///
/// # SAFETY
/// Same as `outb`.
#[inline(always)]
pub unsafe fn outw(port: u16, val: u16) {
    // SAFETY: delegated to caller
    unsafe {
        core::arch::asm!(
            "out dx, ax",
            in("dx") port,
            in("ax") val,
            options(nostack, nomem)
        );
    }
}

/// Performs an IN word (16-bit) from an I/O port
///
/// # SAFETY
/// Same as `inb`.
#[inline(always)]
pub unsafe fn inw(port: u16) -> u16 {
    let val: u16;
    // SAFETY: delegated to caller
    unsafe {
        core::arch::asm!(
            "in ax, dx",
            in("dx") port,
            out("ax") val,
            options(nostack, nomem)
        );
    }
    val
}

/// OUT dword to I/O port
///
/// # SAFETY
/// Same as outb.
#[inline(always)]
pub unsafe fn outl(port: u16, val: u32) {
    // SAFETY: delegated to caller
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") port,
            in("eax") val,
            options(nostack, nomem)
        );
    }
}

/// IN dword from I/O port
///
/// # SAFETY
/// Same as inb.
#[inline(always)]
pub unsafe fn inl(port: u16) -> u32 {
    let val: u32;
    // SAFETY: delegated to caller
    unsafe {
        core::arch::asm!(
            "in eax, dx",
            in("dx") port,
            out("eax") val,
            options(nostack, nomem)
        );
    }
    val
}

/// I/O delay (~1-4µs) — write to port 0x80 (POST debug port)
#[inline(always)]
pub fn io_delay() {
    // SAFETY: port 0x80 is the BIOS/POST debug port — harmless write
    unsafe {
        outb(0x80, 0x00);
    }
}

/// CPU pause primitive used by lock-free loops / fast IPC.
#[no_mangle]
pub extern "C" fn arch_cpu_relax() {
    // SAFETY: `pause` is a hint instruction without architectural side effects.
    unsafe {
        core::arch::asm!("pause", options(nostack, nomem, preserves_flags));
    }
}
