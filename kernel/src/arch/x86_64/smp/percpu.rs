//! # arch/x86_64/smp/percpu.rs — Per-CPU Data (GS Segment)
//!
//! Each CPU possesses a private data area accessible via the GS register.
//! The GS layout is FIXED and shared between ASM (syscall_entry_asm, exception stubs)
//! and Rust code.
//!
//! ## GS Layout (fixed offsets — DO NOT change without updating ASM stubs)
//! ```
//! gs:[0x00]  = u64 : kernel_rsp    — syscall stack of current thread (kernel RSP)
//! gs:[0x08]  = u64 : user_rsp      — userspace RSP saved during syscall
//! gs:[0x10]  = u64 : cpu_id        — logical CPU identifier (0-based)
//! gs:[0x18]  = u64 : lapic_id      — current CPU APIC ID
//! gs:[0x20]  = u64 : current_tcb   — current thread TCB pointer
//! gs:[0x28]  = u64 : idle_rsp      — idle stack RSP for this CPU
//! gs:[0x30]  = u32 : preempt_depth — how many guards forbid to change thread (`scheduler/core/preempt.rs`)
//! gs:[0x38]  = u64 : irq_depth     — IRQ nesting depth
//! gs:[0x40]  = u64 : kpti_kernel_cr3 — kernel CR3 for syscall entry
//! gs:[0x48]  = u64 : kpti_user_cr3   — user CR3 for syscall exit
//! gs:[0x50]  = u64 : syscall_scratch — ASM scratch during CR3 switch
//! gs:[0x58]  = u64 : held_end      — end of the list of locks of current thread (`scheduler/sync/held.rs`)
//! gs:[0x60]  = u64 : landing       — where to go back if this work is given up (`exceptions/landing.rs`)
//! gs:[0x68]  = u64 : current_again — `!current_tcb`
//! gs:[0x70]  = u64 : door          — which way between a program and the kernel was taken last ([`door`])
//! ```

use crate::arch::x86_64::cpu::msr;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const MAX_CPUS: usize = 256;

// ── Online CPU Counter ────────────────────────────────────────────────────────

#[link_section = ".data.settled"]
static ONLINE_CPU_COUNT: AtomicU32 = AtomicU32::new(0);

/// Returns the number of currently initialized CPUs (BSP + reported APs)
#[inline(always)]
pub fn cpu_count() -> u32 {
    ONLINE_CPU_COUNT.load(Ordering::Acquire)
}

// ── PerCpuData Structure ──────────────────────────────────────────────────────

/// Per-CPU data — stored in .percpu section or in a static table
///
/// Aligned to 64 bytes to prevent false sharing between CPUs.
#[repr(C, align(64))]
pub struct PerCpuData {
    // Fields accessed from ASM — FIXED offsets (see module doc)
    pub kernel_rsp: u64,      // 0x00
    pub user_rsp: u64,        // 0x08
    pub cpu_id: u64,          // 0x10
    pub lapic_id: u64,        // 0x18
    pub current_tcb: u64,     // 0x20 (opaque pointer, cast to extern TCB)
    pub idle_rsp: u64,        // 0x28
    pub preempt_depth: u64,   // 0x30
    pub irq_depth: u64,       // 0x38
    pub kpti_kernel_cr3: u64, // 0x40
    pub kpti_user_cr3: u64,   // 0x48
    pub syscall_scratch: u64, // 0x50
    pub held_end: u64,        // 0x58
    pub landing: u64,         // 0x60
    /// `!current_tcb`: which of the two is right, after a fault, is told by the queue of this processor ([`mend_current`]).
    pub current_again: u64,   // 0x68
    pub door: u64,            // 0x70

    // Rust data (offsets unconstrained by ASM)
    pub online: bool,
    pub bsp: bool,
    pub nmi_in_progress: bool,

    /// Context switch counter on this CPU
    pub ctx_switch_count: u64,
    /// IRQ counters per vector (256 entries, shared with idt::irq_counter)
    pub irq_counts: [u64; 256],
    /// TSC timestamp of last context switch
    pub last_switch_tsc: u64,
    /// TSC timestamp of last timer tick
    pub last_tick_tsc: u64,

    _pad: [u8; 0], // guarantees 64-byte alignment
}

const _: () = assert!(
    core::mem::size_of::<PerCpuData>() <= 4096,
    "PerCpuData must fit in one page"
);
const _: () = assert!(
    core::mem::offset_of!(PerCpuData, current_tcb) == 0x20,
    "PerCpuData.current_tcb must stay at GS:0x20"
);
const _: () = assert!(
    core::mem::offset_of!(PerCpuData, irq_depth) == 0x38,
    "PerCpuData.irq_depth must stay at GS:0x38"
);
const _: () = assert!(
    core::mem::offset_of!(PerCpuData, preempt_depth) == 0x30,
    "PerCpuData.preempt_depth must stay at GS:0x30"
);
const _: () = assert!(
    core::mem::offset_of!(PerCpuData, held_end) == 0x58 && core::mem::offset_of!(PerCpuData, landing) == 0x60 && core::mem::offset_of!(PerCpuData, current_again) == 0x68,
    "PerCpuData.held_end, landing and current_again must stay at GS:0x58, GS:0x60 and GS:0x68"
);
const _: () = assert!(core::mem::offset_of!(PerCpuData, door) == 0x70, "PerCpuData.door must stay at GS:0x70");

/// What the entries and the exits write in `gs:[0x70]`, as soon as `rax` is in `gs:[0x50]`: for a fault that comes while the registers
/// of the program are on their way (`exophoenix/doors.rs`).
pub mod door {
    pub const CALL_ENTERS: u64 = 1;
    pub const CALL_LEAVES: u64 = 2;
    pub const INTERRUPT_ENTERS: u64 = 3;
    pub const INTERRUPT_LEAVES: u64 = 4;
}

/// The last door, then what they keep aside of a program: its `rax`, its stack, and its tables.
pub fn at_the_doors() -> [u64; 4] {
    let own = per_cpu_ptr(current_cpu_id() as usize);
    // SAFETY: the area of this processor. The entries change it, and nothing else that runs here.
    unsafe { [&raw const (*own).door, &raw const (*own).syscall_scratch, &raw const (*own).user_rsp, &raw const (*own).kpti_user_cr3].map(|word| word.read_volatile()) }
}

// ── Global Per-CPU Data Table ─────────────────────────────────────────────────

/// Static table — one PerCpuData per potential CPU
///
/// Zero-initialized at boot, then configured by `init_percpu_for_bsp/ap`.
/// Placed in `.data.percpu` to remain outside `.rodata`: these slots are
/// mutable by design and take part in the syscall/IRQ path.
#[repr(align(64))]
struct PerCpuTable(UnsafeCell<[PerCpuData; MAX_CPUS]>);

// SAFETY: mutable accesses are disciplined per-CPU via `per_cpu_mut()`.
unsafe impl Sync for PerCpuTable {}

#[link_section = ".data.percpu"]
static PER_CPU_TABLE: PerCpuTable = PerCpuTable(
    // SAFETY: [0u8; size_of::<[PerCpuData; MAX_CPUS]>] valid for #[repr(C,align(64))] zeros-init.
    UnsafeCell::new(unsafe {
        core::mem::transmute::<[u8; core::mem::size_of::<[PerCpuData; MAX_CPUS]>()], [PerCpuData; MAX_CPUS]>(
            [0u8; core::mem::size_of::<[PerCpuData; MAX_CPUS]>()],
        )
    }),
);

#[inline(always)]
fn per_cpu_ptr(cpu_id: usize) -> *mut PerCpuData {
    // SAFETY: a pointer in the table, that nothing dereferences here.
    unsafe { (*PER_CPU_TABLE.0.get()).as_mut_ptr().add(cpu_id) }
}

// ── Access by CPU ID ──────────────────────────────────────────────────────────

/// Returns an immutable reference to data for CPU `cpu_id`
///
/// # Panics
/// If `cpu_id >= MAX_CPUS`.
#[inline]
pub fn per_cpu(cpu_id: usize) -> &'static PerCpuData {
    // SAFETY: shared read of a per-CPU slot. Mutations of this slot are
    // reserved for the owner CPU or exclusive initialization phases.
    unsafe { &*per_cpu_ptr(cpu_id) }
}

/// Returns a mutable reference to data for CPU `cpu_id`
///
/// # Safety
/// Caller must guarantee that no other context simultaneously accesses
/// this CPU's data (invariant upheld as each CPU accesses its own data).
#[inline]
pub unsafe fn per_cpu_mut(cpu_id: usize) -> &'static mut PerCpuData {
    // SAFETY: PER_CPU_TABLE is a static table mutable via UnsafeCell;
    // each CPU exclusively accesses its own entry.
    &mut *per_cpu_ptr(cpu_id)
}

/// Returns current CPU ID by reading GS:[0x10]
#[inline]
pub fn current_cpu_id() -> u32 {
    #[cfg(test)]
    {
        0
    }
    #[cfg(not(test))]
    {
        let id: u64;
        // SAFETY: GS:[0x10] is initialized during percpu init of this CPU
        unsafe {
            core::arch::asm!("mov {}, gs:[0x10]", out(reg) id, options(nostack, nomem));
        }
        id as u32
    }
}

#[inline(always)]
fn percpu_table_bounds() -> (u64, u64) {
    let base = per_cpu_ptr(0) as u64;
    let len = (core::mem::size_of::<PerCpuData>() * MAX_CPUS) as u64;
    (base, base.saturating_add(len))
}

#[inline(always)]
pub fn is_kernel_percpu_gs_base(gs_base: u64) -> bool {
    let (base, end) = percpu_table_bounds();
    gs_base >= base && gs_base < end
}

/// The first processor has its area. The others get theirs before their interrupts.
///
/// Asked at each interrupt, instead of the register itself: one wrong bit in the instruction that reads it makes the one that writes
/// it, and nothing can be found any more.
#[inline(always)]
pub fn has_areas() -> bool {
    HAS_AREAS.load(Ordering::Relaxed)
}

#[link_section = ".data.settled"]
static HAS_AREAS: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub fn try_current_cpu_id() -> Option<u32> {
    // SAFETY: privileged MSR read in Ring 0. We verify GS base before
    // any `gs:[...]` access to avoid a recursive fault in handler.
    let gs_base = unsafe { msr::read_msr(msr::MSR_GS_BASE) };
    if !is_kernel_percpu_gs_base(gs_base) {
        return None;
    }
    Some(current_cpu_id())
}

// ─────────────────────────────────────────────────────────────────────────────
// C ABI EXPORT — scheduler/core/preempt.rs interface (RULE SCHED-01 DOC3)
// ─────────────────────────────────────────────────────────────────────────────

/// Returns logical ID of current CPU (C ABI export).
///
/// Called from `scheduler::core::preempt` to access per-CPU counter.
/// Reads GS:[0x10] lock-free (inherently atomic per-CPU).
///
/// # Safety
/// GS must be initialized on this CPU (guaranteed after `init_percpu_for_bsp/ap`).
#[no_mangle]
pub unsafe extern "C" fn arch_current_cpu() -> u32 {
    current_cpu_id()
}

/// Puts the number of this processor back into its area, and returns it: a fault may have changed it, and everything that each
/// processor has of its own is found by it. `None`: this is no area.
pub fn mend_number() -> Option<usize> {
    if cfg!(test) {
        return Some(0);
    }
    // SAFETY: Ring 0. This register exists on every x86_64.
    let area = unsafe { crate::arch::x86_64::cpu::msr::read_msr(crate::arch::x86_64::cpu::msr::MSR_GS_BASE) };
    let cpu = area.checked_sub(per_cpu_ptr(0) as u64)? as usize / core::mem::size_of::<PerCpuData>();
    if cpu >= MAX_CPUS {
        return None;
    }
    // SAFETY: the area of this processor, that nobody else writes.
    unsafe { (*per_cpu_ptr(cpu)).cpu_id = cpu as u64 };
    Some(cpu)
}

/// Puts back which thread runs here, if something has changed it: everything is found by it. `queue`: what the queue of this
/// processor says.
///
/// # Safety
/// After [`mend_number`].
pub unsafe fn mend_current(cpu: usize, queue: u64) {
    // SAFETY: the area of this processor, that nobody else writes.
    let area = unsafe { &mut *per_cpu_ptr(cpu) };
    let current = most_likely(area.current_tcb, !area.current_again, queue);
    (area.current_tcb, area.current_again) = (current, !current);
}

/// At each entry of the kernel, with interrupts off: a wrong thread would be changed instead of the one that runs here.
#[inline(always)]
pub fn check_current() {
    #[cfg(not(test))]
    {
        let sum: u64;
        // SAFETY: GS points to the area of this processor.
        unsafe { core::arch::asm!("mov {0}, gs:[0x20]", "xor {0}, gs:[0x68]", out(reg) sum, options(nostack, readonly)) };
        if sum != u64::MAX {
            find_current();
        }
    }
}

#[cfg(not(test))]
#[cold]
#[inline(never)]
fn find_current() {
    use crate::scheduler::core::{runqueue, task::CpuId};
    if let Some(cpu) = mend_number() {
        // SAFETY: the queue of this processor, that nobody else changes: only read.
        unsafe {
            let queue = runqueue::run_queue(CpuId(cpu as u32)).current.map_or(0, |thread| thread.as_ptr() as u64);
            mend_current(cpu, queue);
        }
    }
}

fn most_likely(first: u64, second: u64, third: u64) -> u64 {
    if second == third { second } else { first }
}

/// Where the list of locks of the current thread ends.
#[inline(always)]
pub fn held_end() -> u64 {
    #[cfg(test)]
    {
        0
    }
    #[cfg(not(test))]
    {
        let end: u64;
        // SAFETY: GS points to the area of this processor.
        unsafe { core::arch::asm!("mov {}, gs:[0x58]", out(reg) end, options(nostack, preserves_flags, readonly)) };
        end
    }
}

/// # Safety
/// `end` is that of the list of the current thread.
#[inline(always)]
pub unsafe fn set_held_end(end: u64) {
    #[cfg(test)]
    let _ = end;
    #[cfg(not(test))]
    // SAFETY: GS points to the area of this processor. What was written in the list stays before it.
    unsafe {
        core::arch::asm!("mov gs:[0x58], {}", in(reg) end, options(nostack, preserves_flags));
    }
}

/// Where to go back if the current work is given up: a `Landing`, 0 for a system call.
#[inline(always)]
pub fn landing() -> u64 {
    #[cfg(test)]
    {
        0
    }
    #[cfg(not(test))]
    {
        let landing: u64;
        // SAFETY: GS points to the area of this processor.
        unsafe { core::arch::asm!("mov {}, gs:[0x60]", out(reg) landing, options(nostack, preserves_flags, readonly)) };
        landing
    }
}

/// # Safety
/// `landing` is that of the current thread, or 0.
#[inline(always)]
pub unsafe fn set_landing(landing: u64) {
    #[cfg(test)]
    let _ = landing;
    #[cfg(not(test))]
    // SAFETY: GS points to the area of this processor.
    unsafe {
        core::arch::asm!("mov gs:[0x60], {}", in(reg) landing, options(nostack, preserves_flags));
    }
}

/// Writes current TCB pointer into `gs:[0x20]`.
///
/// Called by scheduler immediately after a context switch, ensuring
/// syscall/exception path always finds the proper current thread.
#[inline(always)]
pub fn set_current_tcb(tcb: *mut crate::scheduler::core::task::ThreadControlBlock) {
    #[cfg(test)]
    {
        let _ = tcb;
    }
    #[cfg(not(test))]
    {
        let tcb_ptr = tcb as u64;
        // SAFETY: GS points to a valid per-CPU area initialized at boot.
        // Offset 0x20 corresponds to `current_tcb` field of PerCpuData layout.
        unsafe {
            core::arch::asm!(
                "mov gs:[0x20], {}",
                "mov gs:[0x68], {}",
                in(reg) tcb_ptr,
                in(reg) !tcb_ptr,
                options(nostack, preserves_flags),
            );
        }
    }
}

/// Reads current value of slot `gs:[0x20]` (`current_tcb`).
///
/// Useful for instrumentation/debug and P2-7 tests.
///
/// # Safety
/// GS must already point to a valid per-CPU area.
#[inline(always)]
pub unsafe fn read_current_tcb() -> u64 {
    #[cfg(test)]
    {
        0
    }
    #[cfg(not(test))]
    {
        let tcb: u64;
        core::arch::asm!(
            "mov {}, gs:[0x20]",
            out(reg) tcb,
            options(nostack, preserves_flags),
        );
        tcb
    }
}

/// Reads `current_tcb` only if GS points to a valid kernel per-CPU area.
///
/// Exception handlers can be invoked in sensitive windows
/// (syscall/KPTI return, nested kernel fault). In those paths, reading
/// `gs:[0x20]` directly could cascade the initial fault into
/// `CR2=0x20`. This API makes the contract explicit.
///
/// # Safety
/// Executable strictly from Ring 0 in contexts where RDMSR is permitted.
#[inline(always)]
pub unsafe fn try_read_current_tcb() -> Option<u64> {
    let gs_base = unsafe { msr::read_msr(msr::MSR_GS_BASE) };
    if !is_kernel_percpu_gs_base(gs_base) {
        return None;
    }
    Some(unsafe { read_current_tcb() })
}

/// Marks this CPU as running an interrupt handler for as long as it lives (`gs:[0x38]`).
///
/// Drop it before any context switch: past that point the CPU runs a task again.
pub struct InterruptScope {
    counted: bool,
}

impl InterruptScope {
    #[inline(always)]
    pub fn enter() -> Self {
        let counted = has_areas();
        if counted {
            add_irq_depth(1);
        }
        Self { counted }
    }
}

impl Drop for InterruptScope {
    #[inline(always)]
    fn drop(&mut self) {
        if self.counted {
            add_irq_depth(-1);
        }
    }
}

#[inline(always)]
fn add_irq_depth(delta: i64) {
    #[cfg(test)]
    let _ = delta;
    #[cfg(not(test))]
    // SAFETY: GS points to this CPU's per-CPU area; offset 0x38 = irq_depth.
    unsafe {
        core::arch::asm!("add qword ptr gs:[0x38], {}", in(reg) delta, options(nostack));
    }
}

/// One more guard keeps the current thread here (`scheduler/core/preempt.rs`).
#[cfg(not(test))]
#[inline(always)]
pub fn raise_preempt_depth() {
    // SAFETY: GS points to the area of this processor. The compiler moves nothing across it.
    unsafe {
        core::arch::asm!("add dword ptr gs:[0x30], 1", options(nostack));
    }
}

/// One less.
#[cfg(not(test))]
#[inline(always)]
pub fn lower_preempt_depth() {
    // SAFETY: as above.
    unsafe {
        core::arch::asm!("sub dword ptr gs:[0x30], 1", options(nostack));
    }
}

#[cfg(not(test))]
#[inline(always)]
pub fn preempt_depth() -> i32 {
    let depth: i32;
    // SAFETY: GS points to the area of this processor.
    unsafe { core::arch::asm!("mov {:e}, gs:[0x30]", out(reg) depth, options(nostack, preserves_flags, readonly)) };
    depth
}

/// # Safety
/// No guard that is alive will be dropped.
#[cfg(not(test))]
#[inline(always)]
pub unsafe fn set_preempt_depth(depth: i32) {
    // SAFETY: GS points to the area of this processor.
    unsafe {
        core::arch::asm!("mov dword ptr gs:[0x30], {:e}", in(reg) depth, options(nostack, preserves_flags));
    }
}

/// Puts back what it was when the work that is given up began: its `InterruptScope` will never be dropped.
///
/// # Safety
/// Nothing of this work will run any more.
pub unsafe fn set_irq_depth(depth: u64) {
    #[cfg(test)]
    let _ = depth;
    #[cfg(not(test))]
    // SAFETY: GS points to the area of this processor.
    unsafe {
        core::arch::asm!("mov gs:[0x38], {}", in(reg) depth, options(nostack, preserves_flags));
    }
}

/// Interrupt nesting depth of this CPU. GS must hold the kernel per-CPU area.
#[inline(always)]
pub fn irq_depth() -> u64 {
    #[cfg(test)]
    {
        0
    }
    #[cfg(not(test))]
    {
        let depth: u64;
        // SAFETY: GS points to this CPU's per-CPU area; offset 0x38 = irq_depth.
        unsafe {
            core::arch::asm!("mov {}, gs:[0x38]", out(reg) depth, options(nostack, preserves_flags));
        }
        depth
    }
}

/// Updates slot `gs:[0x08]` with the userspace stack pointer restored by `SYSRETQ`.
///
/// # Safety
/// Kernel GS must be active (after `SWAPGS`).
#[inline(always)]
pub unsafe fn set_user_rsp(user_rsp: u64) {
    #[cfg(test)]
    {
        let _ = user_rsp;
    }
    #[cfg(not(test))]
    {
        core::arch::asm!(
            "mov qword ptr gs:[0x08], {rsp}",
            rsp = in(reg) user_rsp,
            options(nostack, nomem),
        );
    }
}

/// Updates slot `gs:[0x00]` with the incoming thread's kernel stack.
///
/// INVARIANT P1-5: called in `context_switch()` after each selection
/// of next thread, before resuming userspace/syscall execution.
///
/// # Safety
/// `kstack_top` must be a valid kernel stack address for the current
/// thread (ABI alignment, kernel mapping present).
#[inline(always)]
pub unsafe fn set_kernel_rsp(kstack_top: u64) {
    #[cfg(test)]
    {
        let _ = kstack_top;
    }
    #[cfg(not(test))]
    {
        core::arch::asm!(
            "mov gs:[0x00], {}",
            in(reg) kstack_top,
            options(nostack, preserves_flags),
        );
    }
}

/// Top of the kernel stack of the current thread.
#[inline(always)]
pub fn kernel_rsp() -> u64 {
    #[cfg(test)]
    {
        0
    }
    #[cfg(not(test))]
    {
        let rsp: u64;
        // SAFETY: GS points to the area of this processor.
        unsafe { core::arch::asm!("mov {}, gs:[0x00]", out(reg) rsp, options(nostack, preserves_flags, readonly)) };
        rsp
    }
}

/// Publishes CR3 values used by KPTI syscall stub.
#[inline(always)]
pub fn set_kpti_cr3_slots(kernel_cr3: u64, user_cr3: u64) {
    #[cfg(test)]
    {
        let _ = (kernel_cr3, user_cr3);
    }
    #[cfg(not(test))]
    {
        // SAFETY: GS points to a valid per-CPU area. Offsets 0x40/0x48
        // are read directly by syscall_entry_asm before/after Rust handler.
        unsafe {
            core::arch::asm!(
                "mov gs:[0x40], {kernel}",
                "mov gs:[0x48], {user}",
                kernel = in(reg) kernel_cr3,
                user = in(reg) user_cr3,
                options(nostack, preserves_flags),
            );
        }
    }
}

// ── Initialization ────────────────────────────────────────────────────────────

/// Initializes per-CPU data for BSP (CPU 0)
///
/// Called from `boot::early_init` before any other use of GS.
pub fn init_percpu_for_bsp(kernel_stack_top: u64, lapic_id: u32) {
    // SAFETY: exclusive access to CPU 0 during boot (APs not yet started)
    let data = unsafe { per_cpu_mut(0) };
    data.cpu_id = 0;
    data.lapic_id = lapic_id as u64;
    // NOTE P1-5: boot thread initialization only.
    // After first context switch, `set_kernel_rsp()` maintains
    // invariant gs:[0x00] == kernel stack of current thread.
    data.kernel_rsp = kernel_stack_top;
    data.online = true;
    data.bsp = true;

    // Point GS_BASE to this structure.
    let addr = data as *const PerCpuData as u64;
    // SAFETY: MSR_GS_BASE write from Ring 0
    unsafe {
        msr::write_msr(msr::MSR_GS_BASE, addr);
    }
    // MSR_KERNEL_GS_BASE contains userspace "shadow" GS.
    // At boot no valid userspace TLS exists yet, so initial value
    // must remain zero and specifically not point to per-CPU area.
    // SAFETY: MSR_KERNEL_GS_BASE write
    unsafe {
        msr::write_msr(msr::MSR_KERNEL_GS_BASE, 0);
    }
    HAS_AREAS.store(true, Ordering::Release);
    ONLINE_CPU_COUNT.fetch_add(1, Ordering::Release);
}

/// Initializes per-CPU data for an AP
///
/// Called from AP trampoline, before scheduler activation.
pub fn init_percpu_for_ap(cpu_id: u32, kernel_stack_top: u64, lapic_id: u32) {
    if cpu_id as usize >= MAX_CPUS {
        return;
    }
    // SAFETY: unique cpu_id, AP initializes its own data
    let data = unsafe { per_cpu_mut(cpu_id as usize) };
    data.cpu_id = cpu_id as u64;
    data.lapic_id = lapic_id as u64;
    // NOTE P1-5: initial value for bootstrap AP thread.
    // Scheduler refreshes this slot subsequently via `set_kernel_rsp()`.
    data.kernel_rsp = kernel_stack_top;
    data.online = true;
    data.bsp = false;

    let addr = data as *const PerCpuData as u64;
    // SAFETY: MSR writes from Ring 0 on current AP
    unsafe {
        msr::write_msr(msr::MSR_GS_BASE, addr);
        msr::write_msr(msr::MSR_KERNEL_GS_BASE, 0);
    }
    ONLINE_CPU_COUNT.fetch_add(1, Ordering::Release);
}

// ── P2-7 Preparation: kernel_rsp template test ───────────────────────────────

#[cfg(test)]
mod p2_7_gs_tests {
    use super::*;

    /// Any bit of any of the three.
    #[test]
    fn the_current_thread_is_told_three_times() {
        const RIGHT: u64 = 0xffff_8000_0123_4580;
        for wrong in (0..64).map(|bit| RIGHT ^ 1 << bit) {
            assert_eq!([most_likely(wrong, RIGHT, RIGHT), most_likely(RIGHT, wrong, RIGHT), most_likely(RIGHT, RIGHT, wrong)], [RIGHT; 3]);
        }
        // In the middle of a switch, the queue is late.
        assert_eq!(most_likely(RIGHT, RIGHT, 0), RIGHT);
    }

    /// P2-7 / Test 1 — gs:[0x20] current_tcb: write then read back.
    ///
    /// Requires Ring 0 + initialized per-CPU GS → ignored on host.
    /// Run under QEMU via kernel harness.
    #[test]
    #[cfg_attr(not(target_os = "none"), ignore = "P2-7: Ring 0 + GS requis")]
    fn current_tcb_write_read_roundtrip() {
        let fake_tcb_a: u64 = 0xFFFF_8000_DEAD_0000;
        let fake_tcb_b: u64 = 0xFFFF_8000_BEEF_0000;

        unsafe {
            set_current_tcb(fake_tcb_a as *mut crate::scheduler::core::task::ThreadControlBlock);
            assert_eq!(
                read_current_tcb(),
                fake_tcb_a,
                "gs:[0x20] doit refléter la valeur écrite (TCB thread A)"
            );

            set_current_tcb(fake_tcb_b as *mut crate::scheduler::core::task::ThreadControlBlock);
            assert_eq!(
                read_current_tcb(),
                fake_tcb_b,
                "gs:[0x20] doit changer après switch vers thread B"
            );
        }
    }

    /// P2-7 / Test 2 — gs:[0x00] kernel_rsp: invariant updated upon switch.
    ///
    /// Requires Ring 0 + initialized per-CPU GS → ignored on host.
    #[test]
    #[cfg_attr(not(target_os = "none"), ignore = "P2-7: Ring 0 + GS requis")]
    fn kernel_rsp_updated_on_switch() {
        let kstack_a: u64 = 0xFFFF_8000_0000_0000;
        let kstack_b: u64 = 0xFFFF_8000_0001_0000;
        let fake_tcb: u64 = 0xFFFF_8000_ABCD_0000;

        unsafe {
            set_kernel_rsp(kstack_a);
            assert_eq!(
                kernel_rsp(),
                kstack_a,
                "gs:[0x00] doit refléter kstack du thread A"
            );

            set_kernel_rsp(kstack_b);
            assert_eq!(
                kernel_rsp(),
                kstack_b,
                "gs:[0x00] doit changer après switch vers thread B"
            );

            // Verify that both slots are independent
            set_current_tcb(fake_tcb as *mut crate::scheduler::core::task::ThreadControlBlock);
            assert_ne!(
                kernel_rsp(),
                read_current_tcb(),
                "gs:[0x00] et gs:[0x20] sont des slots distincts"
            );
        }
    }
}
