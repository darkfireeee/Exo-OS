// ipc/shared_memory/mapping.rs — Mapping SHM regions into address spaces
//
// This module manages the association between an SHM region (ShmDescriptor) and a
// process virtual address space.
//
// In Exo-OS, the memory manager manages page tables. This module is an
// IPC layer that:
//   - Delegates the actual mapping to the memory manager (opaque interface)
//
// Mapping hooks (MapPageFn / UnmapPageFn) are connected at boot via
// `ipc::ipc_install_vmm_hooks()`. Without installed hooks, shm_map() fails in
// production; simulated virt=phys mode is restricted to the `dev_no_vmm` feature.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::scheduler::sync::spinlock::SpinLock;

// ---------------------------------------------------------------------------
// Memory manager hook (future interface)
// ---------------------------------------------------------------------------

/// Function pointer type to map a physical page into virtual memory.
/// To connect with memory::virtual::map_page() during integration.
///
/// Arguments: (phys_addr, virt_addr, flags, process_id)
/// Return:    0 = ok, non-zero = error
pub type MapPageFn = unsafe fn(phys: u64, virt: u64, flags: u32, pid: u32) -> i32;

/// Optional page mapping hook (None = simulated mapping)
static MAP_PAGE_HOOK: SpinLock<Option<MapPageFn>> = SpinLock::new(None);

/// Optional page unmapping hook
pub type UnmapPageFn = unsafe fn(virt: u64, pid: u32) -> i32;
static UNMAP_PAGE_HOOK: SpinLock<Option<UnmapPageFn>> = SpinLock::new(None);
static VMM_HOOKS_INSTALLED: AtomicBool = AtomicBool::new(false);

#[inline]
fn refresh_vmm_hooks_ready() {
    let ready = MAP_PAGE_HOOK.lock().is_some() && UNMAP_PAGE_HOOK.lock().is_some();
    VMM_HOOKS_INSTALLED.store(ready, Ordering::Release);
}

/// Registers the mapping hook provided by the memory manager.
pub fn register_map_hook(f: MapPageFn) {
    *MAP_PAGE_HOOK.lock() = Some(f);
    refresh_vmm_hooks_ready();
}

/// Registers the unmapping hook provided by the memory manager.
pub fn register_unmap_hook(f: UnmapPageFn) {
    *UNMAP_PAGE_HOOK.lock() = Some(f);
    refresh_vmm_hooks_ready();
}
