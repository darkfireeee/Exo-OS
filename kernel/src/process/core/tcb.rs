// kernel/src/process/core/tcb.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ProcessThread — process/ extension of the scheduler's ThreadControlBlock
// ═══════════════════════════════════════════════════════════════════════════════
//
// Architecture:
//   scheduler/core/task.rs defines `ThreadControlBlock` (256 bytes, hot path).
//   This file defines `ProcessThread` which WRAPS the scheduler TCB and adds
//   process-level data (stack address, TLS, signals...) without modifying
//   the 128 bytes of the scheduler TCB.
//
// RULES:
//   • ProcessThread is allocated by lifecycle/create.rs, freed by lifecycle/exit.rs.
//   • The `sched_tcb` pointer points to a TCB in static memory or heap.
//   • All accesses to sched_tcb from process/ are documented.
//   • PROC-04: signal_pending is WRITTEN here (process/signal/), READ by scheduler.
// ═══════════════════════════════════════════════════════════════════════════════

use super::stack_ranges;
use crate::arch::x86_64::smp::kernel_lock;
use super::pid::{Pid, Tid};
use crate::fs::exofs::core::BlobId;
use crate::process::signal::queue::SigQueue;
use crate::scheduler::core::task::{
    Priority, ProcessId, SchedPolicy, TaskState, ThreadControlBlock, ThreadId,
};
use alloc::alloc::{alloc, dealloc, Layout};
use crate::scheduler::sync::held;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

fn try_box_new<T>(value: T) -> Option<Box<T>> {
    let layout = Layout::new::<T>();
    if layout.size() == 0 {
        return None;
    }

    // SAFETY: `layout` matches T. A null allocation is converted to None, and
    // a successful allocation is immediately initialized and owned by Box.
    let raw = unsafe { alloc(layout) as *mut T };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is uniquely owned and valid for writes of T.
    unsafe {
        raw.write(value);
        Some(Box::from_raw(raw))
    }
}

#[cfg(all(target_arch = "x86_64", debug_assertions, exo_kernel_trace))]
#[inline]
fn tcb_trace(message: &[u8]) {
    crate::arch::x86_64::terminal::debug_write(message);
}

#[cfg(not(all(target_arch = "x86_64", debug_assertions, exo_kernel_trace)))]
#[inline]
fn tcb_trace(_message: &[u8]) {}

#[inline]
fn sync_thread_kernel_half(cr3: u64) {
    if cr3 == 0 {
        return;
    }
    unsafe {
        crate::memory::virt::address_space::KERNEL_AS
            .sync_kernel_half_into(crate::memory::core::PhysAddr::new(cr3));
    }
}

fn try_process_thread_box(
    mut sched_tcb: Box<ThreadControlBlock>,
    kernel_stack: KernelStack,
    pid: Pid,
    tid: Tid,
) -> Option<Box<ProcessThread>> {
    let layout = Layout::new::<ProcessThread>();
    let raw = unsafe { alloc(layout) as *mut ProcessThread };
    if raw.is_null() {
        return None;
    }

    unsafe {
        // It stays there as long as the thread lives.
        (sched_tcb.held_list, sched_tcb.held_end) = held::new_list(core::ptr::addr_of_mut!((*raw).held));
        core::ptr::addr_of_mut!((*raw).sched_tcb).write(sched_tcb);
        core::ptr::addr_of_mut!((*raw).kernel_stack).write(kernel_stack);
        core::ptr::addr_of_mut!((*raw).pid).write(pid);
        core::ptr::addr_of_mut!((*raw).tid).write(tid);
        core::ptr::addr_of_mut!((*raw).addresses).write(ThreadAddress::default());
        core::ptr::addr_of_mut!((*raw).tls_gs_base).write(AtomicU64::new(0));
        core::ptr::addr_of_mut!((*raw).clear_child_tid).write(AtomicU64::new(0));
        core::ptr::addr_of_mut!((*raw).saved_mask).write(AtomicU64::new(crate::process::signal::wait::NO_SAVED_MASK));
        core::ptr::addr_of_mut!((*raw).mask_before).write(AtomicU64::new(crate::process::signal::wait::NO_SAVED_MASK));
        core::ptr::addr_of_mut!((*raw).being_made).write(AtomicU32::new(0));
        core::ptr::addr_of_mut!((*raw).new_file).write(crate::scheduler::sync::spinlock::SpinLock::new(BlobId::ZERO));
        core::ptr::addr_of_mut!((*raw).closing).write(crate::scheduler::sync::spinlock::SpinLock::new(None));
        core::ptr::addr_of_mut!((*raw).name)
            .write(crate::scheduler::sync::spinlock::SpinLock::new([0u8; 16]));
        core::ptr::addr_of_mut!((*raw).has_to_end).write(AtomicBool::new(false));
        core::ptr::addr_of_mut!((*raw).end).write(AtomicU8::new(0));
        core::ptr::addr_of_mut!((*raw).sig_queue).write(SigQueue::new());
        Some(Box::from_raw(raw))
    }
}

/// Kernel stack size per thread.
///
/// Measured on the whole attack and compliance suites: 41 KiB at most in release. A debug
/// build takes much more: 64 KiB were not enough for `do_fork`.
pub const KSTACK_SIZE: usize = if cfg!(debug_assertions) { 256 * 1024 } else { 128 * 1024 };
const KSTACK_PAGE_SIZE: usize = crate::memory::core::constants::PAGE_SIZE;
const KSTACK_USABLE_PAGES: usize = KSTACK_SIZE / KSTACK_PAGE_SIZE;
const KSTACK_TOTAL_PAGES: usize = KSTACK_USABLE_PAGES + 2;

const _: () = assert!(KSTACK_SIZE.is_multiple_of(KSTACK_PAGE_SIZE));

/// Stack canary to detect overflows.
const STACK_CANARY: u64 = 0xDEAD_BEEF_CAFE_BABE;

struct KernelStackPtAlloc;

impl crate::memory::virt::page_table::FrameAllocatorForWalk for KernelStackPtAlloc {
    fn alloc_frame(
        &self,
        flags: crate::memory::core::AllocFlags,
    ) -> Result<crate::memory::core::Frame, crate::memory::core::AllocError> {
        crate::memory::alloc_page(flags)
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
enum KernelStackBacking {
    Heap,
    GuardedVmalloc {
        frames: [crate::memory::core::Frame; KSTACK_USABLE_PAGES],
    },
}

// ─────────────────────────────────────────────────────────────────────────────
// ThreadAddress — userspace addresses of a thread
// ─────────────────────────────────────────────────────────────────────────────

/// Addresses tied to the thread lifecycle on the userspace side.
#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct ThreadAddress {
    /// Return instruction register (initial RIP at startup).
    pub entry_point: u64,
    /// Initial user frame pointer (RSP at startup).
    pub initial_rsp: u64,
    /// Pointer to static TLS (FS.base for x86_64).
    pub tls_base: u64,
    /// First argument injected into RDI at initial entry point.
    pub entry_arg0: u64,
    /// `sigaltstack` area (alternative stack for signals).
    pub sigaltstack_base: u64,
    pub sigaltstack_size: u64,
}

impl ThreadAddress {
    /// Address of top of sigaltstack (base + size), or 0 if disabled.
    #[inline(always)]
    pub fn sigaltstack_top(&self) -> u64 {
        if self.sigaltstack_base == 0 || self.sigaltstack_size == 0 {
            0
        } else {
            self.sigaltstack_base.saturating_add(self.sigaltstack_size)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// KernelStack — dedicated kernel stack of the thread
// ─────────────────────────────────────────────────────────────────────────────

/// Stacks of threads that have ended, still mapped: to map one takes longer than all the rest of a new thread. What these
/// threads have left there goes away when another one takes it.
struct Spare {
    stacks: [Option<(u64, [crate::memory::core::Frame; KSTACK_USABLE_PAGES])>; Self::MOST],
}

impl Spare {
    /// 2 MiB of memory, for programs that start others one after the other.
    const MOST: usize = 16;

    const fn new() -> Self {
        Self { stacks: [None; Self::MOST] }
    }

    fn take(&mut self) -> Option<(u64, [crate::memory::core::Frame; KSTACK_USABLE_PAGES])> {
        self.stacks.iter_mut().find_map(Option::take)
    }

    /// `false` if there are enough of them.
    fn keep(&mut self, base: u64, frames: [crate::memory::core::Frame; KSTACK_USABLE_PAGES]) -> bool {
        let place = self.stacks.iter_mut().find(|place| place.is_none());
        place.map(|place| *place = Some((base, frames))).is_some()
    }
}

static SPARE: crate::scheduler::sync::spinlock::SpinLock<Spare> = crate::scheduler::sync::spinlock::SpinLock::new(Spare::new());

/// Dynamically allocated kernel stack for a thread.
///
/// The normal path allocates a dedicated physical region:
/// `[guard !PRESENT][usable stack][guard !PRESENT]`. If the kernel is still too
/// early in boot to modify PML4, the heap backend retains the bottom canary.
pub struct KernelStack {
    /// Pointer to allocated memory (bottom of buffer).
    base: *mut u8,
    /// Total size in bytes.
    size: usize,
    /// Address of top (base + size, 16-aligned).
    top: u64,
    backing: KernelStackBacking,
}

impl KernelStack {
    /// Allocates a new kernel stack of `size` bytes.
    /// Places an 8-byte canary at the bottom and, if possible, two real guard pages.
    pub fn alloc(size: usize, _tid: Tid) -> Option<Self> {
        Self::alloc_guarded(size).or_else(|| Self::alloc_heap_canary(size))
    }

    fn alloc_heap_canary(size: usize) -> Option<Self> {
        if !crate::memory::heap::is_heap_ready() {
            return None;
        }
        let layout = Layout::from_size_align(size, 16).ok()?;
        // SAFETY: layout is valid, we check the pointer.
        let base = unsafe { alloc(layout) };
        if base.is_null() {
            return None;
        }
        // Write canary at the bottom of the stack.
        // SAFETY: base points to `size` allocated bytes, canary at offset 0.
        unsafe {
            core::ptr::write(base as *mut u64, STACK_CANARY);
        }
        // SAFETY: base was allocated with `size` bytes; base.add(size) points just past the end,
        //         which is a valid pointer (sentinel, never dereferenced).
        let top = unsafe { base.add(size) } as u64;
        // Align to 16 bytes (x86_64 ABI): top must be 16-aligned - 8.
        let top_aligned = (top & !0xF) - 8;
        Some(Self {
            base,
            size,
            top: top_aligned,
            backing: KernelStackBacking::Heap,
        })
    }

    fn alloc_guarded(size: usize) -> Option<Self> {
        use crate::memory::core::{AllocFlags, Frame, PageFlags, VirtAddr};

        tcb_trace(b"kstack: guarded enter\n");
        if size != KSTACK_SIZE
            || crate::memory::virt::address_space::KERNEL_AS
                .pml4_phys()
                .as_u64()
                == 0
        {
            tcb_trace(b"kstack: guarded unavailable\n");
            return None;
        }

        let spare = SPARE.lock().take();
        if let Some((base, frames)) = spare {
            let base = base as *mut u8;
            // SAFETY: the `KSTACK_SIZE` bytes of a stack that nobody has any more.
            unsafe { base.write_bytes(0, KSTACK_SIZE) };
            return Some(Self::of_pages(base, frames));
        }
        // The page tables of the kernel have no lock.
        kernel_lock::be_alone();

        let mut frames = [Frame::NULL; KSTACK_USABLE_PAGES];
        for i in 0..KSTACK_USABLE_PAGES {
            frames[i] = match crate::memory::physical::alloc_page(AllocFlags::ZEROED) {
                Ok(frame) => frame,
                Err(_) => {
                    for allocated in frames.iter().copied().take(i) {
                        if allocated != Frame::NULL {
                            let _ = crate::memory::physical::free_page(allocated);
                        }
                    }
                    return None;
                }
            };
        }
        tcb_trace(b"kstack: frames\n");

        let Some(reserved) = stack_ranges::take(KSTACK_TOTAL_PAGES) else {
            for frame in frames {
                let _ = crate::memory::physical::free_page(frame);
            }
            return None;
        };
        tcb_trace(b"kstack: reserved\n");

        let stack_base_virt =
            VirtAddr::new(reserved.saturating_add(KSTACK_PAGE_SIZE as u64));
        for (i, frame) in frames.iter().copied().enumerate() {
            tcb_trace(b"kstack: map page\n");
            let virt = VirtAddr::new(stack_base_virt.as_u64() + (i * KSTACK_PAGE_SIZE) as u64);
            let mapped = unsafe {
                crate::memory::virt::address_space::KERNEL_AS.map(
                    virt,
                    frame,
                    PageFlags::KERNEL_DATA,
                    &KernelStackPtAlloc,
                )
            };
            if mapped.is_err() {
                for j in 0..i {
                    let virt =
                        VirtAddr::new(stack_base_virt.as_u64() + (j * KSTACK_PAGE_SIZE) as u64);
                    if let Some(frame) =
                        unsafe { crate::memory::virt::address_space::KERNEL_AS.unmap(virt) }
                    {
                        let _ = crate::memory::physical::free_page(frame);
                    }
                }
                for frame in frames.iter().copied().skip(i) {
                    let _ = crate::memory::physical::free_page(frame);
                }
                stack_ranges::give(reserved);
                return None;
            }
        }
        tcb_trace(b"kstack: mapped\n");


        Some(Self::of_pages(stack_base_virt.as_u64() as *mut u8, frames))
    }

    /// The stack that these pages are, mapped at `base` one after the other, between two pages that are not.
    fn of_pages(base: *mut u8, frames: [crate::memory::core::Frame; KSTACK_USABLE_PAGES]) -> Self {
        // SAFETY: `KSTACK_SIZE` bytes from `base` on, that nobody else has.
        unsafe { base.cast::<u64>().write(STACK_CANARY) };
        let top = base as u64 + KSTACK_SIZE as u64;
        Self { base, size: KSTACK_SIZE, top: (top & !0xF) - 8, backing: KernelStackBacking::GuardedVmalloc { frames } }
    }

    /// Address of usable top (initial value of kernel RSP).
    #[inline(always)]
    pub fn top_addr(&self) -> u64 {
        self.top
    }
}

/// The table that a new thread has while its program runs (KPTI), 0 if programs do not need one. None without
/// memory: better now than in the middle of a switch to this thread.
fn new_user_shadow(stack_top: u64) -> Option<u64> {
    if !crate::arch::x86_64::spectre::kpti_enabled() {
        return Some(0);
    }
    // SAFETY: KPTI is on, so the entry area is ready. The stack belongs to the thread, like this table.
    unsafe { crate::memory::virt::page_table::kpti_split::new_user_shadow(stack_top) }.ok()
}

fn free_user_shadow(shadow: u64) {
    // SAFETY: the table of a thread that is over, or that has never run.
    unsafe { crate::memory::virt::page_table::kpti_split::free_user_shadow(shadow) };
}

impl Drop for ProcessThread {
    /// One that has ended has already given back most of it: both calls find nothing then.
    fn drop(&mut self) {
        // SAFETY: nobody runs this thread any more, or it has never run.
        unsafe {
            crate::scheduler::fpu::free_fpu_state(&mut self.sched_tcb);
            crate::security::exocage::disable_cet_for_thread(&mut self.sched_tcb);
        }
        free_user_shadow(self.sched_tcb.kpti_user_cr3());
    }
}

impl Drop for KernelStack {
    fn drop(&mut self) {
        match self.backing {
            KernelStackBacking::Heap => {
                // SAFETY: base was allocated with this layout.
                unsafe {
                    let layout = Layout::from_size_align_unchecked(self.size, 16);
                    dealloc(self.base, layout);
                }
            }
            KernelStackBacking::GuardedVmalloc { frames } => {
                if SPARE.lock().keep(self.base as u64, frames) {
                    return;
                }
                kernel_lock::be_alone();
                for i in 0..KSTACK_USABLE_PAGES {
                    let virt = crate::memory::core::VirtAddr::new(
                        self.base as u64 + (i * KSTACK_PAGE_SIZE) as u64,
                    );
                    if let Some(frame) =
                        unsafe { crate::memory::virt::address_space::KERNEL_AS.unmap(virt) }
                    {
                        let _ = crate::memory::physical::free_page(frame);
                    } else if frames[i] != crate::memory::core::Frame::NULL {
                        let _ = crate::memory::physical::free_page(frames[i]);
                    }
                }
                // The guard page comes first.
                stack_ranges::give(self.base as u64 - KSTACK_PAGE_SIZE as u64);
            }
        }
    }
}

// SAFETY: KernelStack not shared across threads (exclusive ownership).
unsafe impl Send for KernelStack {}

// ─────────────────────────────────────────────────────────────────────────────
// ProcessThread — process/ view of a thread
// ─────────────────────────────────────────────────────────────────────────────

/// ProcessThread: scheduler TCB extension with process-level data.
///
/// Unique owner of the kernel stack and the scheduler TCB.
/// Referenced from the ProcessControlBlock of its parent process.
pub struct ProcessThread {
    // ── Scheduler TCB (hot path) ───────────────────────────────────────────────
    /// Scheduler TCB — exclusive ownership of this ProcessThread.
    /// Borrowed exclusively by the scheduler for context switches.
    pub(crate) sched_tcb: Box<ThreadControlBlock>,

    // ── Kernel stack ───────────────────────────────────────────────────────────
    /// Kernel stack dedicated to this thread.
    pub kernel_stack: KernelStack,

    // ── Process identity ───────────────────────────────────────────────────────
    /// PID of owning process.
    pub pid: Pid,
    /// TID of this thread.
    pub tid: Tid,

    // ── Userspace addresses ────────────────────────────────────────────────────
    /// Thread addresses on the userspace side.
    pub addresses: ThreadAddress,

    // ── TLS (Thread Local Storage) ─────────────────────────────────────────────
    /// FS base of the TLS segment. Historic name preserves existing internal ABI.
    pub tls_gs_base: AtomicU64,

    // ── Its locks ──────────────────────────────────────────────────────────────
    /// See `scheduler/sync/held.rs`. Not on its stack: one that overflows must not take it with it.
    held: held::List,

    // ── Its end ────────────────────────────────────────────────────────────────
    /// How far it is in its end, 0 before: see `lifecycle/exit.rs`.
    pub end: AtomicU8,
    /// It ends as soon as it leaves what it does, whatever its signals are: for an `execve`, or with all the others.
    pub has_to_end: AtomicBool,
    /// Userspace address cleared and woken via futex upon thread exit (`CLONE_CHILD_CLEARTID` / `set_tid_address`).
    pub clear_child_tid: AtomicU64,
    /// Mask to give back after the next handler, see `signal::wait::TemporaryMask`.
    pub saved_mask: AtomicU64,
    /// Its mask, while a call has another one for it.
    pub mask_before: AtomicU64,
    /// The process that it is making (`fork`), 0 once its program knows the number.
    pub being_made: AtomicU32,
    /// The file that it is making (`open`), until its program has it: made again, the call finds it, and it is not somebody else's.
    pub new_file: crate::scheduler::sync::spinlock::SpinLock<BlobId>,
    /// What it is closing (`close`), until all of it is done: the number of the descriptor goes first, and nothing else says what is
    /// left to do.
    pub closing: crate::scheduler::sync::spinlock::SpinLock<Option<Closing>>,
    /// Per-thread name (16 bytes max, set via `prctl(PR_SET_NAME)`).
    pub name: crate::scheduler::sync::spinlock::SpinLock<[u8; 16]>,

    // ── Signal queues ──────────────────────────────────────────────────────────
    /// Those that wait for this thread.
    pub sig_queue: SigQueue,
}

/// A descriptor of a program that is about to go.
#[derive(Clone, Copy)]
pub struct Closing {
    pub number: u32,
    pub handle: u32,
    pub blob: BlobId,
}

impl ProcessThread {
    /// The one that runs here. `None` for a thread of the kernel.
    pub fn current() -> Option<&'static Self> {
        // SAFETY: the block of the running thread, that is alive.
        let task = unsafe { crate::scheduler::core::switch::current_thread_raw().as_ref() }?;
        let pcb = crate::process::core::registry::PROCESS_REGISTRY.find_by_pid(Pid(task.pid.0))?;
        // SAFETY: the running thread is alive until the end of what it does.
        unsafe { pcb.find_thread_by_tid(Tid(task.tid as u32)).as_ref() }
    }

    /// Creates a new ProcessThread with a fresh kernel stack.
    ///
    /// # Arguments
    /// * `tid`   — TID allocated from TID_ALLOCATOR.
    /// * `pid`   — PID of owning process.
    /// * `cr3`   — CR3 of address space.
    /// * `policy`/`prio` — scheduling policy and priority.
    pub fn new(
        tid: Tid,
        pid: Pid,
        cr3: u64,
        policy: SchedPolicy,
        prio: Priority,
    ) -> Option<Box<Self>> {
        if !crate::memory::heap::is_heap_ready() {
            return None;
        }
        tcb_trace(b"thread_new: enter\n");
        let kstack = KernelStack::alloc(KSTACK_SIZE, tid)?;
        tcb_trace(b"thread_new: kstack\n");
        let stack_top = kstack.top_addr();
        sync_thread_kernel_half(cr3);
        tcb_trace(b"thread_new: sync\n");

        let sched_tcb = try_box_new(ThreadControlBlock::new(
            ThreadId(tid.0 as u64),
            ProcessId(pid.0),
            policy,
            prio,
            cr3,
            stack_top,
        ))?;
        tcb_trace(b"thread_new: tcb\n");

        // From here on, whatever it has goes with it: see its `Drop`.
        let mut thread = try_process_thread_box(sched_tcb, kstack, pid, tid)?;
        // SAFETY: a thread that nobody else knows.
        unsafe {
            if !crate::scheduler::fpu::save_restore::alloc_fpu_state(&mut thread.sched_tcb) {
                return None;
            }
            if crate::security::is_cet_global_enabled() {
                crate::security::enable_cet_for_thread(&mut thread.sched_tcb).ok()?;
            }
        }
        thread.sched_tcb.set_kpti_user_cr3(new_user_shadow(stack_top)?);
        sync_thread_kernel_half(cr3);
        tcb_trace(b"thread_new: final sync\n");

        Some(thread)
    }

    /// Creates a dedicated kernel thread (pid=0, KTHREAD flag).
    pub fn new_kthread(tid: Tid, cr3: u64) -> Option<Box<Self>> {
        if !crate::memory::heap::is_heap_ready() {
            return None;
        }

        let kstack = KernelStack::alloc(KSTACK_SIZE, tid)?;
        let stack_top = kstack.top_addr();
        sync_thread_kernel_half(cr3);

        let mut sched_tcb = try_box_new(ThreadControlBlock::new_kthread(
            ThreadId(tid.0 as u64),
            cr3,
            stack_top,
        ))?;

        if crate::security::is_cet_global_enabled() {
            unsafe {
                crate::security::enable_cet_for_thread(&mut sched_tcb).ok()?;
            }
        }

        let thread = try_process_thread_box(sched_tcb, kstack, Pid::IDLE, tid)?;
        sync_thread_kernel_half(cr3);
        Some(thread)
    }

    /// It has begun to end.
    pub fn is_leaving(&self) -> bool {
        self.end.load(Ordering::Acquire) != 0
    }

    /// Mutable reference to scheduler TCB.
    #[inline(always)]
    pub fn tcb_mut(&mut self) -> &mut ThreadControlBlock {
        &mut self.sched_tcb
    }

    /// Raw pointer to TCB (used by run queues).
    #[inline(always)]
    pub fn tcb_ptr(&self) -> *mut ThreadControlBlock {
        &*self.sched_tcb as *const ThreadControlBlock as *mut ThreadControlBlock
    }

    /// Raises signal_pending in the scheduler TCB (PROC-04).
    /// Called ONLY from process/signal/delivery.rs.
    #[inline(always)]
    pub fn raise_signal_pending(&self) {
        self.sched_tcb.set_signal_pending();
        // Request a reschedule for prompt delivery.
        self.sched_tcb.request_preemption();
    }

    /// Reads current thread state via scheduler TCB.
    #[inline(always)]
    pub fn state(&self) -> TaskState {
        self.sched_tcb.state()
    }

    /// Sets thread state.
    #[inline(always)]
    pub fn set_state(&self, s: TaskState) {
        self.sched_tcb.set_state(s);
    }
}

// SAFETY: ProcessThread is accessed from a single CPU at a time (scheduler ownership).
// Atomic fields allow targeted concurrent reads; the complete
// structure must not be shared as a Sync reference.
unsafe impl Send for ProcessThread {}

#[cfg(test)]
mod spare_tests {
    use super::*;
    use crate::memory::core::Frame;

    #[test]
    fn a_stack_is_given_to_one_thread_at_a_time() {
        let mut spare = Spare::new();
        let frames = [Frame::NULL; KSTACK_USABLE_PAGES];
        assert!(spare.take().is_none());
        for i in 1..=Spare::MOST as u64 {
            assert!(spare.keep(i << 20, frames));
        }
        assert!(!spare.keep(99 << 20, frames), "the others go back to the machine");
        let mut taken: Vec<u64> = core::iter::from_fn(|| spare.take()).map(|(base, _)| base >> 20).collect();
        taken.sort_unstable();
        assert_eq!(taken, (1..=Spare::MOST as u64).collect::<Vec<_>>());
        assert!(spare.keep(5 << 20, frames) && spare.take().is_some() && spare.take().is_none());
    }
}
