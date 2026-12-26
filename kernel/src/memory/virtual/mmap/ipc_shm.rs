//! IPC SHM provider callback injection and `map_shm_into_process`.

use core::sync::atomic::{AtomicPtr, Ordering};

/// Errors specific to SHM mapping in an address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShmMapError {
    NoAddressSpace,
    OutOfVirtualMemory,
    AllocFailed,
    InvalidRegion,
    PermissionDenied,
}

/// Minimal SHM region metadata provided by the IPC layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShmRegionInfo {
    pub n_pages: usize,
    pub size_bytes: usize,
}

pub type ShmRegionInfoFn =
    fn(desc_idx: usize, writable: bool) -> Result<ShmRegionInfo, ShmMapError>;
pub type ShmPagePhysFn = fn(desc_idx: usize, page_idx: usize) -> Option<u64>;
pub type ShmReleaseRegionFn = fn(desc_idx: usize);
pub type ShmRegisterMappingFn = fn(
    desc_idx: usize,
    pid: u32,
    virt_base: u64,
    writable: bool,
    n_pages: usize,
) -> Result<usize, ShmMapError>;

/// IPC callbacks necessary to map an SHM region without importing IPC into `memory/`.
#[derive(Clone, Copy)]
pub struct ShmProviderFns {
    pub region_info: ShmRegionInfoFn,
    pub page_phys: ShmPagePhysFn,
    pub release_region: ShmReleaseRegionFn,
    pub register_mapping: ShmRegisterMappingFn,
}

static SHM_REGION_INFO_FN: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
static SHM_PAGE_PHYS_FN: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
static SHM_RELEASE_REGION_FN: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
static SHM_REGISTER_MAPPING_FN: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

pub fn register_shm_provider(provider: ShmProviderFns) {
    SHM_REGION_INFO_FN.store(provider.region_info as *mut (), Ordering::Release);
    SHM_PAGE_PHYS_FN.store(provider.page_phys as *mut (), Ordering::Release);
    SHM_RELEASE_REGION_FN.store(provider.release_region as *mut (), Ordering::Release);
    SHM_REGISTER_MAPPING_FN.store(provider.register_mapping as *mut (), Ordering::Release);
}
