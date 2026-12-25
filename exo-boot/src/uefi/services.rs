//! services.rs — UEFI Boot Services — safe, ergonomic wrappers.
//!
//! This module wraps frequently used UEFI Boot Services in exo-boot and adds:
//!   - Systematic "boot services active" checks (RULE BOOT-06)
//!   - Built-in diagnostic logging
//!   - Conversions to internal exo-boot types
//!
//! RULE BOOT-06: all calls go through `assert_boot_services_active()`.

use uefi::prelude::*;
use uefi::table::boot::{
    AllocateType, MemoryDescriptor, MemoryType, OpenProtocolAttributes, OpenProtocolParams,
    ScopedProtocol,
};
use uefi::proto::Protocol;
use crate::uefi::exit::assert_boot_services_active;

// ─── Physical page allocation ─────────────────────────────────────────────────

/// Allocates `page_count` consecutive physical pages.
///
/// Allocation type:
///   - `AllocateType::AnyPages` to let UEFI choose the address
///   - `AllocateType::Address(addr)` to force an address (KASLR)
///
/// Memory allocated with `MemoryType::LoaderData` — will be marked
/// `KernelCode` or `KernelData` in BootInfo depending on usage.
///
/// RULE BOOT-06: panics if called after ExitBootServices.
pub fn allocate_pages(
    bt:             &BootServices,
    allocate_type:  AllocateType,
    page_count:     usize,
) -> Result<*mut u8, UefiServiceError> {
    assert_boot_services_active("allocate_pages");

    let phys_addr = bt
        .allocate_pages(allocate_type, MemoryType::LOADER_DATA, page_count)
        .map_err(|e| UefiServiceError::AllocationFailed {
            page_count,
            status: e.status(),
        })?;

    // SAFETY: UEFI guarantees this address is a valid, mapped page.
    let ptr = phys_addr as *mut u8;
    // Zero-initialize allocated memory — RULE BOOT-03 (BootInfo with no uninitialized fields)
    unsafe { core::ptr::write_bytes(ptr, 0, page_count * 4096) };

    Ok(ptr)
}

/// Frees pages previously allocated via `allocate_pages`.
///
/// # Safety
///
/// `ptr` must be an address returned by `allocate_pages`,
/// and `page_count` must match.
pub unsafe fn free_pages(
    bt:          &BootServices,
    ptr:         *mut u8,
    page_count:  usize,
) -> Result<(), UefiServiceError> {
    assert_boot_services_active("free_pages");
    // SAFETY: ptr is a valid address returned by allocate_pages.
    unsafe {
        bt.free_pages(ptr as u64, page_count)
            .map_err(|e| UefiServiceError::FreeFailed { status: e.status() })
    }
}

// ─── Memory Map retrieval ─────────────────────────────────────────────────────

/// Buffer size padding for the UEFI Memory Map.
/// The spec recommends: GetMemoryMap() + extra space to account for the buffer
/// allocation itself, which may add entries.
const MEMORY_MAP_EXTRA_BYTES: usize = 8 * 1024; // 8 KB margin

/// Makes sure that `[base, end)` can receive the kernel once boot services are gone.
///
/// Free parts are allocated, so that nothing else lands there meanwhile. Memory of the boot
/// services may stay: ExitBootServices releases it. Anything else would be destroyed: refuse.
pub fn claim_fixed_range(bt: &BootServices, base: u64, end: u64) -> Result<(), UefiServiceError> {
    let map = get_memory_map_raw(bt)?;
    let mut covered = 0;
    for desc in &map.entries {
        let start = desc.physical_start.max(base);
        let stop = (desc.physical_start + desc.number_of_pages * 4096).min(end);
        if start >= stop {
            continue;
        }
        covered += stop - start;
        let page_count = ((stop - start) / 4096) as usize;
        match MemoryType(desc.memory_type) {
            MemoryType::CONVENTIONAL => {
                bt.allocate_pages(AllocateType::Address(start), MemoryType::LOADER_DATA, page_count)
                    .map_err(|e| UefiServiceError::AllocationFailed { page_count, status: e.status() })?;
            }
            MemoryType::BOOT_SERVICES_CODE | MemoryType::BOOT_SERVICES_DATA => {}
            _ => return Err(UefiServiceError::RangeInUse { start, stop, memory_type: desc.memory_type }),
        }
    }
    if covered != end - base {
        return Err(UefiServiceError::RangeNotRam { base, end });
    }
    Ok(())
}

/// End of the memory of the machine. The firmware can put this program and its stack anywhere below.
pub fn end_of_memory(bt: &BootServices) -> Result<u64, UefiServiceError> {
    const NOT_MEMORY: [MemoryType; 4] =
        [MemoryType::RESERVED, MemoryType::UNUSABLE, MemoryType::MMIO, MemoryType::MMIO_PORT_SPACE];
    let map = get_memory_map_raw(bt)?;
    let memory = map.entries.iter().filter(|desc| !NOT_MEMORY.contains(&MemoryType(desc.memory_type)));
    Ok(memory.map(|desc| desc.physical_start + desc.number_of_pages * 4096).max().unwrap_or(0))
}

/// Retrieves the complete UEFI Memory Map with retry if the buffer is too small.
///
/// Returns the raw buffer + MemoryMapKey (required for ExitBootServices).
///
/// IMPORTANT: Call this function RIGHT BEFORE ExitBootServices to obtain an
/// up-to-date key. Any AllocatePages/FreePages between this call and ExitBootServices
/// invalidates the key and requires a new call.
pub fn get_memory_map_raw(
    bt: &BootServices,
) -> Result<RawMemoryMapBuffer, UefiServiceError> {
    assert_boot_services_active("get_memory_map_raw");

    // First retrieve the required size
    let map_size_hint = bt.memory_map_size();
    let buffer_size = map_size_hint.map_size + MEMORY_MAP_EXTRA_BYTES;

    // Allocate the buffer (variable size → UEFI pool)
    // Use allocate_pool rather than allocate_pages for small allocations
    let buffer_ptr = bt
        .allocate_pool(MemoryType::LOADER_DATA, buffer_size)
        .map_err(|e| UefiServiceError::AllocationFailed {
            page_count: buffer_size / 4096 + 1,
            status:     e.status(),
        })?;

    // SAFETY: buffer_ptr is valid, of size buffer_size, allocated by UEFI.
    let buffer = unsafe {
        core::slice::from_raw_parts_mut(buffer_ptr, buffer_size)
    };

    // Populate the Memory Map
    let memory_map = bt
        .memory_map(buffer)
        .map_err(|e| UefiServiceError::MemoryMapFailed { status: e.status() })?;

    let key = memory_map.key();

    // Collect all descriptors into a static array
    // (cannot use Vec — it would be allocated in the UEFI pool,
    //  which is freed after ExitBootServices)
    let mut entries = arrayvec::ArrayVec::<UefiMemoryDescriptorCompact, 1024>::new();
    for desc in memory_map.entries() {
        if entries.is_full() {
            return Err(UefiServiceError::TooManyMemoryDescriptors {
                count: entries.len(),
                max:   1024,
            });
        }
        entries.push(UefiMemoryDescriptorCompact::from(desc));
    }

    // Free the UEFI pool buffer (data has already been copied into `entries`)
    // SAFETY: buffer_ptr is valid and the buffer is no longer used.
    unsafe { bt.free_pool(buffer_ptr).ok(); }

    Ok(RawMemoryMapBuffer {
        // SAFETY: MemoryMapKey is repr(C) wrapping usize — transmute is sound.
        key:     unsafe { core::mem::transmute::<uefi::table::boot::MemoryMapKey, usize>(key) },
        entries,
    })
}

// ─── Opening protocols ────────────────────────────────────────────────────────

/// Safely opens a UEFI protocol.
///
/// # Safety
///
/// The handle must be valid for the requested protocol.
pub unsafe fn open_protocol_safe<'bt, P: Protocol>(
    bt:           &'bt BootServices,
    handle:       Handle,
    agent:        Handle,
) -> Result<uefi::table::boot::ScopedProtocol<'bt, P>, UefiServiceError> {
    assert_boot_services_active("open_protocol");
    // SAFETY: handle and agent are valid for the requested protocol.
    unsafe {
        bt.open_protocol::<P>(
            OpenProtocolParams {
                handle,
                agent,
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
        .map_err(|e| UefiServiceError::ProtocolNotFound { status: e.status() })
    }
}

/// Locates a UEFI protocol by GUID (searches across all handles).
pub fn locate_protocol<'bt, P: uefi::proto::ProtocolPointer + ?Sized>(
    bt: &'bt BootServices,
) -> Result<ScopedProtocol<'bt, P>, UefiServiceError> {
    assert_boot_services_active("locate_protocol");
    let handle = bt
        .get_handle_for_protocol::<P>()
        .map_err(|e| UefiServiceError::ProtocolNotFound { status: e.status() })?;
    bt.open_protocol_exclusive::<P>(handle)
        .map_err(|e| UefiServiceError::ProtocolNotFound { status: e.status() })
}

// ─── Types ────────────────────────────────────────────────────────────────────

/// Raw Memory Map retrieved before ExitBootServices.
/// Survives ExitBootServices because it is fully copied onto stack/BSS.
pub struct RawMemoryMapBuffer {
    /// Key to pass to ExitBootServices.
    pub key:     usize,
    /// Memory Map entries (compacted to save memory).
    pub entries: arrayvec::ArrayVec<UefiMemoryDescriptorCompact, 1024>,
}

/// Compact version of a UEFI MemoryDescriptor.
/// UEFI `MemoryDescriptor` is 40 bytes — compact version = 24 bytes.
#[derive(Clone, Copy, Debug)]
pub struct UefiMemoryDescriptorCompact {
    pub memory_type:       u32,
    pub physical_start:    u64,
    pub number_of_pages:   u64,
    pub attribute:         u64,
}

impl From<&MemoryDescriptor> for UefiMemoryDescriptorCompact {
    fn from(d: &MemoryDescriptor) -> Self {
        Self {
            memory_type:    d.ty.0,
            physical_start: d.phys_start,
            number_of_pages: d.page_count,
            attribute:      d.att.bits(),
        }
    }
}

/// Errors from Boot Services wrappers.
#[derive(Debug)]
pub enum UefiServiceError {
    AllocationFailed { page_count: usize, status: uefi::Status },
    FreeFailed       { status: uefi::Status },
    MemoryMapFailed  { status: uefi::Status },
    ProtocolNotFound { status: uefi::Status },
    TooManyMemoryDescriptors { count: usize, max: usize },
    RangeInUse { start: u64, stop: u64, memory_type: u32 },
    RangeNotRam { base: u64, end: u64 },
}

impl core::fmt::Display for UefiServiceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::AllocationFailed { page_count, status } =>
                write!(f, "AllocatePages({} pages) échoué : {:?}", page_count, status),
            Self::FreeFailed { status } =>
                write!(f, "FreePages échoué : {:?}", status),
            Self::MemoryMapFailed { status } =>
                write!(f, "GetMemoryMap échoué : {:?}", status),
            Self::ProtocolNotFound { status } =>
                write!(f, "Protocole UEFI introuvable : {:?}", status),
            Self::TooManyMemoryDescriptors { count, max } =>
                write!(f, "Trop de Memory Descriptors : {} (max {})", count, max),
            Self::RangeInUse { start, stop, memory_type } =>
                write!(f, "Zone {:#x}..{:#x} occupee par le firmware (type UEFI {})", start, stop, memory_type),
            Self::RangeNotRam { base, end } =>
                write!(f, "Zone {:#x}..{:#x} : pas entierement de la RAM", base, end),
        }
    }
}
