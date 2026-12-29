// kernel/src/memory/virtual/address_space/user.rs
//
// User address space — one per process.
// Layer 0 — no external dependencies except `spin`.

use crate::memory::core::{
    layout::{USER_END, USER_START},
    AllocError, Frame, PageFlags, PhysAddr, VirtAddr, PAGE_SIZE,
};
use crate::memory::virt::address_space::tlb::flush_single;
use crate::memory::virt::page_table::{FrameAllocatorForWalk, PageTableWalker, WalkResult};
use crate::memory::virt::vma::{
    find_gap, mark_vma_cow, ProtectBy, ProtectError, SharedPages, VmaBacking, VmaDescriptor, VmaFlags, VmaTree,
    MAX_VMAS_PER_PROCESS,
};
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

// ─────────────────────────────────────────────────────────────────────────────
// USER ADDRESS SPACE
// ─────────────────────────────────────────────────────────────────────────────

/// Below: the program and its heap. Above: what `mmap` gives, from a place that is drawn for each program.
pub const USER_MMAP_BASE: u64 = 0x0000_7000_0000_0000;

/// How far a part of the memory of a program is moved: any page of 1 TiB, so that somebody who can only try has one chance
/// in 268 million, and is seen long before.
pub fn random_slide() -> u64 {
    (crate::security::crypto::rng_u64() & 0x0FFF_FFFF) * PAGE_SIZE as u64
}

/// Address space of a user process.
pub struct UserAddressSpace {
    inner: Mutex<UserAsInner>,
    /// Serializes page-table unmap/remap vs remote-memory physical copies.
    pt_lock: Mutex<()>,
    /// Active remote address-space borrows (prevents `exec`/`wait` UAF).
    remote_refs: AtomicU32,
    /// Processes that have this memory: more than one after `clone(CLONE_VM)`. The last one frees it.
    owners: AtomicU32,
    /// Changes of the areas that have begun, and not ended.
    changes: AtomicU32,
    leaving: Leaving,
    /// Bytes of all the areas: what `RLIMIT_AS` bounds, without a walk.
    mapped: AtomicU64,
    pml4_phys: PhysAddr,
    /// Associated process ID (for targeted TLB shootdown).
    pub pid: u64,
    /// ELF base of user heap. 0 indicates that no ELF has published its
    /// initial break yet and the historical brk() fallback must be used.
    pub heap_start: AtomicU64,
    /// Current absolute break of user heap.
    pub heap_end: AtomicU64,
}

#[allow(dead_code)]
struct UserAsInner {
    vma_tree: VmaTree,
    /// Where the search for a free place starts.
    mmap_hint: VirtAddr,
}

/// What `munmap` has taken out of the areas, and whose pages are not all gone: whoever gets these addresses next would find them.
#[derive(Default)]
struct Leaving {
    start: AtomicU64,
    /// 0: nothing.
    end: AtomicU64,
    /// The pages are those of this memory only, or are counted.
    are_own: AtomicBool,
}

/// A change of the areas is being made ([`UserAddressSpace::changing`]).
pub struct Changing<'a>(&'a UserAddressSpace);

impl Drop for Changing<'_> {
    fn drop(&mut self) {
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        self.0.changes.fetch_sub(1, Ordering::Relaxed);
    }
}

// SAFETY: UserAddressSpace is thread-safe via its internal Mutex.
unsafe impl Sync for UserAddressSpace {}
unsafe impl Send for UserAddressSpace {}

impl UserAddressSpace {
    /// Creates a new empty user address space.
    ///
    /// `pml4_phys` must have already been constructed (cloned kernel entries).
    pub fn new(pml4_phys: PhysAddr, pid: u64) -> Self {
        UserAddressSpace {
            inner: Mutex::new(UserAsInner {
                vma_tree: VmaTree::new(),
                mmap_hint: VirtAddr::new(USER_MMAP_BASE + random_slide()),
            }),
            pt_lock: Mutex::new(()),
            remote_refs: AtomicU32::new(0),
            owners: AtomicU32::new(1),
            changes: AtomicU32::new(0),
            leaving: Leaving::default(),
            mapped: AtomicU64::new(0),
            pml4_phys,
            pid,
            heap_start: AtomicU64::new(0),
            heap_end: AtomicU64::new(0),
        }
    }

    /// Physical address of this space's PML4.
    pub fn pml4_phys(&self) -> PhysAddr {
        self.pml4_phys
    }

    pub fn mapped_bytes(&self) -> u64 {
        self.mapped.load(Ordering::Relaxed)
    }

    /// One more process has this memory.
    pub fn share(&self) {
        self.owners.fetch_add(1, Ordering::AcqRel);
    }

    /// A process leaves this memory. `false`: it was the last one, and still has it.
    pub fn leave_to_others(&self) -> bool {
        self.owners.fetch_update(Ordering::AcqRel, Ordering::Acquire, |owners| (owners > 1).then(|| owners - 1)).is_ok()
    }

    /// Pins this address space against concurrent teardown (`exec`/`wait`).
    #[inline]
    pub fn pin_remote(&self) {
        self.remote_refs.fetch_add(1, Ordering::AcqRel);
    }

    /// Releases a remote address-space pin acquired via [`Self::pin_remote`].
    #[inline]
    pub fn unpin_remote(&self) {
        self.remote_refs.fetch_sub(1, Ordering::Release);
    }

    /// Waits until all temporary remote address-space borrowers have dropped.
    #[inline]
    pub fn wait_remote_unpinned(&self) {
        while self.remote_refs.load(Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }
    }

    /// Serializes page-table unmap/remap against remote physical memory copies.
    #[inline]
    pub fn lock_pt(&self) -> spin::MutexGuard<'_, ()> {
        self.pt_lock.lock()
    }

    /// Like [`Self::lock_pt`], for one that shares the kernel: the others give it back soon, but a task that sleeps
    /// with it only does once it is alone.
    #[inline]
    pub fn lock_pt_briefly(&self) -> Option<spin::MutexGuard<'_, ()>> {
        const TRIES: usize = 20_000;
        self.pt_lock.try_lock().or_else(|| {
            (0..TRIES).find_map(|_| {
                core::hint::spin_loop();
                self.pt_lock.try_lock()
            })
        })
    }

    /// Like [`Self::lock_pt`], for a caller that may already hold it.
    #[inline]
    pub fn try_lock_pt(&self) -> Option<spin::MutexGuard<'_, ()>> {
        self.pt_lock.try_lock()
    }

    /// Initializes brk bounds of this space after ELF loading.
    #[inline]
    pub fn init_heap_bounds(&self, brk_start: u64) {
        self.heap_start.store(brk_start, Ordering::Release);
        self.heap_end.store(brk_start, Ordering::Release);
    }

    /// Returns the first address not covered by HEAP VMAs in
    /// `[start, end)`. `None` indicates a non-heap VMA occupies the range.
    pub fn heap_covered_end_from(&self, start: VirtAddr, end: VirtAddr) -> Option<VirtAddr> {
        let inner = self.inner.lock();
        let mut cursor = start.as_u64();
        let end_raw = end.as_u64();

        while cursor < end_raw {
            let addr = VirtAddr::new(cursor);
            let Some(vma) = inner.vma_tree.find(addr) else {
                return Some(addr);
            };
            if !vma.flags.contains(VmaFlags::HEAP) {
                return None;
            }
            let next = vma.end.as_u64();
            if next <= cursor {
                return None;
            }
            cursor = next.min(end_raw);
        }

        Some(end)
    }

    /// Maps `virt` → `frame` directly (without VMA — for the ELF loader).
    ///
    /// # Safety
    /// `virt` must be in user space (< USER_END).
    pub unsafe fn map_page<A: FrameAllocatorForWalk>(
        &self,
        virt: VirtAddr,
        frame: Frame,
        flags: PageFlags,
        alloc: &A,
    ) -> Result<(), AllocError> {
        debug_assert!(
            virt.as_u64() < USER_END.as_u64(),
            "map_page : adresse hors user"
        );
        let mut walker = PageTableWalker::new(self.pml4_phys);
        walker.map(virt, frame, flags, alloc)?;
        flush_single(virt);
        Ok(())
    }

    /// Maps `virt` -> `frame` without invalidating the TLB.
    ///
    /// # Safety
    /// Use only for a freshly reserved userspace range, before
    /// publishing the VMA and before any user access to this range.
    /// Paths that replace or unmap a page must continue using
    /// `map_page()` or perform their own invalidation.
    pub unsafe fn map_page_unflushed<A: FrameAllocatorForWalk>(
        &self,
        virt: VirtAddr,
        frame: Frame,
        flags: PageFlags,
        alloc: &A,
    ) -> Result<(), AllocError> {
        // PATCH-MEM-01: hard assert (not debug_assert) — in release, corruption
        // would be silent if virt >= USER_END (overwriting kernel space).
        assert!(
            virt.as_u64() < USER_END.as_u64(),
            "map_page_unflushed: adresse hors espace utilisateur: {:#x} >= USER_END {:#x}",
            virt.as_u64(),
            USER_END.as_u64()
        );
        let mut walker = PageTableWalker::new(self.pml4_phys);
        walker.map(virt, frame, flags, alloc)?;
        Ok(())
    }

    /// Unmaps `virt` (without VMA).
    ///
    /// # Safety
    /// `virt` must be in the user address space of this table.
    pub unsafe fn unmap_page(&self, virt: VirtAddr) -> Option<Frame> {
        let mut walker = PageTableWalker::new(self.pml4_phys);
        let result = walker.unmap(virt);
        if result.is_some() {
            flush_single(virt);
        }
        result
    }

    /// Translates a user virtual address into physical.
    pub fn translate(&self, virt: VirtAddr) -> Option<PhysAddr> {
        let walker = PageTableWalker::new(self.pml4_phys);
        match walker.walk_read(virt) {
            WalkResult::Leaf { entry, .. } => {
                let off = virt.as_u64() & (PAGE_SIZE as u64 - 1);
                Some(PhysAddr::new(entry.phys_addr().as_u64() + off))
            }
            _ => None,
        }
    }

    /// Finds the VMA containing `addr`.
    pub fn find_vma(&self, addr: VirtAddr) -> Option<*const VmaDescriptor> {
        let inner = self.inner.lock();
        inner.vma_tree.find(addr).map(|v| v as *const _)
    }

    /// What `look` says of the area that contains `address`.
    pub fn with_vma<T>(&self, address: VirtAddr, look: impl FnOnce(&VmaDescriptor) -> T) -> Option<T> {
        self.inner.lock().vma_tree.find(address).map(|vma| look(vma))
    }

    /// Adds flags to the VMA containing `addr` (PROC-VMA / V-17).
    pub fn set_vma_flags(&self, addr: VirtAddr, extra: VmaFlags) -> bool {
        let mut inner = self.inner.lock();
        if let Some(vma) = inner.vma_tree.find_mut(addr) {
            vma.flags |= extra;
            true
        } else {
            false
        }
    }

    /// The next area in `[start, end)`, cut at both ends, with its flags and where its pages come from.
    pub fn next_area(&self, start: VirtAddr, end: VirtAddr) -> Option<(VirtAddr, VirtAddr, VmaFlags, VmaBacking)> {
        let inner = self.inner.lock();
        let vma = inner.vma_tree.find_first_overlapping(start, end)?;
        let from = VirtAddr::new(vma.start.as_u64().max(start.as_u64()));
        let to = VirtAddr::new(vma.end.as_u64().min(end.as_u64()));
        Some((from, to, vma.flags, vma.backing))
    }

    /// Gives each area to `see`, from the lowest one on.
    pub fn each_area(&self, see: &mut dyn FnMut(&VmaDescriptor)) {
        self.inner.lock().vma_tree.iter().for_each(see);
    }

    /// Whether the program has a page there, even one that it may not touch now.
    pub fn has_a_page(&self, at: VirtAddr) -> bool {
        crate::memory::virt::page_table::walker::PageTableWalker::new(self.pml4_phys).entry(at).is_some_and(|entry| entry.frame_or_prot_none().is_some())
    }

    /// Takes the pages of `start..end` out of the tables. They belong to somebody else, and stay.
    ///
    /// # Safety
    /// No processor runs this program any more, and nobody else changes these tables.
    pub unsafe fn forget_pages(&self, start: VirtAddr, end: VirtAddr) {
        let mut walker = crate::memory::virt::page_table::walker::PageTableWalker::new(self.pml4_phys);
        let mut at = start.as_u64();
        while at < end.as_u64() {
            let next = walker.next_used(VirtAddr::new(at));
            if next == at {
                let _is_somebodys = walker.unmap(VirtAddr::new(at));
                at += crate::memory::core::PAGE_SIZE as u64;
            } else {
                at = next;
            }
        }
    }

    /// More than one process has this memory (`CLONE_VM`).
    pub fn has_several_owners(&self) -> bool {
        self.owners.load(Ordering::Acquire) > 1
    }

    /// Marks all private writable VMAs as CoW after fork().
    pub fn mark_all_writable_vmas_cow(&self) {
        let mut inner = self.inner.lock();
        inner.vma_tree.for_each_mut(mark_vma_cow);
    }

    /// The areas that a `fork` does not give to the child.
    pub fn uncopied_areas(&self) -> Vec<(VirtAddr, VirtAddr)> {
        let inner = self.inner.lock();
        let kept = inner.vma_tree.iter().filter(|vma| vma.flags.contains(VmaFlags::DONTCOPY));
        kept.map(|vma| (vma.start, vma.end)).collect()
    }

    /// Clones internal metadata from parent to fork() child.
    pub fn clone_inner_for_fork(&self, child: &UserAddressSpace) -> bool {
        let src = self.inner.lock();
        let Some(cloned_tree) = src.vma_tree.clone_for_fork() else {
            return false;
        };
        child.mapped.store(cloned_tree.iter().map(|vma| vma.size() as u64).sum(), Ordering::Relaxed);

        let mut dst = child.inner.lock();
        dst.vma_tree = cloned_tree;
        dst.mmap_hint = src.mmap_hint;
        true
    }

    /// To be kept as long as the areas do not say what the pages are.
    pub fn changing(&self) -> Changing<'_> {
        self.changes.fetch_add(1, Ordering::Relaxed);
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        Changing(self)
    }

    /// Asked after a fault of the kernel, by a processor that is alone in it: whether nobody can tell any more what this memory
    /// has. The program must not go on: it could find something else than what it has written.
    pub fn is_half_changed(&self) -> bool {
        self.changes.load(Ordering::Relaxed) != 0
    }

    /// Registers a new VMA in the address space.
    ///
    /// # Safety
    /// The descriptor must have been allocated by the slab and the caller
    /// yields ownership to the VmaTree.
    pub unsafe fn insert_vma(&self, vma: *mut VmaDescriptor) -> bool {
        let _changing = self.changing();
        let mut inner = self.inner.lock();
        // SAFETY: a descriptor that the caller gives, not in any tree yet.
        let size = unsafe { (*vma).size() } as u64;
        let result = inner.vma_tree.insert(vma);
        if result {
            self.mapped.fetch_add(size, Ordering::Relaxed);
        }
        result
    }

    /// Removes the VMA starting at `start`.
    pub fn remove_vma(&self, start: VirtAddr) -> Option<*mut VmaDescriptor> {
        let _changing = self.changing();
        let mut inner = self.inner.lock();
        let result = inner.vma_tree.remove(start);
        if let Some(vma) = result {
            // SAFETY: just out of the tree, and still there.
            self.mapped.fetch_sub(unsafe { (*vma).size() } as u64, Ordering::Relaxed);
        }
        result
    }

    /// Removes or splits the next VMA overlapping `[range_start, range_end)` under the VMA lock.
    /// Returns `Ok(None)` when no more VMAs overlap the range, or `Err(true)` on OOM/limit.
    ///
    /// The part that is returned keeps its shared pages: it is dropped once no processor has their addresses.
    pub fn unmap_vma_range_next(
        &self,
        range_start: VirtAddr,
        range_end: VirtAddr,
    ) -> Result<Option<VmaDescriptor>, bool> {
        let _changing = self.changing();
        let mut inner = self.inner.lock();
        let Some(vma) = inner.vma_tree.find_first_overlapping(range_start, range_end) else {
            return Ok(None);
        };
        let (v_start, v_end) = (vma.start, vma.end);
        let overlap_start = VirtAddr::new(v_start.as_u64().max(range_start.as_u64()));
        let overlap_end = VirtAddr::new(v_end.as_u64().min(range_end.as_u64()));
        let has_left = v_start.as_u64() < overlap_start.as_u64();
        let has_right = overlap_end.as_u64() < v_end.as_u64();
        let removed = vma.part(overlap_start, overlap_end);

        match (has_left, has_right) {
            (false, false) => {
                let ptr = inner.vma_tree.remove(v_start).ok_or(true)?;
                // SAFETY: `remove` transfers descriptor ownership out of the tree.
                let _ = unsafe { Box::from_raw(ptr) };
            }
            (true, false) => {
                let vma_mut = inner.vma_tree.find_mut(v_start).ok_or(true)?;
                vma_mut.end = overlap_start;
            }
            (false, true) => {
                let ptr = inner.vma_tree.remove(v_start).ok_or(true)?;
                // SAFETY: exclusive tree lock held and `ptr` is uniquely owned here.
                unsafe {
                    (*ptr).file_offset = (*ptr).offset_of(overlap_end);
                    (*ptr).start = overlap_end;
                    if !inner.vma_tree.insert(ptr) {
                        let _ = Box::from_raw(ptr);
                        return Err(true);
                    }
                }
            }
            (true, true) => {
                let right = vma.part(overlap_end, v_end);
                if inner.vma_tree.len() >= MAX_VMAS_PER_PROCESS {
                    return Err(true);
                }
                let right_ptr = Box::into_raw(Box::new(right));

                let Some(vma_mut) = inner.vma_tree.find_mut(v_start) else {
                    let _ = unsafe { Box::from_raw(right_ptr) };
                    return Err(true);
                };
                vma_mut.end = overlap_start;
                // SAFETY: `right_ptr` does not overlap the shrunken left VMA or any other VMA.
                if !unsafe { inner.vma_tree.insert(right_ptr) } {
                    let _ = unsafe { Box::from_raw(right_ptr) };
                    return Err(true);
                }
            }
        }

        self.mapped.fetch_sub(removed.size() as u64, Ordering::Relaxed);
        self.leaving.start.store(overlap_start.as_u64(), Ordering::Relaxed);
        self.leaving.are_own.store(matches!(removed.backing, VmaBacking::Anonymous | VmaBacking::File), Ordering::Relaxed);
        self.leaving.end.store(overlap_end.as_u64(), Ordering::Release);
        Ok(Some(removed))
    }

    /// The pages of what [`Self::unmap_vma_range_next`] has given are gone.
    pub fn has_left(&self) {
        self.leaving.end.store(0, Ordering::Release);
    }

    /// The addresses that a fault of the kernel has left between the two, and whether their pages are only those of this memory.
    pub fn is_leaving(&self) -> Option<(VirtAddr, VirtAddr, bool)> {
        let Leaving { start, end, are_own } = &self.leaving;
        let end = Some(end.load(Ordering::Acquire)).filter(|&end| end != 0)?;
        Some((VirtAddr::new(start.load(Ordering::Relaxed)), VirtAddr::new(end), are_own.load(Ordering::Relaxed)))
    }

    /// Forgets every area: the process has ended. The shared pages that nobody else has go back to the machine.
    ///
    /// The pages that only this process still shares go as well: `pause` is called between two pieces of them.
    pub fn forget_areas(&self, pause: &dyn Fn()) {
        let mut areas = core::mem::take(&mut self.inner.lock().vma_tree);
        self.mapped.store(0, Ordering::Relaxed);
        if self.is_half_changed() {
            // What they lead to may be anything. The pages are found by their tables.
            core::mem::forget(areas);
            return;
        }
        areas.for_each_mut(|area| {
            if let Some(pages) = area.pages.take() {
                SharedPages::leave(pages, pause);
            }
        });
    }

    /// Pages shared with others that the end of this process would help to free.
    pub fn shared_pages(&self) -> u64 {
        let inner = self.inner.lock();
        let share = |vma: &VmaDescriptor| {
            let anonymous = vma.pages.as_ref().map_or(0, |pages| pages.used() / Arc::strong_count(pages) as u64);
            let of_files = vma.file.as_ref().map_or(0, |file| file.held_pages() / Arc::strong_count(file) as u64);
            anonymous + of_files
        };
        inner.vma_tree.iter().map(share).sum()
    }

    /// Returns `true` iff `[start, end)` is completely covered by VMAs with no holes.
    pub fn verify_vma_range_covered(&self, start: VirtAddr, end: VirtAddr) -> bool {
        self.every_vma_in(start, end, |_| true)
    }

    /// Returns `true` iff `[start, end)` has no holes and `check` accepts every VMA in it.
    pub fn every_vma_in(
        &self,
        start: VirtAddr,
        end: VirtAddr,
        check: impl Fn(&VmaDescriptor) -> bool,
    ) -> bool {
        let inner = self.inner.lock();
        let mut cursor = start.as_u64();
        let end_raw = end.as_u64();
        while cursor < end_raw {
            let Some(vma) = inner.vma_tree.find(VirtAddr::new(cursor)) else {
                return false;
            };
            if vma.end.as_u64() <= cursor || !check(vma) {
                return false;
            }
            cursor = vma.end.as_u64().min(end_raw);
        }
        true
    }

    /// Splits (if partial) and updates VMA permissions for the next chunk starting at `cursor`
    /// within `[cursor, range_end)` while holding `self.inner`.
    /// Returns `Ok(Some((sub_start, sub_end, effective_page_flags, is_shared)))`,
    /// or `Ok(None)` if `cursor >= range_end`.
    pub fn protect_vma_range_next(
        &self,
        cursor: VirtAddr,
        range_end: VirtAddr,
        base_page_flags: PageFlags,
        new_perm_vma: VmaFlags,
        by: ProtectBy,
    ) -> Result<Option<(VirtAddr, VirtAddr, PageFlags, bool)>, ProtectError> {
        if cursor.as_u64() >= range_end.as_u64() {
            return Ok(None);
        }
        let _changing = self.changing();
        let mut inner = self.inner.lock();
        let Some(vma_ref) = inner.vma_tree.find(cursor) else {
            return Err(ProtectError::NotMapped);
        };

        // Checked under the lock that protects the change.
        if !vma_ref.may_get(new_perm_vma, by) {
            return Err(ProtectError::Denied);
        }
        let effective_vma_flags = vma_ref.flags_with(new_perm_vma, by);
        let is_shared = vma_ref.is_shared();
        let (v_start, v_end, v_page_flags) = (vma_ref.start, vma_ref.end, vma_ref.page_flags);

        let sub_start = cursor;
        let sub_end = VirtAddr::new(v_end.as_u64().min(range_end.as_u64()));
        let preserve_pinned = is_shared || v_page_flags.contains(PageFlags::PINNED);
        // The registers of a device stay out of the cache, whatever the rights.
        let kept = v_page_flags.only(PageFlags::CACHING);
        let effective_page_flags = if preserve_pinned {
            base_page_flags.set(PageFlags::PINNED).set(kept)
        } else {
            base_page_flags.set(kept)
        };

        let has_before = sub_start.as_u64() > v_start.as_u64();
        let has_after = sub_end.as_u64() < v_end.as_u64();
        let added = (has_before as usize) + (has_after as usize);
        if inner.vma_tree.len() + added > MAX_VMAS_PER_PROCESS {
            return Err(ProtectError::TooManyVmas);
        }

        let mut middle_desc = vma_ref.part(sub_start, sub_end);
        let after_ptr = if has_after {
            Some(Box::into_raw(Box::new(vma_ref.part(sub_end, v_end))))
        } else {
            None
        };

        if has_before {
            middle_desc.flags = effective_vma_flags;
            middle_desc.page_flags = effective_page_flags;
            let middle_ptr = Box::into_raw(Box::new(middle_desc));

            let Some(vma_mut) = inner.vma_tree.find_mut(cursor) else {
                unsafe {
                    drop(Box::from_raw(middle_ptr));
                    if let Some(ap) = after_ptr {
                        drop(Box::from_raw(ap));
                    }
                }
                return Err(ProtectError::NotMapped);
            };
            vma_mut.end = sub_start;
            // SAFETY: `middle_ptr` lies strictly after `sub_start` and before `after_ptr`.
            if !unsafe { inner.vma_tree.insert(middle_ptr) } {
                unsafe {
                    drop(Box::from_raw(middle_ptr));
                    if let Some(ap) = after_ptr {
                        drop(Box::from_raw(ap));
                    }
                }
                return Err(ProtectError::TooManyVmas);
            }
        } else {
            let Some(vma_mut) = inner.vma_tree.find_mut(cursor) else {
                if let Some(ap) = after_ptr {
                    unsafe { drop(Box::from_raw(ap)) };
                }
                return Err(ProtectError::NotMapped);
            };
            vma_mut.end = sub_end;
            vma_mut.flags = effective_vma_flags;
            vma_mut.page_flags = effective_page_flags;
        }

        if let Some(ap) = after_ptr {
            // SAFETY: `ap` lies strictly in `[sub_end, v_end)` after `middle`.
            if !unsafe { inner.vma_tree.insert(ap) } {
                unsafe { drop(Box::from_raw(ap)) };
                return Err(ProtectError::TooManyVmas);
            }
        }

        Ok(Some((sub_start, sub_end, effective_page_flags, is_shared)))
    }

    /// Searches for a free gap of `size` bytes in user space.
    pub fn find_free_gap(&self, size: usize, hint: Option<VirtAddr>) -> Option<VirtAddr> {
        let inner = self.inner.lock();
        let hint_addr = hint.unwrap_or(inner.mmap_hint);
        find_gap(
            &inner.vma_tree,
            size,
            hint_addr,
            USER_START,
            USER_END,
        )
    }
}
