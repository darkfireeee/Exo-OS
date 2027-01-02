//! # arch/x86_64/tss.rs — Task State Segment (TSS) x86_64
//!
//! Manages per-CPU TSS with IST stacks for handling
//! critical exceptions (Double Fault, NMI, Machine Check, etc.).
//!
//! ## Memory Structure
//! - TSS 104 bytes (AMD64 ABI)
//! - 4 static IST stacks + 3 guarded early-pool stacks
//! - RSP0: kernel stack (Ring 3 → Ring 0 entry)
//!
//! ## IST Assignments (Exo-OS)
//! - IST1: ExoPhoenix IPIs (0xF0/0xF1/0xF2)
//! - IST2: #PF (hardening)
//! - IST3: NMI fallback (early-pool, guarded)
//! - IST4: Double Fault (#DF)
//! - IST5: Machine Check (#MC)
//! - IST6: Debug (#DB)
//! - IST7: static reserve

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::cpu::topology::MAX_CPUS;

// ── Constants ─────────────────────────────────────────────────────────────────

/// Size of an IST stack (16 KiB = 4 pages)
pub const IST_STACK_SIZE: usize = 16 * 1024;

/// Size of an IST guard page (4 KiB = 1 page)
const IST_GUARD_SIZE: usize = 4096;

/// IST index for critical ExoPhoenix IPIs (0xF0/0xF1/0xF2)
pub const IST_EXOPHOENIX_IPI: usize = 0; // IST1

/// IST index for #PF (hardening against corrupted stack)
pub const IST_PAGE_FAULT: usize = 1; // IST2

/// IST index for NMI
pub const IST_NMI: usize = 2; // IST3

/// IST index for Double Fault
pub const IST_DOUBLE_FAULT: usize = 3; // IST4

/// IST index for Machine Check
pub const IST_MACHINE_CHECK: usize = 4; // IST5

/// IST index for Debug (#DB)
pub const IST_DEBUG: usize = 5; // IST6

/// Number of Kernel B IST stacks allocated via early pool.
const GUARDED_IST_STACKS_PER_CPU: usize = 3; // ExoPhoenix + #PF + NMI fallback

/// Slot size: 1 guard page + 1 IST stack.
const GUARDED_IST_SLOT_SIZE: usize = IST_GUARD_SIZE + IST_STACK_SIZE;

/// A stack of the image of the kernel, and a page below it that [`take_guards_away`] takes out of the tables: what does not fit in the
/// stack is a fault, and not a change of what was put there by the linker.
#[repr(C, align(4096))]
pub struct Guarded<const SIZE: usize> {
    guard: [u8; IST_GUARD_SIZE],
    stack: [u8; SIZE],
}

impl<const SIZE: usize> Guarded<SIZE> {
    pub const EMPTY: Self = Self { guard: [0; IST_GUARD_SIZE], stack: [0; SIZE] };

    pub fn guard(&self) -> u64 {
        self.guard.as_ptr() as u64
    }

    /// Where the stack starts: it grows downwards.
    pub fn top(&self) -> u64 {
        self.stack.as_ptr() as u64 + SIZE as u64
    }
}

/// Total early pool size for all Kernel B IST stacks.
const EARLY_IST_POOL_SIZE: usize = MAX_CPUS * GUARDED_IST_STACKS_PER_CPU * GUARDED_IST_SLOT_SIZE;

// ── TSS Structure ─────────────────────────────────────────────────────────────

/// x86_64 TSS (104 bytes, 16-byte aligned — Intel SDM Vol. 3A Figure 8-11)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct TaskStateSegment {
    _reserved0: u32,
    /// Privilege-level stacks (RSP0 = Ring 3 → Ring 0 entry)
    pub rsp: [u64; 3], // RSP0, RSP1, RSP2 (offsets 0x04..0x1C)
    _reserved1: u64,   // offset 0x1C..0x24 (8 bytes per x86_64 hardware spec)
    /// Interrupt Stack Table (7 entries)
    pub ist: [u64; 7], // IST1-IST7 (offsets 0x24..0x5C)
    _reserved2: u64,   // offset 0x5C..0x64 (8 bytes)
    _reserved3: u16,   // offset 0x64..0x66 (2 bytes)
    /// Offset of I/O Permission Bitmap (set to TSS size = no IOPB)
    pub iopb_offset: u16, // offset 0x66..0x68 (2 bytes)
}

const _: () = {
    assert!(core::mem::size_of::<TaskStateSegment>() == 104);
    assert!(core::mem::offset_of!(TaskStateSegment, rsp) == 0x04);
    assert!(core::mem::offset_of!(TaskStateSegment, ist) == 0x24);
    assert!(core::mem::offset_of!(TaskStateSegment, iopb_offset) == 0x66);
};

impl TaskStateSegment {
    pub const fn zero() -> Self {
        Self {
            _reserved0: 0,
            rsp: [0u64; 3],
            _reserved1: 0,
            ist: [0u64; 7],
            _reserved2: 0,
            _reserved3: 0,
            iopb_offset: core::mem::size_of::<TaskStateSegment>() as u16,
        }
    }
}

// ── Per-CPU IST Stacks ────────────────────────────────────────────────────────

/// IST stacks for a CPU (statically allocated). Each has its own pages: programs have the last one in their
/// tables (KPTI), and nothing else may be there.
#[repr(C)]
struct PerCpuStacks {
    /// Double Fault stack
    df_stack: Guarded<IST_STACK_SIZE>,
    /// Machine Check stack
    mc_stack: Guarded<IST_STACK_SIZE>,
    /// Debug stack
    db_stack: Guarded<IST_STACK_SIZE>,
    /// IST7 stack (reserved)
    ist7_stack: Guarded<IST_STACK_SIZE>,
}

impl PerCpuStacks {
    const EMPTY: Self = Self { df_stack: Guarded::EMPTY, mc_stack: Guarded::EMPTY, db_stack: Guarded::EMPTY, ist7_stack: Guarded::EMPTY };

    fn all(&self) -> [&Guarded<IST_STACK_SIZE>; 4] {
        [&self.df_stack, &self.mc_stack, &self.db_stack, &self.ist7_stack]
    }
}

/// Static per-CPU TSS (limit: MAX_CPUS)
static mut CPU_TSS: [TaskStateSegment; MAX_CPUS] = [TaskStateSegment::zero(); MAX_CPUS];
static mut CPU_STACKS: [PerCpuStacks; MAX_CPUS] = [PerCpuStacks::EMPTY; MAX_CPUS];

#[repr(C, align(4096))]
struct EarlyIstPool {
    bytes: [u8; EARLY_IST_POOL_SIZE],
}

static mut EARLY_IST_POOL: EarlyIstPool = EarlyIstPool {
    bytes: [0u8; EARLY_IST_POOL_SIZE],
};
static EARLY_IST_NEXT: AtomicUsize = AtomicUsize::new(0);

static TSS_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Allocates a guarded IST stack from the early pool (heapless).
///
/// Slot layout: [guard page 4 KiB][stack 16 KiB]
/// [`take_guards_away`] takes the guard page out of the tables.
fn alloc_guarded_stack(cpu_id: usize, purpose: &'static str) -> u64 {
    let slot = EARLY_IST_NEXT.fetch_add(GUARDED_IST_SLOT_SIZE, Ordering::AcqRel);
    assert!(
        slot + GUARDED_IST_SLOT_SIZE <= EARLY_IST_POOL_SIZE,
        "TSS: EARLY_IST_POOL épuisé (cpu={}, purpose={})",
        cpu_id,
        purpose,
    );

    // SAFETY: `slot` is unique (fetch_add) and bounded by assert above.
    // The pool is static, 4 KiB aligned, and lives for the entire kernel lifetime.
    let stack_base = unsafe {
        let base = core::ptr::addr_of_mut!(EARLY_IST_POOL.bytes) as *mut u8;
        base.add(slot + IST_GUARD_SIZE) as u64
    };

    stack_base + IST_STACK_SIZE as u64
}

// ── Initialization ───────────────────────────────────────────────────────────

/// Initializes TSS for the current CPU
///
/// `cpu_id`: logical CPU identifier (0 for BSP)
/// `kernel_rsp0`: top address of kernel stack (RSP0)
///
/// # SAFETY
/// Must be called from CPU `cpu_id` after GDT init.
/// The TSS segment must have been loaded into the GDT before `ltr`.
pub fn init_tss_for_cpu(cpu_id: usize, kernel_rsp0: u64) {
    assert!(cpu_id < MAX_CPUS, "TSS: cpu_id hors bornes");

    // SAFETY: cpu_id is unique per CPU; addr_of_mut!/addr_of! avoid creating
    // a reference to the entire mutable static.
    let tss = unsafe { &mut *core::ptr::addr_of_mut!(CPU_TSS[cpu_id]) };
    // SAFETY: CPU_STACKS[cpu_id] is statically initialized and read only here.
    let stacks = unsafe { &*core::ptr::addr_of!(CPU_STACKS[cpu_id]) };

    // RSP0: kernel stack for exceptions originating from userspace
    tss.rsp[0] = kernel_rsp0;

    // Kernel B (Phase 3.1): 3 critical ISTs allocated from an early pool,
    // heapless.
    let exophoenix_top = alloc_guarded_stack(cpu_id, "exophoenix");
    let page_fault_top = alloc_guarded_stack(cpu_id, "page_fault");
    let nmi_fallback_top = alloc_guarded_stack(cpu_id, "nmi_fallback");

    // IST1–7: top of dedicated stacks (stack grows downwards)
    let [df_top, mc_top, db_top, ist7_top] = stacks.all().map(Guarded::top);

    tss.ist[IST_EXOPHOENIX_IPI] = exophoenix_top;
    tss.ist[IST_PAGE_FAULT] = page_fault_top;
    tss.ist[IST_NMI] = nmi_fallback_top;
    tss.ist[IST_DOUBLE_FAULT] = df_top;
    tss.ist[IST_MACHINE_CHECK] = mc_top;
    tss.ist[IST_DEBUG] = db_top;
    tss.ist[6] = ist7_top;

    // IOPB: pointed beyond TSS → I/O access forbidden from Ring 3
    tss.iopb_offset = core::mem::size_of::<TaskStateSegment>() as u16;

    TSS_INITIALIZED.store(true, Ordering::Release);
}

/// The page below each stack that is in the image of the kernel, for `count` processors.
fn guards(count: usize) -> impl Iterator<Item = u64> {
    // SAFETY: only their addresses.
    let (own, pool) = unsafe { (&*&raw const CPU_STACKS, &raw const EARLY_IST_POOL.bytes as u64) };
    let slots = (0..EARLY_IST_NEXT.load(Ordering::Acquire) as u64).step_by(GUARDED_IST_SLOT_SIZE);
    own[..count].iter().flat_map(PerCpuStacks::all).map(Guarded::guard).chain(slots.map(move |slot| pool + slot))
}

/// From now on, a stack that is full brings a fault. What comes then has a stack of its own (`#DF`). Without this, a fault that brings
/// another one wrote over the data of the kernel, from one stack to the next, and nobody saw anything.
///
/// To be called once all the stacks are there.
#[cfg(target_os = "none")]
pub fn take_guards_away() {
    use crate::memory::{virt::address_space::KERNEL_AS, VirtAddr};
    use super::{boot::early_init, smp::init};

    let count = init::smp_cpu_count() as usize;
    let all = guards(count).chain(init::guards(count)).chain(core::iter::once(early_init::boot_stack_guard()));
    for guard in all {
        // SAFETY: a page that nothing uses.
        let was_there = unsafe { KERNEL_AS.unmap(VirtAddr::new(guard)) };
        assert!(was_there.is_some(), "the guard of a stack is not where it should be");
    }
}

/// Returns a pointer to the TSS of CPU `cpu_id`
///
/// # SAFETY
/// `cpu_id` must be < MAX_CPUS and the TSS must have been initialized.
pub unsafe fn tss_ptr(cpu_id: usize) -> *const TaskStateSegment {
    // SAFETY: delegated to caller
    unsafe { core::ptr::addr_of!(CPU_TSS[cpu_id]) }
}

/// Updates RSP0 in current TSS (after context switch)
///
/// Must be called on each entry into kernel from a new thread.
///
/// # SAFETY
/// `cpu_id` must be the current CPU. `rsp0` points to the top of kernel
/// stack of the incoming thread.
#[inline(always)]
pub unsafe fn update_rsp0(cpu_id: usize, rsp0: u64) {
    // SAFETY: delegated to caller — atomic update of rsp[0] field
    unsafe {
        CPU_TSS[cpu_id].rsp[0] = rsp0;
    }
}

/// Returns `true` if `rsp` lies inside CPU `cpu_id`'s dedicated guarded NMI IST stack (P5.1).
#[inline]
pub fn rsp_in_nmi_ist(cpu_id: usize, rsp: u64) -> bool {
    if cpu_id >= MAX_CPUS {
        return false;
    }
    // SAFETY: reading initialized TSS IST top (read-only after boot).
    let ist_top = unsafe { CPU_TSS[cpu_id].ist[IST_NMI] };
    if ist_top < IST_STACK_SIZE as u64 {
        return false;
    }
    let ist_bottom = ist_top - IST_STACK_SIZE as u64;
    rsp >= ist_bottom && rsp <= ist_top
}

/// Returns the configured NMI IST top address for CPU `cpu_id`.
#[inline]
pub fn nmi_ist_top(cpu_id: usize) -> u64 {
    if cpu_id >= MAX_CPUS {
        return 0;
    }
    // SAFETY: reading initialized TSS IST top.
    unsafe { CPU_TSS[cpu_id].ist[IST_NMI] }
}

/// Loads TSS into TR register via LTR
///
/// # SAFETY
/// TSS selector must be valid in the current GDT.
/// Must be called after `init_tss_for_cpu()`.
#[inline]
pub unsafe fn load_tss(tss_selector: u16) {
    // SAFETY: valid selector guaranteed by caller
    unsafe {
        core::arch::asm!(
            "ltr {sel:x}",
            sel = in(reg) tss_selector,
            options(nostack, nomem)
        );
    }
}
