// kernel/src/memory/physical/allocator/slab.rs
//
// Slab allocator — fixed-size small object allocations.
// Inspired by Bonwick's slab allocator (1994) but adapted for no_std.
// Layer 0 — no external dependencies except `spin`.

use core::mem;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

use crate::memory::core::constants::{SLAB_MAX_OBJ_SIZE, SLAB_MIN_OBJ_SIZE};
use crate::memory::core::{AllocError, AllocFlags, Frame, PhysAddr, PAGE_SIZE};

// ─────────────────────────────────────────────────────────────────────────────
// SLAB SIZE CLASSES
// ─────────────────────────────────────────────────────────────────────────────

/// Size classes supported by the slab allocator.
/// Each class manages fixed-size objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeClassInfo {
    pub size: usize,          // Object size in bytes
    pub alignment: usize,     // Required alignment
    pub objs_per_slab: usize, // Number of objects per slab page
    pub color_range: usize,   // Number of cache colors
}

impl SizeClassInfo {
    pub const fn new(size: usize, alignment: usize) -> Self {
        let usable = PAGE_SIZE - mem::size_of::<SlabHeader>();
        let objs = usable / size;
        let waste = usable - objs * size;
        SizeClassInfo {
            size,
            alignment,
            objs_per_slab: objs,
            color_range: waste,
        }
    }
}

/// Standard size classes (8 B -> 2 KiB).
pub const SIZE_CLASSES: &[SizeClassInfo] = &[
    SizeClassInfo::new(8, 8),
    SizeClassInfo::new(16, 16),
    SizeClassInfo::new(32, 16),
    SizeClassInfo::new(64, 64),
    SizeClassInfo::new(128, 64),
    SizeClassInfo::new(256, 64),
    SizeClassInfo::new(512, 64),
    SizeClassInfo::new(1024, 64),
    SizeClassInfo::new(2048, 64),
];

pub const N_SIZE_CLASSES: usize = 9;

/// Returns size class index for `size` bytes,
/// or `None` if `size` exceeds 2 KiB.
#[inline]
pub const fn size_class_for(size: usize) -> Option<usize> {
    if size > SLAB_MAX_OBJ_SIZE {
        return None;
    }
    let size = if size < SLAB_MIN_OBJ_SIZE { SLAB_MIN_OBJ_SIZE } else { size };
    Some((size.next_power_of_two().trailing_zeros() - SLAB_MIN_OBJ_SIZE.trailing_zeros()) as usize)
}

const _: () = {
    let mut i = 0;
    while i < N_SIZE_CLASSES {
        assert!(SIZE_CLASSES[i].size == SLAB_MIN_OBJ_SIZE << i, "each size is twice the one before");
        i += 1;
    }
    assert!(SIZE_CLASSES.len() == N_SIZE_CLASSES && SIZE_CLASSES[N_SIZE_CLASSES - 1].size == SLAB_MAX_OBJ_SIZE);
};

/// Allocates a backing page for slab/slub.
///
/// Uses buddy as soon as it is ready to avoid double physical
/// allocations between vmalloc and slab/slub caches. Bootstrap bitmap
/// only serves as fallback prior to buddy initialization.
pub(crate) fn alloc_slab_backing_page() -> Result<PhysAddr, AllocError> {
    match crate::memory::physical::allocator::buddy::alloc_page(AllocFlags::NONE) {
        Ok(frame) => Ok(frame.start_address()),
        Err(AllocError::NotInitialized) => {
            let frame = crate::memory::physical::allocator::bitmap::BOOTSTRAP_BITMAP
                .alloc_frame(AllocFlags::NONE)?;
            Ok(frame.start_address())
        }
        Err(e) => Err(e),
    }
}

/// Gives back a page of [`alloc_slab_backing_page`], that nothing uses any more.
pub(crate) fn free_slab_backing_page(page: PhysAddr) -> Result<(), AllocError> {
    crate::memory::physical::allocator::buddy::free_page(Frame::from_phys_addr(page))
}

// ─────────────────────────────────────────────────────────────────────────────
// SLAB HEADER (stored at the beginning of each slab page)
// ─────────────────────────────────────────────────────────────────────────────

/// Slab header — occupies the beginning of the slab physical page.
/// Following this header, objects are laid out sequentially.
///
/// The freelist is an intrusive linked list: each free object
/// contains a `*mut u8` pointing to the next in its first bytes.
#[repr(C, align(64))]
struct SlabHeader {
    /// First free address in freelist.
    freelist: *mut u8,
    /// Number of active (allocated) objects.
    inuse: u32,
    /// Total number of objects in this slab.
    total: u32,
    /// Link to next slab in partial/full list.
    next: *mut SlabHeader,
    /// Link to previous slab.
    prev: *mut SlabHeader,
    /// Size class index of this slab.
    class_idx: u8,
    /// Cache color (offset in bytes to improve distribution).
    color_offset: u8,
    _pad: [u8; 2],
    magic: u32,
}

/// Header size — kept under PAGE_SIZE.
const _: () = assert!(mem::size_of::<SlabHeader>() <= 64);

// ─────────────────────────────────────────────────────────────────────────────
// SLAB CACHE
// ─────────────────────────────────────────────────────────────────────────────

/// Slab cache statistics — on their own cache line.
/// FIX-SLABCACHE-01: #[repr(C, align(64))] avoids false sharing with `inner`.
#[repr(C, align(64))]
pub struct SlabCacheStats {
    pub allocs: AtomicU64,
    pub frees: AtomicU64,
    pub slabs_created: AtomicU64,
    pub slabs_freed: AtomicU64,
    pub current_inuse: AtomicUsize,
    pub cache_full: AtomicU64,
}

impl Default for SlabCacheStats {
    fn default() -> Self {
        Self::new()
    }
}

impl SlabCacheStats {
    pub const fn new() -> Self {
        SlabCacheStats {
            allocs: AtomicU64::new(0),
            frees: AtomicU64::new(0),
            slabs_created: AtomicU64::new(0),
            slabs_freed: AtomicU64::new(0),
            current_inuse: AtomicUsize::new(0),
            cache_full: AtomicU64::new(0),
        }
    }
}

/// Newtype forcing its content onto a cache line boundary (64 bytes).
/// FIX-SLABCACHE-01: separates `inner` and `stats` onto distinct lines.
#[repr(C, align(64))]
struct CacheLineAligned<T>(T);

/// Slab cache for a fixed size class.
///
/// Maintains three slab lists:
/// - `partial`: slabs with both free and occupied objects
/// - `full`   : fully occupied slabs
/// - `free`   : completely free slabs (ready to be returned to buddy)
///
/// FIX-SLABCACHE-01: #[repr(C, align(64))] + _cache_line_separator ensure
/// that `inner` (contended mutex) and `stats` (atomics read from other CPUs)
/// are on distinct cache lines -> no SMP false sharing.
#[repr(C, align(64))]
pub struct SlabCache {
    info: SizeClassInfo,
    inner: Mutex<SlabCacheInner>,
    /// Separator: forces `stats` onto a dedicated cache line.
    _cache_line_separator: CacheLineAligned<()>,
    pub stats: SlabCacheStats,
    enabled: AtomicBool,
}

struct SlabCacheInner {
    partial_list: *mut SlabHeader,
    full_list: *mut SlabHeader,
    free_list: *mut SlabHeader,
    partial_count: usize,
    full_count: usize,
    free_count: usize,
    color_next: usize, // Current color for next slab
                       // Note: no more vmalloc_ptr — virtual address derived from phys via physmap
}

// SAFETY: SlabCache is protected by its internal Mutex.
unsafe impl Sync for SlabCache {}
unsafe impl Send for SlabCache {}

impl SlabCache {
    pub const fn new(info: SizeClassInfo) -> Self {
        SlabCache {
            info,
            inner: Mutex::new(SlabCacheInner {
                partial_list: core::ptr::null_mut(),
                full_list: core::ptr::null_mut(),
                free_list: core::ptr::null_mut(),
                partial_count: 0,
                full_count: 0,
                free_count: 0,
                color_next: 0,
            }),
            _cache_line_separator: CacheLineAligned(()),
            stats: SlabCacheStats::new(),
            enabled: AtomicBool::new(false),
        }
    }

    pub fn enable(&self) {
        self.enabled.store(true, Ordering::Release);
    }

}

// ─────────────────────────────────────────────────────────────────────────────
// PAGE PROVIDER FOR SLAB (dependency inversion)
// ─────────────────────────────────────────────────────────────────────────────

/// Trait allowing slab to obtain physical pages without depending
/// directly on buddy (avoids circularity).
pub trait SlabPageProvider: Sync {
}

/// Default implementation based on late-bound static pointer.
/// Stores both parts of a fat pointer (data + vtable) separately.
pub struct DefaultProvider {
    data: AtomicUsize,
    vtable: AtomicUsize,
}

impl SlabPageProvider for DefaultProvider {
}

pub static SLAB_PAGE_PROVIDER: DefaultProvider = DefaultProvider {
    data: AtomicUsize::new(0),
    vtable: AtomicUsize::new(0),
};

/// Registers page provider used by slab.
/// Must be called before any call to `alloc()`.
///
/// # Safety
/// `provider` must be a valid static reference for the entire
/// kernel lifetime.
pub unsafe fn register_slab_page_provider(provider: *const dyn SlabPageProvider) {
    let (data, vtable): (usize, usize) = core::mem::transmute(provider);
    SLAB_PAGE_PROVIDER.data.store(data, Ordering::SeqCst);
    SLAB_PAGE_PROVIDER.vtable.store(vtable, Ordering::SeqCst);
}

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL CACHE TABLE
// ─────────────────────────────────────────────────────────────────────────────

macro_rules! slab_caches_init {
    ($($idx:expr => $size:expr, $align:expr),*) => {
        [$(
            SlabCache::new(SizeClassInfo::new($size, $align)),
        )*]
    }
}

/// Slab cache table, one per size class.
pub static SLAB_CACHES: [SlabCache; N_SIZE_CLASSES] = slab_caches_init! {
    0 =>    8,  8,
    1 =>   16, 16,
    2 =>   32, 16,
    3 =>   64, 64,
    4 =>  128, 64,
    5 =>  256, 64,
    6 =>  512, 64,
    7 => 1024, 64,
    8 => 2048, 64
};

/// Initializes all slab caches.
/// Must be called AFTER `register_slab_page_provider`.
pub fn init_all() {
    for cache in &SLAB_CACHES {
        cache.enable();
    }
}
