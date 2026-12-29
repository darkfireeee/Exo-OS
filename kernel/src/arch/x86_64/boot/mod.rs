//! # arch/x86_64/boot — Boot Initialization
//!
//! Handles kernel boot from bootloader (Multiboot2 or UEFI)
//! and the transition to main kernel initialization.
//!
//! ## BSP Sequence
//! 0. `high_half`: give the kernel its random place, and its page tables
//! 1. `early_init`: configure temporary GDT, IDT, TSS, APIC TSC
//! 2. `multiboot2::parse` or `uefi::parse`: read memory map and bootloader tags
//! 3. `acpi::init`: locate MADT, HPET, FADT
//! 4. `smp::boot_aps`: boot APs
//! 5. Call `kernel_main()`

pub mod change_over;
pub mod early_init;
pub mod high_half;
pub mod memory_map;
// PATCH-P2-BOOT: multiboot2 module is DEPRECATED (Strata vision: UEFI-only).
// Kept for QEMU/dev compatibility. Active by default (default feature).
// Production UEFI-only: cargo build --no-default-features
// DEPRECATED - will be removed when Phase 8 (exo-boot UEFI GPT) is complete.
#[cfg_attr(not(feature = "multiboot2_compat"), allow(dead_code, unused_imports))]
pub mod multiboot2;
#[cfg(all(target_os = "none", not(test)))]
pub mod multiboot2_trampoline;
pub mod trampoline_asm;

// PATCH-P2-BOOT: exports multiboot2 gates.
// DEPRECATED - active by default (default feature). Disable: --no-default-features
