//! panic.rs — Panic handler for the Exo-OS bootloader.
//!
//! Context: Exo-boot is a `no_std` binary. A panic in the bootloader is
//! always fatal: there is no operating system to recover.
//!
//! Behavior:
//!   UEFI  → Prints the message via ConOut (EFI Simple Text Output Protocol),
//!           then calls EFI RuntimeServices::ResetSystem(EfiResetShutdown).
//!   BIOS  → Writes to VGA 80×25, then loops on HLT.
//!
//! ABSOLUTE RULE (DOC10/BOOT-06):
//!   After ExitBootServices, EFI boot services are no longer available.
//!   The handler then uses the GOP framebuffer directly to display
//!   the error, without calling boot services.

#[cfg(not(feature = "uefi-boot"))]
use core::panic::PanicInfo;
#[cfg(not(feature = "uefi-boot"))]
use core::sync::atomic::{AtomicBool, Ordering};

/// Lock to prevent panic recursion (double-panic → immediate halt).
#[cfg(not(feature = "uefi-boot"))]
static PANICKING: AtomicBool = AtomicBool::new(false);

/// Metric: panic count since boot (for diagnostic logs).
#[cfg(not(feature = "uefi-boot"))]
static PANIC_COUNT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

// ─── Panic handler entry point ────────────────────────────────────────────────

// In UEFI mode, uefi_services provides its own #[panic_handler].
// We only define ours for the BIOS path (no_std without uefi_services).
#[cfg(not(feature = "uefi-boot"))]
#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    // ── Recursion guard ────────────────────────────────────────────────────────
    if PANICKING.swap(true, Ordering::SeqCst) {
        // Double-panic: immediate halt without attempting to display anything.
        halt_forever();
    }
    PANIC_COUNT.fetch_add(1, Ordering::Relaxed);

    // ── VGA 80×25 display (legacy BIOS) ────────────────────────────────────────
    // SAFETY: single-core pre-kernel BIOS bootloader — no locks held, valid MMIO.
    unsafe {
        try_display_panic_bios(info);
    }

    halt_forever()
}

// ─── BIOS display ────────────────────────────────────────────────────────────

/// Displays the panic via VGA 80×25 in text mode (legacy BIOS).
///
/// `PanicInfo` implements `Display` (message + location), so a single
/// `write!` suffices — no need to extract `message()`/`location()` separately
/// (the `message()` API no longer returns `core::fmt::Arguments`).
///
/// # Safety
/// Direct access to the VGA text framebuffer (0xB8000) — Ring 0, single-core.
#[cfg(not(feature = "uefi-boot"))]
unsafe fn try_display_panic_bios(info: &PanicInfo<'_>) {
    use crate::bios::vga::{Color, VgaWriter};
    use core::fmt::Write as _;
    let mut vga = VgaWriter::new_at_row(0, Color::LightRed, Color::Black);
    panic_format_header(&mut vga);
    let _ = write!(vga, "[EXOBOOT PANIC] {}", info);
    panic_format_footer(&mut vga);
}

// ─── Formatting helpers ──────────────────────────────────────────────────────

#[cfg(not(feature = "uefi-boot"))]
fn panic_format_header(w: &mut impl core::fmt::Write) {
    let _ = w.write_str(
        "══════════════════════════════════════════════════\n\
         ██  EXO-BOOT PANIC — SYSTÈME HALTÉ               ██\n\
         ══════════════════════════════════════════════════\n",
    );
}

#[cfg(not(feature = "uefi-boot"))]
fn panic_format_footer(w: &mut impl core::fmt::Write) {
    let _ = w.write_str(
        "\nVeuillez redémarrer le système.\n\
         ══════════════════════════════════════════════════\n",
    );
}

// ─── Permanent halt ──────────────────────────────────────────────────────────

/// Permanently halts the CPU. Never returns.
///
/// On x86_64: disables interrupts (`cli`) then loops on `hlt`.
/// The loop is necessary because NMIs (Non-Maskable Interrupts) can
/// wake the CPU from `hlt` even with interrupts masked.
#[cfg(not(feature = "uefi-boot"))]
#[inline(never)]
#[cold]
fn halt_forever() -> ! {
    loop {
        unsafe {
            core::arch::asm!("cli; hlt", options(nomem, nostack));
        }
    }
}
