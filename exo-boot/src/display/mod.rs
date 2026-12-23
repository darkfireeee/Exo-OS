//! mod.rs — Display module: GOP framebuffer + BIOS VGA display.
//!
//! This module unifies graphics access during boot:
//!   - UEFI path: `init_uefi_framebuffer()` → GOP → `Framebuffer`
//!   - BIOS path: VGA 80×25 text mode via `crate::bios::vga`
//!
//! After `init_uefi_framebuffer()`, messages are sent to:
//!   1. The GOP framebuffer (via `BootWriter`)
//!   2. UEFI ConOut if still active (before ExitBootServices)
//!
//! RULE: This module does not allocate on the heap.

pub mod framebuffer;
pub mod font;

pub use framebuffer::{
    Framebuffer, FramebufferFormat, BootWriter, PanicWriter,
    init_global_framebuffer, try_get_framebuffer, enable_serial,
    draw_progress_bar, draw_boot_logo,
};

use crate::kernel_loader::handoff::FramebufferInfo;

// ─── UEFI init ───────────────────────────────────────────────────────────────

/// Returns the `FramebufferInfo` for inclusion in BootInfo.
/// Must be called after `init_uefi_framebuffer()`.
pub fn get_boot_info_framebuffer() -> FramebufferInfo {
    match try_get_framebuffer() {
        Some(fb) => fb.to_info(),
        None     => FramebufferInfo::absent(),
    }
}

/// Builds a `Framebuffer` from GOP data previously collected
/// by `crate::uefi::protocols::graphics` and registers it globally.
///
/// To be called from `efi_main()` after `init_gop()`.
pub fn init_display_from_gop(
    phys_addr: u64,
    width:     u32,
    height:    u32,
    stride:    u32,
    format:    FramebufferFormat,
    size:      u64,
) {
    let fb = Framebuffer { phys_addr, width, height, stride, format, size_bytes: size };
    fb.clear();
    draw_boot_logo(&fb);
    init_global_framebuffer(&fb);
}

// ─── Display macros ──────────────────────────────────────────────────────────

/// Displays a boot message on the framebuffer + UEFI ConOut if active.
///
/// Usage: `boot_print!("Loading kernel: {}", path);`
#[macro_export]
macro_rules! boot_print {
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        // GOP framebuffer (always, if available)
        let _ = write!($crate::display::BootWriter, $($arg)*);
        // uefi-services logger (ConOut) — active before ExitBootServices
        #[cfg(feature = "uefi-boot")]
        {
            // uefi_services already redirects via logger — no-op here
            let _ = format_args!($($arg)*);
        }
    }};
}

/// Displays a boot message with a newline.
#[macro_export]
macro_rules! boot_println {
    () => { $crate::boot_print!("\n") };
    ($($arg:tt)*) => { $crate::boot_print!("{}\n", format_args!($($arg)*)) };
}

/// Displays a progress message with a bar.
pub fn update_progress(step: u8, total: u8, msg: &str) {
    use core::fmt::Write;
    let pct = if total > 0 { (step as u32 * 100 / total as u32) as u8 } else { 0 };

    // Message
    let _ = write!(BootWriter, "[{:3}%] {}\n", pct, msg);

    // Progress bar
    if let Some(fb) = try_get_framebuffer() {
        draw_progress_bar(&fb, pct);
    }
}
