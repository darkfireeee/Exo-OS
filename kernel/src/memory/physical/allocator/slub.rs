// kernel/src/memory/physical/allocator/slub.rs
//
// SLUB allocator — optimized slab variant with reduced fragmentation.
// Uses partial slabs on full pages, without cache coloring
// but with finer partial slab management via a single list.
// Layer 0 — no external dependencies except `spin`.

use core::mem;
use core::ptr::NonNull;
#[cfg(test)]
use core::sync::atomic::AtomicU64;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

use crate::memory::core::constants::{SLAB_MAX_OBJ_SIZE, SLAB_MIN_OBJ_SIZE};
use crate::memory::core::{AllocError, AllocFlags, PhysAddr, PAGE_SIZE};
use crate::memory::physical::allocator::slab::{
    alloc_slab_backing_page, free_slab_backing_page, size_class_for, SizeClassInfo, N_SIZE_CLASSES, SIZE_CLASSES,
};

const SLUB_FREE_POISON: u8 = 0xCC;
const SLUB_FREELIST_WORD: usize = mem::size_of::<*mut u8>();

/// Empty pages that each cache keeps for its next objects. The others go back to programs: after a moment with
/// thousands of processes, the kernel would keep tens of MiB for ever.
const KEPT_EMPTY: usize = 16;
/// Content of a page that goes back: no header has it, so a late `free` in this page is refused.
const SLUB_GONE_POISON: u8 = 0xAB;

const _: () = assert!(
    SLAB_MIN_OBJ_SIZE >= SLUB_FREELIST_WORD,
    "SLUB objects must fit the encoded freelist pointer"
);
const _: () = {
    let mut i = 0;
    while i < N_SIZE_CLASSES {
        assert!(SIZE_CLASSES[i].size.is_power_of_two() && SIZE_CLASSES[i].size % 8 == 0, "objects are counted by shifts");
        i += 1;
    }
};
const _: () = assert!(
    SLAB_MAX_OBJ_SIZE < PAGE_SIZE,
    "SLUB objects must stay inside one backing page"
);

// ─────────────────────────────────────────────────────────────────────────────
// SLUB HEADER
// ─────────────────────────────────────────────────────────────────────────────

/// Stored at beginning of each slub page.
///
/// The freelist is encoded directly: each free object prefixes an 8-byte
/// XOR-encoded pointer (XOR with a per-slub key) to
/// resist use-after-free attacks.
#[repr(C, align(32))]
struct SlubHeader {
    /// Head of freelist (XOR-encoded).
    freelist: *mut u8,
    /// XOR key to encode/decode freelist.
    freelist_key: usize,
    /// Active objects in this slub.
    inuse: u16,
    /// Total objects.
    total: u16,
    /// Size class index.
    class_idx: u8,
    _pad: [u8; 3],
    /// Next/previous link in partial list.
    next: *mut SlubHeader,
    prev: *mut SlubHeader,
    /// One bit for each object, set while it is free: a second `free` is seen at once, without a walk of the
    /// freelist, that every `free` of the kernel would pay.
    free: [u64; FREE_WORDS],
}

const FREE_WORDS: usize = 8;
const _: () = assert!(mem::size_of::<SlubHeader>() <= 128, "SlubHeader trop grand");
const _: () = assert!(PAGE_SIZE - mem::size_of::<SlubHeader>() <= FREE_WORDS * 64 * SLAB_MIN_OBJ_SIZE);

impl SlubHeader {
    /// Encodes/decodes a freelist pointer with XOR.
    #[inline]
    fn encode_ptr(ptr: *mut u8, key: usize) -> *mut u8 {
        ((ptr as usize) ^ key) as *mut u8
    }

    /// Key of the page at this address.
    #[inline]
    fn key_of(page: usize) -> usize {
        page.wrapping_mul(0x9e3779b97f4a7c15)
    }

    /// Where the bit of the object number `index` is.
    #[inline]
    fn bit(index: usize) -> (usize, u64) {
        (index / 64, 1 << (index % 64))
    }

    /// Reads next element from freelist (XOR-decodes).
    ///
    /// SAFETY: `obj` is a valid pointer to a free object in this slub.
    #[inline]
    unsafe fn read_next(&self, obj: *mut u8) -> *mut u8 {
        let raw = core::ptr::read(obj as *const *mut u8);
        Self::encode_ptr(raw, self.freelist_key)
    }

    /// Writes next link in an object's freelist (XOR-encodes).
    ///
    /// SAFETY: `obj` is a valid pointer to a free object in this slub.
    #[inline]
    unsafe fn write_next(&self, obj: *mut u8, next: *mut u8) {
        let encoded = Self::encode_ptr(next, self.freelist_key);
        core::ptr::write(obj as *mut *mut u8, encoded);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SLUB CACHE
// ─────────────────────────────────────────────────────────────────────────────

pub struct SlubCache {
    info: SizeClassInfo,
    inner: Mutex<SlubCacheInner>,
    /// Objects given back a second time, and refused.
    #[cfg(test)]
    double_frees: AtomicU64,
    enabled: AtomicBool,
}

struct SlubCacheInner {
    /// Partial list: slubs with both free AND allocated objects.
    partial: *mut SlubHeader,
    partial_count: usize,
    /// Empty list: completely free slubs.
    empty: *mut SlubHeader,
    empty_count: usize,
    /// Number of full slubs (without pointer — not tracked).
    full_count: usize,
    // Note: no more vmalloc_bump — virtual address derived from phys via physmap
}

// SAFETY: SlubCache is protected by its internal Mutex.
unsafe impl Sync for SlubCache {}
unsafe impl Send for SlubCache {}

impl SlubCache {
    pub const fn new(info: SizeClassInfo) -> Self {
        SlubCache {
            info,
            inner: Mutex::new(SlubCacheInner {
                partial: core::ptr::null_mut(),
                partial_count: 0,
                empty: core::ptr::null_mut(),
                empty_count: 0,
                full_count: 0,
            }),
            #[cfg(test)]
            double_frees: AtomicU64::new(0),
            enabled: AtomicBool::new(false),
        }
    }

    pub fn enable(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    /// Allocates an object from this SLUB cache.
    pub fn alloc(&self, flags: AllocFlags) -> Result<NonNull<u8>, AllocError> {
        if !self.enabled.load(Ordering::Acquire) {
            return Err(AllocError::NotInitialized);
        }
        let mut inner = self.inner.lock();

        let ptr = if let Some(ptr) = self.alloc_partial(&mut inner) {
            ptr
        } else if let Some(ptr) = self.reactivate_empty(&mut inner) {
            ptr
        } else {
            match self.create_new_slub(&mut inner) {
                Ok(ptr) => {
                    ptr
                }
                Err(e) => {
                    return Err(e);
                }
            }
        };

        // T5-002 FIX: If ZEROED is requested, zero the allocated object.
        if flags.contains(AllocFlags::ZEROED) {
            unsafe {
                core::ptr::write_bytes(ptr.as_ptr(), 0, self.info.size);
            }
        }
        Ok(ptr)
    }

    /// Frees an object from this SLUB cache.
    ///
    /// # Safety
    /// `ptr` must have been allocated via this cache and no longer be used.
    pub unsafe fn free(&self, ptr: NonNull<u8>) {
        // SAFETY: contract of this function.
        let Some(page) = (unsafe { self.put(ptr) }) else {
            return;
        };
        let phys = page.as_ptr() as u64 - crate::memory::core::layout::PHYS_MAP_BASE.as_u64();
        // If the allocator refuses it, the page is lost, but nobody uses it.
        let _is_back = free_slab_backing_page(PhysAddr::new(phys)).is_ok();
    }

    /// Takes back an object. Returns its page when this cache does not need it any more.
    ///
    /// # Safety
    /// As [`Self::free`].
    unsafe fn put(&self, ptr: NonNull<u8>) -> Option<NonNull<u8>> {
        let mut inner = self.inner.lock();
        let page_start = ptr.as_ptr() as usize & !(PAGE_SIZE - 1);
        let header = page_start as *mut SlubHeader;

        if !self.object_belongs_to_slub(header, ptr.as_ptr()) {
            debug_assert!(false, "SLUB free outside cache object layout: {:p}", ptr);
            return None;
        }
        if (*header).inuse == 0 || self.is_free(header, ptr.as_ptr()) {
            debug_assert!(false, "SLUB double free detected: {:p}", ptr);
            return None;
        }

        // Poison before writing the encoded link so stale payload reads and writes
        // leave evidence when this object is allocated again.
        core::ptr::write_bytes(ptr.as_ptr(), SLUB_FREE_POISON, self.info.size);

        // SAFETY: header points to a SlubHeader managed by this cache.
        (*header).write_next(ptr.as_ptr(), (*header).freelist);
        (*header).freelist = ptr.as_ptr();
        let (word, bit) = SlubHeader::bit(self.index_of(header, ptr.as_ptr()));
        (*header).free[word] |= bit;
        (*header).inuse -= 1;

        let inuse = (*header).inuse;
        let total = (*header).total;
        let was_full = inuse + 1 == total;

        let mut leaves = None;
        let r = &mut *inner;
        if inuse == 0 {
            // SAFETY: valid header ptr; lists manipulated under cache lock.
            unsafe {
                if was_full {
                    // FIX-SLUB-FREE-01: if total==1 (class 2048), slub was
                    // not in partial but in full_count. slub_list_remove on
                    // an absent node cleared partial to null (loss of all partials).
                    r.full_count = r.full_count.saturating_sub(1);
                } else {
                    slub_list_remove(header, &mut r.partial, &mut r.partial_count);
                }
                if r.empty_count < KEPT_EMPTY {
                    slub_list_push_front(header, &mut r.empty, &mut r.empty_count);
                } else {
                    // In no list any more, and none of its objects is used: nobody else knows this page.
                    core::ptr::write_bytes(header.cast::<u8>(), SLUB_GONE_POISON, PAGE_SIZE);
                    leaves = NonNull::new(header.cast());
                }
            }
        } else if inuse + 1 == total {
            // Was full (unlisted), now partial
            r.full_count = r.full_count.saturating_sub(1);
            // SAFETY: valid header ptr; slub was full, moving to partial under lock.
            unsafe {
                slub_list_push_front(header, &mut r.partial, &mut r.partial_count);
            }
        } else {
        }
        leaves
    }

    // ─── private helpers ────────────────────────────────────────────────────

    fn alloc_partial(&self, inner: &mut SlubCacheInner) -> Option<NonNull<u8>> {
        while !inner.partial.is_null() {
            let h = inner.partial;
            // SAFETY: only its place is looked at, unless it can be read.
            if !unsafe { is_a_page(h) } {
                // What follows is lost, and never given to anybody.
                inner.full_count += inner.partial_count;
                (inner.partial, inner.partial_count) = (core::ptr::null_mut(), 0);
                return None;
            }
            // SAFETY: inner.partial points to a valid SlubHeader.
            let header = unsafe { &mut *h };
            if header.freelist.is_null() {
                // Slab with no free object but still in partial: isolate it.
                unsafe {
                    slub_list_remove(h, &mut inner.partial, &mut inner.partial_count);
                }
                inner.full_count += 1;
                continue;
            }

            let obj = header.freelist;
            if unsafe { !self.object_belongs_to_slub(h as *const SlubHeader, obj) } {
                debug_assert!(
                    false,
                    "SLUB freelist object escaped cache layout: {:p}",
                    obj
                );
                // Isolate slab with corrupted freelist to avoid blocking the cache.
                header.freelist = core::ptr::null_mut();
                unsafe {
                    slub_list_remove(h, &mut inner.partial, &mut inner.partial_count);
                }
                inner.full_count += 1;
                continue;
            }
            if unsafe { !self.free_poison_is_intact(obj) } {
                debug_assert!(false, "SLUB free object payload modified: {:p}", obj);
                // Remove altered object from freelist and repair if its next pointer is valid,
                // otherwise isolate the slab.
                let next = unsafe { header.read_next(obj) };
                if next.is_null()
                    || unsafe { self.object_belongs_to_slub(h as *const SlubHeader, next) }
                {
                    header.freelist = next;
                    header.inuse = header.inuse.saturating_add(1);
                    if header.inuse >= header.total || header.freelist.is_null() {
                        unsafe {
                            slub_list_remove(h, &mut inner.partial, &mut inner.partial_count);
                        }
                        inner.full_count += 1;
                    }
                } else {
                    header.freelist = core::ptr::null_mut();
                    unsafe {
                        slub_list_remove(h, &mut inner.partial, &mut inner.partial_count);
                    }
                    inner.full_count += 1;
                }
                continue;
            }

            // SAFETY: header is valid, obj points to a XOR-encoded free object.
            let next = unsafe { header.read_next(obj) };
            let (word, bit) = SlubHeader::bit(self.index_of(h, obj));
            header.free[word] &= !bit;
            header.freelist = next;
            header.inuse += 1;

            if header.inuse == header.total {
                // SAFETY: h = non-null partial (inuse == total); removal from partial list.
                unsafe {
                    slub_list_remove(h, &mut inner.partial, &mut inner.partial_count);
                }
                inner.full_count += 1;
            }
            return NonNull::new(obj);
        }
        None
    }

    fn reactivate_empty(&self, inner: &mut SlubCacheInner) -> Option<NonNull<u8>> {
        if inner.empty.is_null() {
            return None;
        }
        let h = inner.empty;
        // SAFETY: only its place is looked at, unless it can be read.
        if !unsafe { is_a_page(h) } {
            (inner.empty, inner.empty_count) = (core::ptr::null_mut(), 0);
            return None;
        }
        // SAFETY: non-null empty (verified); moving to partial under lock.
        unsafe {
            slub_list_remove(h, &mut inner.empty, &mut inner.empty_count);
            slub_list_push_front(h, &mut inner.partial, &mut inner.partial_count);
        }
        self.alloc_partial(inner)
    }

    fn create_new_slub(&self, inner: &mut SlubCacheInner) -> Result<NonNull<u8>, AllocError> {
        let phys = alloc_slab_backing_page()?;
        // Virtual address = direct physmap (PHYS_MAP_BASE + phys).
        // Physmap covers all physical RAM without additional mapping.
        let virt_base = crate::memory::core::layout::PHYS_MAP_BASE.as_u64() + phys.as_u64();
        // SAFETY: a new page, all of it in the physmap.
        unsafe { self.add_page(inner, virt_base) }?;
        self.alloc_partial(inner).ok_or(AllocError::OutOfMemory)
    }

    /// Cuts a page into objects.
    ///
    /// # Safety
    /// `virt_base` is a whole page that belongs to this cache from now on.
    unsafe fn add_page(&self, inner: &mut SlubCacheInner, virt_base: u64) -> Result<(), AllocError> {
        let key = SlubHeader::key_of(virt_base as usize);

        let header_end = mem::size_of::<SlubHeader>();
        let first_off = align_up_slub(header_end, self.info.alignment);
        let usable = PAGE_SIZE - first_off;
        let n_objs = usable / self.info.size;
        let class_idx = size_class_for(self.info.size).ok_or(AllocError::InvalidParams)?;
        if n_objs == 0 || n_objs > u16::MAX as usize || class_idx > u8::MAX as usize {
            return Err(AllocError::InvalidParams);
        }

        // SAFETY: virt_base points to a valid freshly mapped page.
        unsafe {
            // Build XOR-encoded freelist
            for i in 0..n_objs {
                let obj = (virt_base as usize + first_off + i * self.info.size) as *mut u8;
                let next = if i + 1 < n_objs {
                    (virt_base as usize + first_off + (i + 1) * self.info.size) as *mut u8
                } else {
                    core::ptr::null_mut()
                };
                core::ptr::write_bytes(obj, SLUB_FREE_POISON, self.info.size);
                let encoded = ((next as usize) ^ key) as *mut u8;
                core::ptr::write(obj as *mut *mut u8, encoded);
            }

            let header = virt_base as *mut SlubHeader;
            let first_obj = (virt_base as usize + first_off) as *mut u8;
            core::ptr::write(
                header,
                SlubHeader {
                    freelist: first_obj,
                    freelist_key: key,
                    inuse: 0,
                    total: n_objs as u16,
                    class_idx: class_idx as u8,
                    _pad: [0; 3],
                    next: core::ptr::null_mut(),
                    prev: core::ptr::null_mut(),
                    // Those after the last object are never looked at.
                    free: [u64::MAX; FREE_WORDS],
                },
            );
            slub_list_push_front(header, &mut inner.partial, &mut inner.partial_count);
        }

        Ok(())
    }

    unsafe fn object_belongs_to_slub(&self, header: *const SlubHeader, obj: *mut u8) -> bool {
        if header.is_null() || obj.is_null() {
            return false;
        }

        let header = &*header;
        let Some(class_idx) = size_class_for(self.info.size) else {
            return false;
        };
        if header.freelist_key != SlubHeader::key_of(header as *const SlubHeader as usize)
            || header.class_idx as usize != class_idx
            || header.total == 0
            || header.inuse > header.total
        {
            return false;
        }

        let first_off = align_up_slub(mem::size_of::<SlubHeader>(), self.info.alignment);
        let page_start = header as *const SlubHeader as usize;
        let Some(first_obj) = page_start.checked_add(first_off) else {
            return false;
        };
        let Some(obj_span) = (header.total as usize).checked_mul(self.info.size) else {
            return false;
        };
        let Some(obj_end) = first_obj.checked_add(obj_span) else {
            return false;
        };
        let addr = obj as usize;

        addr >= first_obj && addr < obj_end && (addr - first_obj) & (self.info.size - 1) == 0
    }

    /// Number of `obj` in its page: it is one of its objects ([`Self::object_belongs_to_slub`]).
    #[inline]
    fn index_of(&self, header: *const SlubHeader, obj: *mut u8) -> usize {
        let first = align_up_slub(mem::size_of::<SlubHeader>(), self.info.alignment);
        (obj as usize - header as usize - first) >> self.info.size.trailing_zeros()
    }

    /// # Safety
    /// `obj` is one of the objects of this page, that belongs to this cache.
    #[inline]
    unsafe fn is_free(&self, header: *const SlubHeader, obj: *mut u8) -> bool {
        let (word, bit) = SlubHeader::bit(self.index_of(header, obj));
        // SAFETY: contract of this function.
        unsafe { (*header).free[word] & bit != 0 }
    }

    /// Is a free object as `put` has left it, after its first word?
    ///
    /// # Safety
    /// `obj` is a free object of this cache.
    unsafe fn free_poison_is_intact(&self, obj: *const u8) -> bool {
        const WORD: u64 = u64::from_ne_bytes([SLUB_FREE_POISON; 8]);
        // SAFETY: whole words of the object: its size is a multiple of 8, and so is its address.
        (1..self.info.size / 8).all(|i| unsafe { obj.cast::<u64>().add(i).read() } == WORD)
    }
}

#[inline]
fn align_up_slub(val: usize, align: usize) -> usize {
    (val + align - 1) & !(align - 1)
}

// ─────────────────────────────────────────────────────────────────────────────
// LIST OPERATIONS
// ─────────────────────────────────────────────────────────────────────────────

/// Whether there is a page of objects at `node`: the links between the pages may be damaged, as any memory, and what they lead to is
/// changed.
///
/// # Safety
/// The lock of the cache is held.
#[inline]
unsafe fn is_a_page(node: *mut SlubHeader) -> bool {
    let at = node as usize;
    #[cfg(not(test))]
    let is_memory = {
        use crate::memory::core::layout::{physmap_limit, PHYS_MAP_BASE};
        (at as u64).wrapping_sub(PHYS_MAP_BASE.as_u64()) < physmap_limit()
    };
    // The pages of the tests are in the heap of a program.
    #[cfg(test)]
    let is_memory = at >> 47 == 0;
    // SAFETY: all the memory of the machine is there.
    at != 0 && at.is_multiple_of(PAGE_SIZE) && is_memory && unsafe { (*node).freelist_key } == SlubHeader::key_of(at)
}

unsafe fn slub_list_push_front(
    node: *mut SlubHeader,
    head: &mut *mut SlubHeader,
    count: &mut usize,
) {
    (*node).prev = core::ptr::null_mut();
    (*node).next = *head;
    if is_a_page(*head) {
        (*(*head)).prev = node;
    }
    *head = node;
    *count += 1;
}

unsafe fn slub_list_remove(node: *mut SlubHeader, head: &mut *mut SlubHeader, count: &mut usize) {
    if node.is_null() {
        return;
    }
    let prev = (*node).prev;
    let next = (*node).next;
    // Its neighbours must know it: a link that is damaged, or a list that was given up, leads elsewhere.
    if *head == node {
        *head = next;
    } else if is_a_page(prev) && (*prev).next == node {
        (*prev).next = next;
    }
    if is_a_page(next) && (*next).prev == node {
        (*next).prev = prev;
    }
    (*node).prev = core::ptr::null_mut();
    (*node).next = core::ptr::null_mut();
    *count = count.saturating_sub(1);
}

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL SLUB CACHE TABLE
// ─────────────────────────────────────────────────────────────────────────────

macro_rules! slub_caches_init {
    ($($size:expr, $align:expr);*) => {
        [$(SlubCache::new(SizeClassInfo::new($size, $align)),)*]
    }
}

pub static SLUB_CACHES: [SlubCache; N_SIZE_CLASSES] = slub_caches_init! {
       8,  8;
      16, 16;
      32, 16;
      64, 64;
     128, 64;
     256, 64;
     512, 64;
    1024, 64;
    2048, 64
};

pub fn init_all() {
    for cache in &SLUB_CACHES {
        cache.enable();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[repr(align(4096))]
    struct Page([u8; PAGE_SIZE]);

    /// `N` pages in a cache of objects of `size` bytes, and all these objects.
    fn full(cache: &SlubCache, pages: &mut [Page]) -> Vec<NonNull<u8>> {
        let mut inner = cache.inner.lock();
        for page in pages {
            // SAFETY: the page lives longer than the cache, that is the only one to use it.
            unsafe { cache.add_page(&mut inner, page.0.as_mut_ptr() as u64) }.unwrap();
        }
        core::iter::from_fn(|| cache.alloc_partial(&mut inner)).collect()
    }

    fn pages(n: usize) -> Vec<Page> {
        (0..n).map(|_| Page([0; PAGE_SIZE])).collect()
    }

    #[test]
    fn empty_pages_go_back_but_a_few() {
        // 2048: a page has only one object, so it is never in the partial list.
        for size in [64, 512, 2048] {
            let mut memory = pages(KEPT_EMPTY + 5);
            let cache = SlubCache::new(SizeClassInfo::new(size, 64));
            let objects = full(&cache, &mut memory);
            // SAFETY: each object is given back once.
            let gone: Vec<_> = objects.iter().filter_map(|&object| unsafe { cache.put(object) }).collect();
            assert_eq!(gone.len(), 5, "objects of {size} bytes");
            let inner = cache.inner.lock();
            assert_eq!((inner.empty_count, inner.partial_count, inner.full_count), (KEPT_EMPTY, 0, 0));
        }
    }

    #[test]
    fn a_page_with_one_object_left_stays() {
        let mut memory = pages(KEPT_EMPTY + 2);
        let cache = SlubCache::new(SizeClassInfo::new(512, 64));
        let objects = full(&cache, &mut memory);
        let page_of = |object: NonNull<u8>| object.as_ptr() as usize & !(PAGE_SIZE - 1);
        let kept = objects[0];
        // SAFETY: each object is given back once.
        let gone: Vec<_> = objects[1..].iter().filter_map(|&object| unsafe { cache.put(object) }).collect();
        assert!(gone.len() == 1 && page_of(gone[0]) != page_of(kept));
    }

    /// Whatever the order, an object is given to one owner at a time, and a second `free` is always seen.
    #[test]
    fn every_object_has_one_owner_at_a_time() {
        for size in [8, 64, 1024, 2048] {
            let mut memory = pages(3);
            let cache = SlubCache::new(SizeClassInfo::new(size, 64.min(size)));
            let mut taken = full(&cache, &mut memory);
            let all = taken.len();
            let mut given: Vec<NonNull<u8>> = Vec::new();
            let mut random = 0x9E37_79B9_7F4A_7C15u64;
            for _ in 0..20 * all {
                random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
                if random & 1 == 0 && !taken.is_empty() {
                    let object = taken.swap_remove(random as usize / 2 % taken.len());
                    // SAFETY: it was taken, and is given back once.
                    unsafe { cache.put(object) };
                    given.push(object);
                } else {
                    let mut inner = cache.inner.lock();
                    let next = cache.alloc_partial(&mut inner).or_else(|| cache.reactivate_empty(&mut inner));
                    if let Some(object) = next {
                        let at = given.iter().position(|&free| free == object);
                        given.swap_remove(at.expect("given twice"));
                        taken.push(object);
                    } else {
                        assert_eq!(taken.len(), all);
                    }
                }
            }
            assert_eq!(cache.double_frees.load(Ordering::Relaxed), 0);
        }
    }

    /// Something else has written over the links between the pages: what is lost is lost, but nothing is read where they lead.
    #[test]
    fn links_that_are_damaged_lead_nowhere() {
        const WILD: [usize; 3] = [0x8060_4020_1008_0402, 0x0000_7FFF_FFFF_F123, 0xFFFF_BFFF_FFFF_F000];
        for wild in WILD {
            for what in 0..5 {
                let mut memory = pages(4);
                let cache = SlubCache::new(SizeClassInfo::new(512, 64));
                let objects = full(&cache, &mut memory);
                // One free object in each page, that is then in the list.
                let each = PAGE_SIZE / 512 - 1;
                for page in 0..4 {
                    // SAFETY: each object is given back once.
                    unsafe { cache.put(objects[page * each]) };
                }
                {
                    let mut inner = cache.inner.lock();
                    let first = inner.partial;
                    // SAFETY: a page of the test.
                    unsafe {
                        match what {
                            0 => (*first).next = wild as *mut _,
                            1 => (*first).prev = wild as *mut _,
                            2 => (*(*first).next).prev = wild as *mut _,
                            3 => inner.partial = wild as *mut _,
                            _ => inner.empty = wild as *mut _,
                        }
                    }
                }
                let mut again: Vec<_> = core::iter::from_fn(|| {
                    let mut inner = cache.inner.lock();
                    cache.alloc_partial(&mut inner).or_else(|| cache.reactivate_empty(&mut inner))
                })
                .collect();
                assert!(again.len() >= if what == 3 { 0 } else { 1 } && again.len() <= 4, "{what}: {}", again.len());
                again.sort();
                again.dedup();
                assert!(again.iter().all(|object| (0..4).any(|page| objects[page * each] == *object)));
                // And pages still come and go.
                for (i, &object) in objects.iter().enumerate() {
                    if i % each != 0 || again.contains(&object) {
                        // SAFETY: each object is given back once.
                        unsafe { cache.put(object) };
                    }
                }
            }
        }
    }

    /// The last one freed, the first one, one in the middle: the former check read the whole list to know.
    #[test]
    fn a_free_object_is_known_wherever_it_is() {
        let mut memory = pages(1);
        let cache = SlubCache::new(SizeClassInfo::new(8, 8));
        let objects = full(&cache, &mut memory);
        assert_eq!(objects.len(), 496);
        let header = memory[0].0.as_ptr() as *const SlubHeader;
        // SAFETY: the page is alive, and only this test uses it.
        let is_free = |i: usize| unsafe { cache.is_free(header, objects[i].as_ptr()) };
        for i in 0..objects.len() - 1 {
            assert!(!is_free(i));
            // SAFETY: each object is given back once.
            unsafe { cache.put(objects[i]) };
            assert!(is_free(i) && is_free(0) && is_free(i / 2) && !is_free(495));
        }
    }

    #[test]
    #[should_panic(expected = "double free")]
    fn a_second_free_is_refused() {
        let mut memory = pages(1);
        let cache = SlubCache::new(SizeClassInfo::new(64, 64));
        let objects = full(&cache, &mut memory);
        for object in [objects[3], objects[9], objects[3]] {
            // SAFETY: the third one is the mistake that has to be seen. The page is still there.
            unsafe { cache.put(object) };
        }
    }

    #[test]
    #[should_panic(expected = "outside cache object layout")]
    fn a_late_free_in_a_page_that_is_gone_is_refused() {
        let mut memory = pages(KEPT_EMPTY + 1);
        let cache = SlubCache::new(SizeClassInfo::new(2048, 64));
        let objects = full(&cache, &mut memory);
        for &object in &objects {
            // SAFETY: each object is given back once.
            unsafe { cache.put(object) };
        }
        // SAFETY: the page is still there in this test. This is the mistake that has to be seen.
        unsafe { cache.put(objects[objects.len() - 1]) };
    }
}
