//! exit.rs — ExitBootServices — UEFI point of no return.
//!
//! RULE BOOT-06 (DOC10):
//!   "ExitBootServices = point of no return.
//!    No access to UEFI Boot Services after this point."
//!
//! After ExitBootServices:
//!   - No more UEFI pool allocator → no Box, Vec, etc.
//!   - No more UEFI timer
//!   - ConOut may stop working (firmware-dependent)
//!   - Runtime Services remain available (SetVirtualAddressMap, etc.)
//!     but exo-boot DOES NOT use Runtime Services directly.
//!     Only kernel arch/acpi/ uses them for SetVirtualAddressMap.
//!
//! This constraint is tracked via BOOT_SERVICES_ACTIVE (AtomicBool).

use core::sync::atomic::{AtomicBool, Ordering};

/// Global flag indicating whether UEFI Boot Services are still active.
///
/// `true`  = before ExitBootServices (normal boot)
/// `false` = after  ExitBootServices (no Boot Services usable)
///
/// Used by:
///   - The panic handler to decide which display output path to use
///   - Assertions in Boot Services wrappers
static BOOT_SERVICES_ACTIVE: AtomicBool = AtomicBool::new(true);

/// Returns `true` if Boot Services are still active.
///
/// Thread-safe (Relaxed suffices: single-transition flag read).
#[inline]
pub fn boot_services_active() -> bool {
    BOOT_SERVICES_ACTIVE.load(Ordering::Acquire)
}

/// Marks Boot Services as inactive.
///
/// Called IMMEDIATELY after `system_table.exit_boot_services()` in main.rs.
/// This function may only be called once.
///
/// After this call:
///   - `boot_services_active()` returns `false`
///   - Any call to Boot Services → undefined behavior (UEFI spec §7.4.6)
#[inline]
pub fn mark_boot_services_exited() {
    let prev = BOOT_SERVICES_ACTIVE.swap(false, Ordering::Release);
    debug_assert!(
        prev,
        "mark_boot_services_exited() appelé deux fois — double ExitBootServices interdit"
    );
}

/// Verifies that Boot Services are active, with a context message.
///
/// Used in Boot Services wrappers to detect invalid usage after
/// ExitBootServices.
///
/// # Panics
/// Panics if Boot Services are no longer active.
#[inline]
pub fn assert_boot_services_active(context: &'static str) {
    if !boot_services_active() {
        panic!(
            "Boot Service appelé après ExitBootServices : {} (RÈGLE BOOT-06)",
            context
        );
    }
}

/// Post-ExitBootServices state summary for diagnostic logs.
#[derive(Debug, Clone, Copy)]
pub struct ExitBootServicesReport {
    /// Total number of Memory Descriptors retrieved before exit.
    pub memory_descriptors_count: usize,
    /// Total free RAM size provided to the kernel (in bytes).
    pub total_free_ram_bytes: u64,
    /// ACPI RSDP address detected before exit.
    pub acpi_rsdp: Option<u64>,
    /// Physical address where the kernel was loaded.
    pub kernel_physical_base: u64,
}

impl ExitBootServicesReport {
    /// Displays the report via the framebuffer (the only mechanism available post-exit).
    pub fn log_to_framebuffer(&self, _fb: &crate::display::framebuffer::Framebuffer) {
        let mut writer = crate::display::framebuffer::BootWriter;
        let _ = core::fmt::write(
            &mut writer,
            format_args!(
                "[ExitBootServices OK]\n\
                 Memory descriptors : {}\n\
                 RAM libre          : {} MB\n\
                 ACPI RSDP          : {:#018x?}\n\
                 Kernel base        : {:#016x}\n",
                self.memory_descriptors_count,
                self.total_free_ram_bytes / (1024 * 1024),
                self.acpi_rsdp,
                self.kernel_physical_base,
            ),
        );
    }
}
