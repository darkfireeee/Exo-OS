// kernel/src/memory/virtual/address_space/tlb.rs
//
// TLB (Translation Lookaside Buffer) management — local invalidations and IPI.
// Layer 0 — no external dependencies except `spin`.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

use crate::memory::core::{PhysAddr, VirtAddr, MAX_CPUS, PAGE_SIZE};
use crate::memory::virt::page_table::x86_64::invlpg;

const TLB_MASK_BITS: usize = u64::BITS as usize;

// ─────────────────────────────────────────────────────────────────────────────
// TLB INVALIDATION TYPE
// ─────────────────────────────────────────────────────────────────────────────

/// Requested TLB invalidation type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlbFlushType {
    /// A single page.
    Single(VirtAddr),
    /// Contiguous range of pages.
    Range { start: VirtAddr, end: VirtAddr },
    /// All non-global entries (CR3 reload).
    All,
    /// All entries including global ones (CR4.PGE toggle).
    Global,
}

// ─────────────────────────────────────────────────────────────────────────────
// TLB STATISTICS
// ─────────────────────────────────────────────────────────────────────────────

pub struct TlbStats {
    pub single_flushes: AtomicU64,
    pub range_flushes: AtomicU64,
    pub full_flushes: AtomicU64,
    pub ipi_sent: AtomicU64,
}

impl Default for TlbStats {
    fn default() -> Self {
        Self::new()
    }
}

impl TlbStats {
    pub const fn new() -> Self {
        TlbStats {
            single_flushes: AtomicU64::new(0),
            range_flushes: AtomicU64::new(0),
            full_flushes: AtomicU64::new(0),
            ipi_sent: AtomicU64::new(0),
        }
    }
}

pub static TLB_STATS: TlbStats = TlbStats::new();

// ─────────────────────────────────────────────────────────────────────────────
// LOCAL TLB INVALIDATION
// ─────────────────────────────────────────────────────────────────────────────

/// Invalidates a single TLB entry for `addr` on current CPU.
///
/// # Safety
/// `addr` must be a canonical x86_64 address.
#[inline]
pub unsafe fn flush_single(addr: VirtAddr) {
    invlpg(addr);
    TLB_STATS.single_flushes.fetch_add(1, Ordering::Relaxed);
}

/// Invalidates all non-global TLB entries (CR3 reload).
///
/// # Safety
/// The active PML4 must remain valid after this operation.
#[inline]
pub unsafe fn flush_all() {
    crate::arch::x86_64::reload_cr3();
    TLB_STATS.full_flushes.fetch_add(1, Ordering::Relaxed);
}

/// Invalidates all TLB entries including globals (via CR4.PGE toggle).
///
/// # Safety
/// Temporarily disables paging (CR4.PGE=0 → 1).
/// Must be executed with interrupts disabled.
#[inline]
pub unsafe fn flush_all_including_global() {
    crate::arch::x86_64::flush_tlb_global_cr4();
    TLB_STATS.full_flushes.fetch_add(1, Ordering::Relaxed);
}

/// Invalidates a range of pages on current CPU.
///
/// # Safety
/// Each address in [start..end) must be a canonical address.
pub unsafe fn flush_range(start: VirtAddr, end: VirtAddr) {
    let mut addr = start.as_u64() & !(PAGE_SIZE as u64 - 1);
    let end_addr = (end.as_u64() + PAGE_SIZE as u64 - 1) & !(PAGE_SIZE as u64 - 1);
    // Page by page, a large area would stop the machine for seconds. Those of programs are never global.
    const ONE_BY_ONE: u64 = 512 * PAGE_SIZE as u64;
    if end_addr.saturating_sub(addr) > ONE_BY_ONE && end_addr <= crate::memory::core::layout::USER_END.as_u64() {
        return flush_all();
    }
    while addr < end_addr {
        invlpg(VirtAddr::new(addr));
        addr += PAGE_SIZE as u64;
    }
    TLB_STATS.range_flushes.fetch_add(1, Ordering::Relaxed);
}

// ─────────────────────────────────────────────────────────────────────────────
// TLB SHOOTDOWN IPI
// ─────────────────────────────────────────────────────────────────────────────

/// Pending TLB shootdown — an operation to execute on target CPUs.
pub struct TlbShootdownRequest {
    pub flush_type: TlbFlushType,
    pub base_cpu: usize,      // Logical CPU corresponding to mask bit 0
    pub window_mask: u64,     // Window of 64 target CPUs
    pub completed: AtomicU64, // Bitmask of CPUs that finished
}

/// Global TLB shootdown queue.
pub struct TlbShootdownQueue {
    inner: Mutex<TlbShootdownInner>,
    pending: AtomicUsize,
}

struct TlbShootdownInner {
    requests: [TlbShootdownEntry; 8],
    head: usize,
    tail: usize,
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
struct TlbShootdownEntry {
    active: bool,
    flush_type: TlbFlushType,
    base_cpu: usize,
    window_mask: u64,
    completed: u64,
}

impl TlbShootdownEntry {
    const fn empty() -> Self {
        TlbShootdownEntry {
            active: false,
            flush_type: TlbFlushType::All,
            base_cpu: 0,
            window_mask: 0,
            completed: 0,
        }
    }
}

#[inline]
fn coalesce_flush_type(a: TlbFlushType, b: TlbFlushType) -> TlbFlushType {
    if a == b {
        a
    } else {
        TlbFlushType::Global
    }
}

impl Default for TlbShootdownQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl TlbShootdownQueue {
    pub const fn new() -> Self {
        TlbShootdownQueue {
            inner: Mutex::new(TlbShootdownInner {
                requests: [TlbShootdownEntry::empty(); 8],
                head: 0,
                tail: 0,
            }),
            pending: AtomicUsize::new(0),
        }
    }

    /// Submits a TLB shootdown request.
    /// Sends an IPI to target CPUs (via IPI_TLB_SHOOTDOWN vector).
    ///
    /// # Safety
    /// `window_mask` must be a valid mask of active CPUs in
    /// window `[base_cpu, base_cpu + 64)`.
    pub unsafe fn request(&self, flush_type: TlbFlushType, base_cpu: usize, window_mask: u64) -> u64 {
        let seq = {
            let mut inner = self.inner.lock();
            let slot = &mut inner.requests[0];
            let can_merge = slot.active && slot.base_cpu == base_cpu;
            let merged_flush = if can_merge {
                coalesce_flush_type(slot.flush_type, flush_type)
            } else {
                flush_type
            };
            let merged_mask = if can_merge {
                slot.window_mask | window_mask
            } else {
                window_mask
            };

            *slot = TlbShootdownEntry {
                active: true,
                flush_type: merged_flush,
                base_cpu,
                window_mask: merged_mask,
                completed: 0,
            };
            inner.head = 0;
            inner.tail = 1;
            self.pending.store(1, Ordering::Release);
            // Published once the request is complete, and under the same lock: a CPU that reads
            // this number has read this request.
            TLB_SHOOTDOWN_SEQ.fetch_add(1, Ordering::SeqCst) + 1
        };
        Self::send_tlb_ipi(base_cpu, window_mask);
        TLB_STATS.ipi_sent.fetch_add(1, Ordering::Relaxed);
        seq
    }

    /// Every CPU has answered the last request.
    fn finish(&self) {
        self.inner.lock().requests[0].active = false;
    }

    /// Handler executed on each target CPU upon receiving TLB IPI.
    ///
    /// # Safety
    /// Must be called from APIC interrupt handler.
    pub unsafe fn handle_remote(&self, cpu_id: u8) {
        if self.pending.load(Ordering::Acquire) == 0 {
            return;
        }
        let inner = self.inner.lock();
        for entry in &inner.requests {
            if !entry.active {
                continue;
            }
            let logical_cpu = cpu_id as usize;
            if logical_cpu < entry.base_cpu || logical_cpu >= entry.base_cpu + TLB_MASK_BITS {
                continue;
            }
            let bit = logical_cpu - entry.base_cpu;
            if (entry.window_mask >> bit) & 1 == 0 {
                continue;
            }
            match entry.flush_type {
                TlbFlushType::Single(addr) => flush_single(addr),
                TlbFlushType::Range { start, end } => flush_range(start, end),
                TlbFlushType::All => flush_all(),
                TlbFlushType::Global => flush_all_including_global(),
            }
        }
        // V-04 — Signal that this CPU completed its flush (for shootdown_sync).
        let seq = TLB_SHOOTDOWN_SEQ.load(Ordering::Acquire);
        if (cpu_id as usize) < MAX_CPUS {
            TLB_SHOOTDOWN_ACK[cpu_id as usize].store(seq, Ordering::Release);
        }
    }

    unsafe fn send_tlb_ipi(base_cpu: usize, window_mask: u64) {
        let fp = TLB_IPI_SENDER.load(Ordering::Acquire);
        if fp != 0 {
            let f: unsafe fn(usize, u64) = core::mem::transmute(fp);
            f(base_cpu, window_mask);
        }
    }
}

static TLB_IPI_SENDER: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

// ─────────────────────────────────────────────────────────────────────────────
// V-04 — COMPLETION TRACKING FOR SYNCHRONOUS SHOOTDOWN
// ─────────────────────────────────────────────────────────────────────────────

/// Global TLB shootdown sequence number (monotonically increasing).
pub static TLB_SHOOTDOWN_SEQ: AtomicU64 = AtomicU64::new(0);

/// ACK per CPU — each CPU writes the last processed sequence.
pub static TLB_SHOOTDOWN_ACK: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Registers the TLB IPI sender function (provided by APIC subsystem).
///
/// # Safety
/// `func` must be a valid function taking a CPU window
/// `(base_cpu, cpu_mask)` as parameter.
pub unsafe fn register_tlb_ipi_sender(func: unsafe fn(usize, u64)) {
    TLB_IPI_SENDER.store(func as usize, Ordering::SeqCst);
}

/// Global TLB shootdown queue.
pub static TLB_QUEUE: TlbShootdownQueue = TlbShootdownQueue::new();

/// Performs asynchronous TLB shootdown on given CPUs (fire-and-forget).
///
/// # Safety
/// `cpu_mask` is a valid mask, interrupts not disabled.
pub unsafe fn shootdown(flush_type: TlbFlushType, cpu_mask: u64) {
    let _ = TLB_QUEUE.request(flush_type, 0, cpu_mask);
}

/// Performs a SYNCHRONOUS TLB shootdown across all active CPUs.
///
/// Advances the sequence number, sends IPIs, then waits until each target
/// CPU has updated its ACK (V-04: TLB shootdown completed before free_pages).
///
/// # Safety
/// Do not call from an IRQ context. `cpu_count` must reflect the
/// actual number of active CPUs (max [`MAX_CPUS`]).
pub unsafe fn shootdown_sync(flush_type: TlbFlushType, cpu_count: u32) {
    if cpu_count == 0 {
        return;
    }
    if cpu_count <= 1 || !crate::arch::x86_64::smp::smp_boot_complete() {
        flush_local(flush_type);
        return;
    }
    let n = (cpu_count as usize).min(MAX_CPUS);
    let current_cpu = crate::arch::x86_64::smp::percpu::current_cpu_id() as usize;

    // TLB-01: sender purges its own TLB first.
    flush_local(flush_type);

    let mut base_cpu = 0usize;
    while base_cpu < n {
        let mut remote_mask = chunk_mask(n, base_cpu);
        if current_cpu >= base_cpu && current_cpu < base_cpu + TLB_MASK_BITS {
            remote_mask &= !(1u64 << (current_cpu - base_cpu));
        }
        ask_and_wait(flush_type, base_cpu, remote_mask);
        base_cpu += TLB_MASK_BITS;
    }
}

/// Top table that each CPU has loaded. A CPU that loads another one forgets the user pages of the
/// former: only the CPUs that still have it here can remember them.
///
/// Changed only with the lock of the kernel (`kernel_lock.rs`), by the CPU itself.
static ROOT_IN_USE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// To be called by the current CPU when it loads a top table.
#[inline]
pub fn note_root(cpu: usize, root: u64) {
    if let Some(slot) = ROOT_IN_USE.get(cpu) {
        slot.store(root & !0xFFF, Ordering::Release);
    }
}

/// True if no other CPU runs a thread of the address space whose top table is `root`. Stays true while the calling CPU
/// is in the kernel: a CPU only changes task alone there.
pub fn runs_only_here(root: PhysAddr) -> bool {
    let me = crate::arch::x86_64::smp::percpu::current_cpu_id() as usize;
    let count = (crate::arch::x86_64::smp::smp_cpu_count() as usize).min(MAX_CPUS);
    (0..count).all(|cpu| cpu == me || ROOT_IN_USE[cpu].load(Ordering::Acquire) != root.as_u64())
}

/// Invalidates user pages of the address space whose top table is `root`, on every CPU that runs one
/// of its threads. On return, no CPU remembers them any more: their frames can be freed.
///
/// # Safety
/// The page tables are already as they have to be.
pub unsafe fn shootdown_user(root: PhysAddr, flush_type: TlbFlushType) {
    let me = crate::arch::x86_64::smp::percpu::current_cpu_id() as usize;
    // Also when another process is the target: forgetting a page too much is harmless.
    flush_local(flush_type);
    if !crate::arch::x86_64::smp::kernel_lock::is_used() {
        return;
    }
    let count = (crate::arch::x86_64::smp::smp_cpu_count() as usize).min(MAX_CPUS);
    for base_cpu in (0..count).step_by(TLB_MASK_BITS) {
        let window = base_cpu..(base_cpu + TLB_MASK_BITS).min(count);
        let users = window.filter(|&cpu| cpu != me && ROOT_IN_USE[cpu].load(Ordering::Acquire) == root.as_u64());
        // SAFETY: contract of this function.
        unsafe { ask_and_wait(flush_type, base_cpu, users.fold(0, |mask, cpu| mask | 1 << (cpu - base_cpu))) };
    }
}

/// Has the CPUs of `mask` flush, and waits until all have done it.
unsafe fn ask_and_wait(flush_type: TlbFlushType, base_cpu: usize, mask: u64) {
    if mask != 0 {
        // Two that share the kernel would wait for each other, and there is room for one request.
        crate::arch::x86_64::smp::kernel_lock::must_be_alone();
        let target_seq = TLB_QUEUE.request(flush_type, base_cpu, mask);
        wait_for_acks(base_cpu, mask, target_seq);
        TLB_QUEUE.finish();
    }
}

#[inline]
fn flush_local(flush_type: TlbFlushType) {
    // SAFETY: forgetting address translations is always allowed.
    unsafe {
        match flush_type {
            TlbFlushType::Single(addr) => flush_single(addr),
            TlbFlushType::Range { start, end } => flush_range(start, end),
            TlbFlushType::All => flush_all(),
            TlbFlushType::Global => flush_all_including_global(),
        }
    }
}

/// Does what [`shootdown_sync`] asks from this CPU, if it has not done it yet. For a CPU that waits
/// with its interrupts off.
#[inline]
pub fn answer_pending(cpu_id: u32) {
    if TLB_SHOOTDOWN_ACK[cpu_id as usize].load(Ordering::Relaxed) != TLB_SHOOTDOWN_SEQ.load(Ordering::Acquire) {
        // SAFETY: forgetting address translations is always allowed.
        unsafe { TLB_QUEUE.handle_remote(cpu_id as u8) };
    }
}

#[inline]
fn chunk_mask(cpu_count: usize, base_cpu: usize) -> u64 {
    if base_cpu >= cpu_count {
        return 0;
    }
    let width = (cpu_count - base_cpu).min(TLB_MASK_BITS);
    if width >= TLB_MASK_BITS {
        !0u64
    } else {
        (1u64 << width) - 1
    }
}

#[inline]
fn wait_for_acks(base_cpu: usize, mask: u64, target_seq: u64) {
    for cpu_id in (0..TLB_MASK_BITS).filter(|bit| mask >> bit & 1 != 0).map(|bit| base_cpu + bit) {
        while TLB_SHOOTDOWN_ACK[cpu_id].load(Ordering::Acquire) < target_seq {
            core::hint::spin_loop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{chunk_mask, TLB_MASK_BITS};

    #[test]
    fn chunk_mask_covers_first_full_window() {
        assert_eq!(chunk_mask(256, 0), !0u64);
    }

    #[test]
    fn chunk_mask_covers_tail_window_without_overflowing() {
        assert_eq!(chunk_mask(130, TLB_MASK_BITS * 2), 0b11);
    }

    #[test]
    fn chunk_mask_is_empty_after_cpu_count() {
        assert_eq!(chunk_mask(64, 64), 0);
    }
}
