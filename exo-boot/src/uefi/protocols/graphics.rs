//! graphics.rs — GOP (Graphics Output Protocol) — UEFI framebuffer.
//!
//! GOP (GUID: 9042a9de-23dc-4a38-96fb-7aded080516a) provides direct access
//! to the screen's linear framebuffer, independent of BIOS/VGA video drivers.
//!
//! Exo-boot uses GOP to:
//!   - Display the logo and progress bar during boot
//!   - Pass FramebufferInfo to the kernel via BootInfo (used by kernel/tty)
//!
//! RULE BOOT-06: The physical framebuffer address is stored in BootInfo.
//! The kernel maps this framebuffer into its virtual address space at startup.
//! Unlike Boot Services, the physical framebuffer REMAINS VALID
//! after ExitBootServices.

use uefi::proto::console::gop::{GraphicsOutput, Mode, PixelFormat};
use uefi::prelude::*;
use crate::display::framebuffer::{Framebuffer, FramebufferFormat};

// ─── Main entry point ─────────────────────────────────────────────────────────

/// Initializes GOP and returns a usable `Framebuffer` structure.
///
/// Automatically selects the optimal resolution among available modes:
///   - Prefers 1920×1080 (1080p) if available
///   - Otherwise: maximum resolution ≤ 4K (avoids framebuffers > 64 MB)
///   - Otherwise: current mode unchanged
///
/// # Errors
/// - `GopError::ProtocolNotFound`: No GOP available on this system.
/// - `GopError::NoSuitableMode`  : GOP present but no usable mode found.
pub fn init_gop(bt: &BootServices) -> Result<Framebuffer, GopError> {
    crate::uefi::exit::assert_boot_services_active("GOP init");

    // Find the GOP handle, then open the protocol in exclusive mode.
    let gop_handle = bt
        .get_handle_for_protocol::<GraphicsOutput>()
        .map_err(|_| GopError::ProtocolNotFound)?;

    let mut gop_scoped = bt
        .open_protocol_exclusive::<GraphicsOutput>(gop_handle)
        .map_err(|_| GopError::ProtocolNotFound)?;

    let gop: &mut GraphicsOutput = &mut *gop_scoped;

    // ── Select optimal mode ───────────────────────────────────────────────────
    let selected_mode = select_optimal_mode(gop, bt)?;

    // ── Apply mode ────────────────────────────────────────────────────────────
    gop.set_mode(&selected_mode)
        .map_err(|e| GopError::SetModeFailed { status: e.status() })?;

    // ── Retrieve framebuffer information ──────────────────────────────────────
    let current_mode  = gop.current_mode_info();
    let (width, height) = current_mode.resolution();
    let stride_pixels   = current_mode.stride();
    let format          = pixel_format_to_exo(current_mode.pixel_format())?;

    let mut fb     = gop.frame_buffer();
    let fb_ptr     = fb.as_mut_ptr() as u64;
    let fb_size    = fb.size() as u64;

    let framebuffer = Framebuffer {
        phys_addr:  fb_ptr,
        width:      width as u32,
        height:     height as u32,
        stride:     stride_pixels as u32,
        format,
        size_bytes: fb_size,
    };

    Ok(framebuffer)
}

// ─── Optimal mode selection ───────────────────────────────────────────────────

/// Selects the optimal GOP mode according to preference criteria.
fn select_optimal_mode(gop: &mut GraphicsOutput, bt: &BootServices) -> Result<Mode, GopError> {
    let mut best_mode:     Option<Mode>  = None;
    let mut best_score:    i64           = -1;
    let mut mode_count                   = 0u32;

    for mode in gop.modes(bt) {
        mode_count += 1;
        let info = mode.info();
        let (w, h) = info.resolution();

        // Exclude modes with PixelFormat::BltOnly (no linear framebuffer)
        if info.pixel_format() == PixelFormat::BltOnly {
            continue;
        }

        // Exclude resolutions above 4K (framebuffer > 64 MB undesirable)
        if w > 3840 || h > 2160 {
            continue;
        }

        let score = score_mode(w as u32, h as u32);
        if score > best_score {
            best_score = score;
            best_mode  = Some(mode);
        }
    }

    if mode_count == 0 {
        return Err(GopError::NoSuitableMode { reason: "aucun mode GOP disponible" });
    }

    best_mode.ok_or(GopError::NoSuitableMode {
        reason: "tous les modes exclus (BltOnly ou >4K)",
    })
}

/// Computes a score for a GOP mode.
/// Goal: prefer 1920×1080, then maximize resolution within the 4K limit.
fn score_mode(width: u32, height: u32) -> i64 {
    // Maximum bonus for exact 1080p
    if width == 1920 && height == 1080 {
        return i64::MAX / 2;
    }
    // Bonus for 720p if 1080p is unavailable
    if width == 1280 && height == 720 {
        return i64::MAX / 4;
    }
    // General score: total pixels (favors higher resolutions)
    (width as i64).saturating_mul(height as i64)
}

// ─── PixelFormat conversion ───────────────────────────────────────────────────

/// Converts a UEFI GOP `PixelFormat` into an internal `FramebufferFormat`.
fn pixel_format_to_exo(pf: PixelFormat) -> Result<FramebufferFormat, GopError> {
    match pf {
        PixelFormat::Rgb  => Ok(FramebufferFormat::Rgbx),
        PixelFormat::Bgr  => Ok(FramebufferFormat::Bgrx),
        PixelFormat::Bitmask => {
            // Pixel Bitmask — exo-boot does not handle custom formats
            // (very rare on real hardware, common on some VMs)
            Err(GopError::UnsupportedPixelFormat { format: pf })
        }
        PixelFormat::BltOnly => {
            // BltOnly means no linear framebuffer — should not reach here
            Err(GopError::UnsupportedPixelFormat { format: pf })
        }
    }
}

// ─── Types ────────────────────────────────────────────────────────────────────

/// GOP errors.
#[derive(Debug)]
pub enum GopError {
    /// GOP absent on this system (headless, no display).
    ProtocolNotFound,
    /// No usable video mode.
    NoSuitableMode { reason: &'static str },
    /// Failed to apply a video mode.
    SetModeFailed { status: uefi::Status },
    /// Unsupported pixel format.
    UnsupportedPixelFormat { format: PixelFormat },
}

impl core::fmt::Display for GopError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ProtocolNotFound =>
                write!(f, "GOP (Graphics Output Protocol) introuvable sur ce système"),
            Self::NoSuitableMode { reason } =>
                write!(f, "Aucun mode GOP utilisable : {}", reason),
            Self::SetModeFailed { status } =>
                write!(f, "GOP SetMode échoué : {:?}", status),
            Self::UnsupportedPixelFormat { format } =>
                write!(f, "Format de pixels GOP non supporté : {:?}", format),
        }
    }
}
