// kernel/src/process/core/registry.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ProcessRegistry — global PID → PCB table (Exo-OS Layer 1.5)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Structure:
//   • Flat array of slots (index = PID - 1).
//   • Each slot = Option<Box<ProcessControlBlock>> in a lightweight RwLock.
//   • Non-blocking read access via AtomicPtr for hot paths.
//   • Writes protected by global registry spinlock.
//
// Concurrency:
//   Readers (signal, syscall, IPC) use `find_by_pid()` which reads
//   the slot via atomic raw pointer — consistent through the guarantee that
//   the PCB cannot be freed while active references exist (refcounting).
// ═══════════════════════════════════════════════════════════════════════════════

use super::pcb::{Credentials, ProcessControlBlock};
use super::pid::Pid;
use crate::scheduler::sync::spinlock::SpinLock;
use alloc::boxed::Box;
use crate::arch::constants::MAX_PROCESSES;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// RegistrySlot
// ─────────────────────────────────────────────────────────────────────────────

/// A slot in the registry table.
/// AtomicPtr allows lockless (non-blocking) reads.
struct RegistrySlot {
    /// Atomic pointer to PCB. null = empty slot.
    pcb_ptr: AtomicPtr<ProcessControlBlock>,
    /// Active reference count on this PCB.
    refcount: AtomicU32,
    /// Temporary active reader pins (never overwritten by insert()).
    readers: AtomicU32,
}

impl RegistrySlot {
    const fn empty() -> Self {
        Self {
            pcb_ptr: AtomicPtr::new(core::ptr::null_mut()),
            refcount: AtomicU32::new(0),
            readers: AtomicU32::new(0),
        }
    }
}

/// Which slots are taken, one bit each, and which words of these bits are not empty. To go through the processes, a
/// few words are read, not 32,768 slots: each program that ends used to pay for it several times.
struct Taken {
    words: [AtomicU64; Self::WORDS],
    summary: [AtomicU64; Self::WORDS.div_ceil(64)],
}

impl Taken {
    const WORDS: usize = MAX_PROCESSES.div_ceil(64);

    const fn new() -> Self {
        Self {
            words: [const { AtomicU64::new(0) }; Self::WORDS],
            summary: [const { AtomicU64::new(0) }; Self::WORDS.div_ceil(64)],
        }
    }

    /// One writer at a time.
    fn set(&self, slot: usize) {
        let word = slot / 64;
        self.words[word].fetch_or(1 << (slot % 64), Ordering::Release);
        self.summary[word / 64].fetch_or(1 << (word % 64), Ordering::Release);
    }

    /// One writer at a time.
    fn clear(&self, slot: usize) {
        let (word, bit) = (slot / 64, 1u64 << (slot % 64));
        if self.words[word].fetch_and(!bit, Ordering::AcqRel) == bit {
            self.summary[word / 64].fetch_and(!(1 << (word % 64)), Ordering::Release);
        }
    }

    /// The slots that are taken, the first one first.
    fn slots(&self) -> impl Iterator<Item = usize> + '_ {
        let bits = |word: &AtomicU64| {
            let mut left = word.load(Ordering::Acquire);
            core::iter::from_fn(move || {
                let bit = (left != 0).then(|| left.trailing_zeros() as usize)?;
                left &= left - 1;
                Some(bit)
            })
        };
        let words = self.summary.iter().enumerate().flat_map(move |(i, word)| bits(word).map(move |bit| 64 * i + bit));
        words.flat_map(move |word| bits(&self.words[word]).map(move |bit| 64 * word + bit))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ProcessRegistry
// ─────────────────────────────────────────────────────────────────────────────

/// Registry error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryError {
    /// Slot full (no space).
    Full,
    /// PID not found.
    NotFound,
    /// PID already registered.
    AlreadyExists,
}

/// Global PID → PCB table (dynamically initialized).
pub struct ProcessRegistry {
    /// Registry slots (allocated at init).
    slots: *mut RegistrySlot,
    /// Table capacity (number of supported PIDs).
    capacity: usize,
    taken: Taken,
    /// Spinlock for writes (insert/remove).
    write_lock: SpinLock<()>,
    /// Number of registered processes.
    count: AtomicUsize,
    /// Total number of insertions since boot.
    inserts: AtomicUsize,
    /// Total number of removals.
    removes: AtomicUsize,
    /// Number of lookups (debugging instrumentation).
    lookups: AtomicUsize,
}

// SAFETY: pointed slots are accessed exclusively or via atomics.
unsafe impl Sync for ProcessRegistry {}
unsafe impl Send for ProcessRegistry {}

// Global registry — initially invalid (null ptr, capacity 0).
pub static PROCESS_REGISTRY: ProcessRegistry = ProcessRegistry {
    slots: core::ptr::null_mut(),
    capacity: 0,
    taken: Taken::new(),
    write_lock: SpinLock::new(()),
    count: AtomicUsize::new(0),
    inserts: AtomicUsize::new(0),
    removes: AtomicUsize::new(0),
    lookups: AtomicUsize::new(0),
};

impl ProcessRegistry {
    /// Initializes the registry with `capacity` slots.
    ///
    /// # Safety
    /// Called once from the BSP during init.
    pub unsafe fn init(&self, capacity: usize) {
        use alloc::alloc::{alloc_zeroed, Layout};
        assert!(capacity <= MAX_PROCESSES, "more processes than the map of the slots has bits");
        // FIX-KRN-10: layout computed after final capacity determined below.
        // Will be recalculated below with final_capacity.
        let _layout_orig =
            Layout::array::<RegistrySlot>(capacity).expect("layout RegistrySlot valide");
        // FIX-KRN-10 (analysis report §6.3): check available memory
        // before static allocation of 512 KiB (32768 × 16B).
        // On QEMU -m 256M, this allocation represents 0.2% of RAM — acceptable.
        // But without guard, boot on machine with little RAM panics without clear message.
        //
        // Check: if buddy allocator has less than 2 × REGISTRY_SIZE in free frames,
        // log warning and reduce capacity to maximum available.
        // FIX-KRN-10: use real physical memory available API.
        let available_bytes = crate::memory::physical::stats::free_bytes();
        let registry_bytes = capacity * core::mem::size_of::<RegistrySlot>();
        // FIX-KRN-10b: free_bytes() == 0 means physical allocator
        // is not initialized (host tests, very early init) — low-memory
        // guard does not apply. Old code reduced capacity to 64 slots
        // in this case, breaking any PID > 64.
        let final_capacity = if available_bytes != 0 && available_bytes < registry_bytes * 2 {
            // Fallback: allocate at most half of available RAM for the registry
            let safe_cap = (available_bytes / 2) / core::mem::size_of::<RegistrySlot>();
            crate::arch::x86_64::terminal::debug_write(
                b"process_registry: WARNING reducing capacity due to low memory\n",
            );
            safe_cap.max(64) // minimum 64 slots for Ring1 servers
        } else {
            capacity
        };
        let layout = core::alloc::Layout::array::<RegistrySlot>(final_capacity)
            .expect("ProcessRegistry: layout invalide");
        let ptr = alloc_zeroed(layout) as *mut RegistrySlot;
        assert!(!ptr.is_null(), "ProcessRegistry::init : allocation échouée");
        // FIX-KRN-10b: initialization and published capacity must use
        // final_capacity (the size actually allocated). Old code iterated and
        // published `capacity`: if memory reduction branch applied,
        // init wrote OUTSIDE allocated array (heap overflow) and registry
        // exposed nonexistent slots.
        for i in 0..final_capacity {
            // SAFETY: ptr + i is within the allocated array (i < final_capacity).
            core::ptr::write(ptr.add(i), RegistrySlot::empty());
        }
        // Update via raw pointer (static mut is at a fixed address).
        let self_mut = self as *const Self as *mut Self;
        (*self_mut).slots = ptr;
        (*self_mut).capacity = final_capacity;
    }

    /// Registers a PCB in the table (called on process creation).
    pub fn insert(&self, pcb: Box<ProcessControlBlock>) -> Result<(), RegistryError> {
        let pid = pcb.pid;
        let idx = pid.0 as usize;
        if idx == 0 || idx > self.capacity {
            return Err(RegistryError::Full);
        }
        let slot_idx = idx - 1;
        // SAFETY: slot_idx < capacity, slots initialized.
        let slot = unsafe { &*self.slots.add(slot_idx) };

        let _guard = self.write_lock.lock();
        if !slot.pcb_ptr.load(Ordering::Relaxed).is_null() {
            return Err(RegistryError::AlreadyExists);
        }
        // Converts Box to raw pointer, stores in slot.
        let raw = Box::into_raw(pcb);
        slot.pcb_ptr.store(raw, Ordering::Release);
        self.taken.set(slot_idx);
        slot.refcount.store(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.inserts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Removes the PCB from the table and returns the Box for deallocation.
    pub fn remove(&self, pid: Pid) -> Result<Box<ProcessControlBlock>, RegistryError> {
        let idx = pid.0 as usize;
        if idx == 0 || idx > self.capacity {
            return Err(RegistryError::NotFound);
        }
        let slot_idx = idx - 1;
        // SAFETY: slot_idx < capacity.
        let slot = unsafe { &*self.slots.add(slot_idx) };

        let _guard = self.write_lock.lock();
        let raw = slot.pcb_ptr.swap(core::ptr::null_mut(), Ordering::SeqCst);
        if raw.is_null() {
            return Err(RegistryError::NotFound);
        }
        self.taken.clear(slot_idx);
        // Wait for any temporary pinned reader (e.g. remote memory syscall)
        // that loaded `raw` before the swap to drop its guard before freeing PCB.
        while slot.readers.load(Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }
        self.count.fetch_sub(1, Ordering::Relaxed);
        self.removes.fetch_add(1, Ordering::Relaxed);
        // SAFETY: raw was placed in the table via Box::into_raw in insert().
        Ok(unsafe { Box::from_raw(raw) })
    }

    /// Temporarily pins `pid`'s registry slot so the PCB cannot be freed
    /// while `f` inspects it.
    pub fn with_pinned_pid<F, R>(&self, pid: Pid, f: F) -> Option<R>
    where
        F: FnOnce(&ProcessControlBlock) -> R,
    {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let idx = pid.0 as usize;
        if idx == 0 || idx > self.capacity {
            return None;
        }
        let slot_idx = idx - 1;
        // SAFETY: slot_idx < capacity.
        let slot = unsafe { &*self.slots.add(slot_idx) };
        slot.readers.fetch_add(1, Ordering::SeqCst);
        struct ReaderGuard<'a>(&'a RegistrySlot);
        impl Drop for ReaderGuard<'_> {
            fn drop(&mut self) {
                self.0.readers.fetch_sub(1, Ordering::Release);
            }
        }
        let _pin = ReaderGuard(slot);
        let raw = slot.pcb_ptr.load(Ordering::Acquire);
        if raw.is_null() {
            return None;
        }
        // SAFETY: non-null raw = PCB still in table and pinned via `slot.readers`.
        Some(f(unsafe { &*raw }))
    }

    /// Lockless lookup of a PCB by PID.
    /// Returns a validated raw pointer or null.
    /// The pointer remains valid as long as the PCB is in the table.
    pub fn find_by_pid(&self, pid: Pid) -> Option<&ProcessControlBlock> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let idx = pid.0 as usize;
        if idx == 0 || idx > self.capacity {
            return None;
        }
        let slot_idx = idx - 1;
        // SAFETY: slot_idx < capacity, read-only access via AtomicPtr.
        let slot = unsafe { &*self.slots.add(slot_idx) };
        let raw = slot.pcb_ptr.load(Ordering::Acquire);
        if raw.is_null() {
            return None;
        }
        // SAFETY: non-null raw = PCB still in table (not freed).
        Some(unsafe { &*raw })
    }

    /// Current number of processes.
    #[inline(always)]
    pub fn count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// Iterates over all active PCBs (read-only).
    /// Closure called for each non-null PCB.
    pub fn for_each<F>(&self, mut f: F)
    where
        F: FnMut(&ProcessControlBlock),
    {
        self.find(|pcb| {
            f(pcb);
            None::<()>
        });
    }

    /// Goes through the active PCBs until `f` finds what it looks for.
    pub fn find<T>(&self, mut f: impl FnMut(&ProcessControlBlock) -> Option<T>) -> Option<T> {
        self.taken.slots().find_map(|i| {
            // SAFETY: a slot that is taken is below the capacity: `insert` has checked it.
            let slot = unsafe { &*self.slots.add(i) };
            let raw = slot.pcb_ptr.load(Ordering::Acquire);
            if raw.is_null() {
                return None;
            }
            // SAFETY: non-null raw = valid PCB in memory.
            f(unsafe { &*raw })
        })
    }

    /// Accesses a process's credentials and applies a mutating closure.
    ///
    /// Returns `Some(R)` if process exists, `None` otherwise.
    /// Closure receives `&mut Credentials` for atomic modification.
    ///
    /// # Example
    /// ```rust
    /// PROCESS_REGISTRY.with_creds_mut_by_pid(pid, |c| { c.euid = 0; });
    /// ```
    pub fn with_creds_mut_by_pid<F, R>(&self, pid: Pid, f: F) -> Option<R>
    where
        F: FnOnce(&mut Credentials) -> R,
    {
        let pcb = self.find_by_pid(pid)?;
        // SAFETY: SpinLock<Credentials> — short lock (few instructions),
        // no allocation or system call inside.
        let mut creds = pcb.creds.lock();
        let out = f(&mut creds);
        pcb.euid_atomic.store(creds.euid, Ordering::Release);
        Some(out)
    }

    /// Registry statistics for monitoring system.
    pub fn stats(&self) -> RegistryStats {
        RegistryStats {
            current_count: self.count.load(Ordering::Relaxed),
            total_inserts: self.inserts.load(Ordering::Relaxed),
            total_removes: self.removes.load(Ordering::Relaxed),
            total_lookups: self.lookups.load(Ordering::Relaxed),
            capacity: self.capacity,
        }
    }
}

/// Statistics exported by the registry.
#[derive(Debug, Clone, Copy)]
pub struct RegistryStats {
    pub current_count: usize,
    pub total_inserts: usize,
    pub total_removes: usize,
    pub total_lookups: usize,
    pub capacity: usize,
}

/// Initializes the global registry.
///
/// # Safety
/// Called once from the BSP.
pub unsafe fn init(max_pids: usize) {
    PROCESS_REGISTRY.init(max_pids);
}

#[cfg(test)]
mod tests {
    use super::Taken;
    use crate::arch::constants::MAX_PROCESSES;
    use alloc::boxed::Box;
    use alloc::collections::BTreeSet;
    use alloc::vec::Vec;

    /// Against a set: none is forgotten, none comes back, and the order is that of the numbers.
    #[test]
    fn the_map_says_which_slots_are_taken() {
        let taken = Box::new(Taken::new());
        let mut model = BTreeSet::new();
        let (mut random, mut most) = (0x9E37_79B9_7F4A_7C15u64, 0);
        for turn in 0..30_000u32 {
            random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
            // Sometimes close to each other, sometimes anywhere, the ends included.
            let slot = (random >> 8) as usize % if random & 1 == 0 { MAX_PROCESSES } else { 200 };
            let slot = if random & 0xF0 == 0 { MAX_PROCESSES - 1 - slot % 3 } else { slot };
            if (random >> 40) % 8 < if turn / 3000 % 2 == 0 { 6 } else { 1 } {
                taken.set(slot);
                model.insert(slot);
            } else {
                let slot = model.range(slot..).next().copied().unwrap_or(slot);
                taken.clear(slot);
                model.remove(&slot);
            }
            most = most.max(model.len());
            if turn % 97 == 0 {
                assert!(taken.slots().eq(model.iter().copied()), "turn {turn}");
            }
        }
        assert!(most > 300, "only {most} at once");
        for slot in model.iter().copied().collect::<Vec<_>>() {
            taken.clear(slot);
            taken.clear(slot);
        }
        assert_eq!(taken.slots().count(), 0);
    }
}
