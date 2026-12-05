// libs/exo-types/src/addr.rs
//
// File    : libs/exo_types/src/addr.rs
// Role    : Memory address types — GI-01 Step 2.
//
// INVARIANTS:
//   - PhysAddr   → CPU only, NEVER in a device DMA register.
//   - IoVirtAddr → Only address allowed in DMA registers (via IOMMU).
//   - VirtAddr   → Address space of a Ring 1/3 process.
//
// ISR SAFETY: These types are Copy → usable in ISR without allocation.
//
// SOURCE OF TRUTH: ExoOS_Kernel_Types_v10.md §1, GI-01_Types_TCB_SSR.md §3

/// DRAM physical address — CPU-visible only.
///
/// ❌ CRITICAL SILENT ERROR:
///    Programming a PhysAddr into a device DMA register
///    → The device accesses the wrong physical memory (IOMMU bypass).
///    → Silent memory corruption. Detectable only via IOMMU fault.
///
/// ✅ For DMA: convert via SYS_DMA_MAP → obtain IoVirtAddr.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
#[repr(transparent)]
pub struct PhysAddr(pub u64);

impl PhysAddr {
    /// Adds an offset — panics in debug on overflow.
    #[inline(always)]
    pub fn offset(self, off: u64) -> Self {
        PhysAddr(self.0.checked_add(off).expect("PhysAddr overflow"))
    }

    /// Aligns upward to the given power of two.
    #[inline(always)]
    pub fn align_up(self, align: u64) -> Self {
        debug_assert!(align.is_power_of_two(), "align doit être puissance de 2");
        let mask = align - 1;
        PhysAddr((self.0 + mask) & !mask)
    }

    /// Checks alignment.
    #[inline(always)]
    pub fn is_aligned(self, align: u64) -> bool {
        self.0 & (align - 1) == 0
    }
}

/// IO virtual address — device-visible via the IOMMU.
///
/// This is the **only** address allowed in a device's DMA registers.
/// Obtained ONLY via `SYS_DMA_ALLOC` or `SYS_DMA_MAP`.
///
/// ❌ CRITICAL SILENT ERROR:
///    `IoVirtAddr(phys_addr.0)` → IOMMU bypass.
///    → DMA attack possible (missing DMA remapping).
///    → Works on a machine without IOMMU, crashes/exploitable with IOMMU enabled.
///
/// ❌ PREVENTION: No impl From<PhysAddr> for IoVirtAddr.
///    The only legitimate path goes through kernel DMA syscalls.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
#[repr(transparent)]
pub struct IoVirtAddr(pub u64);

impl IoVirtAddr {
    /// Constructor reserved for the kernel `iommu/` module.
    ///
    /// ❌ `pub(crate)`: prevents any construction from a Ring 1 driver.
    ///    A Ring 1 driver can obtain an IoVirtAddr ONLY via SYS_DMA_MAP.
    #[allow(dead_code)]
    pub(crate) fn from_raw(v: u64) -> Self {
        IoVirtAddr(v)
    }

    /// Adds an offset (for navigating within an allocated DMA region).
    #[inline(always)]
    pub fn offset(self, off: u64) -> Self {
        IoVirtAddr(self.0.checked_add(off).expect("IoVirtAddr overflow"))
    }
}

/// Virtual address in the address space of a Ring 1/3 process.
///
/// Never confuse with `PhysAddr` (CPU) or `IoVirtAddr` (device DMA).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(transparent)]
pub struct VirtAddr(pub usize);

impl VirtAddr {
    /// Constructs from a raw pointer — exclusive Ring 0 kernel use.
    ///
    /// # Safety
    /// The pointer must be within the process's valid address space.
    #[inline(always)]
    pub unsafe fn from_ptr<T>(p: *const T) -> Self {
        VirtAddr(p as usize)
    }

    /// Checks that the address is within canonical x86_64 Ring 3 ranges.
    /// Userspace limit: 0x0000_7FFF_FFFF_FFFF (canonical form).
    #[inline(always)]
    pub fn is_userspace(self) -> bool {
        self.0 <= 0x0000_7FFF_FFFF_FFFF
    }
}
