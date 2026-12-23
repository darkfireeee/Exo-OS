//! framebuffer.rs — Framebuffer abstraction for the bootloader.
//!
//! Provides:
//!   - `Framebuffer`: represents the linear GOP framebuffer.
//!   - `FramebufferFormat`: pixel format (Rgbx, Bgrx, …).
//!   - `PanicWriter`: writes red text to the framebuffer (panic handler).
//!   - `BootWriter`: writes white/cyan text to the framebuffer (boot messages).
//!   - Utility functions for init, screen clearing, and text drawing.
//!
//! RULE: This module performs no dynamic allocation.
//!   All structs live on the stack or in statics.
//!
//! Dependencies:
//!   - `crate::display::font`: PSF bitmap font (8×16 pixels per glyph).
//!   - `crate::kernel_loader::handoff::FramebufferInfo`: handoff format.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spinning_top::Spinlock;

use super::font::{FONT_GLYPH_WIDTH, FONT_GLYPH_HEIGHT, glyph_for};
use crate::kernel_loader::handoff::{FramebufferInfo, PixelFormat};

// ─── FramebufferFormat ────────────────────────────────────────────────────────

/// Pixel format in the framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramebufferFormat {
    /// 32 bits: R8 G8 B8 X8 (X = ignored).
    Rgbx,
    /// 32 bits: B8 G8 R8 X8 (X = ignored).
    Bgrx,
    /// Unknown / unsupported format — emergency patterns are written.
    Unknown,
}

impl FramebufferFormat {
    /// Encodes an RGB color into a 32-bit value according to the format.
    #[inline]
    pub fn encode_rgb(self, r: u8, g: u8, b: u8) -> u32 {
        match self {
            Self::Rgbx => ((r as u32) << 16) | ((g as u32) << 8) | (b as u32),
            Self::Bgrx => ((b as u32) << 16) | ((g as u32) << 8) | (r as u32),
            Self::Unknown => 0xFFFF_FFFF,
        }
    }
}

impl From<PixelFormat> for FramebufferFormat {
    fn from(pf: PixelFormat) -> Self {
        match pf {
            PixelFormat::Rgbx   => Self::Rgbx,
            PixelFormat::Bgrx   => Self::Bgrx,
            _                   => Self::Unknown,
        }
    }
}

// ─── Predefined colors ────────────────────────────────────────────────────────

/// Color palette for boot messages.
pub struct Color;

impl Color {
    pub const WHITE:   (u8, u8, u8) = (255, 255, 255);
    pub const BLACK:   (u8, u8, u8) = (0,   0,   0  );
    pub const RED:     (u8, u8, u8) = (220, 50,  47 );
    pub const GREEN:   (u8, u8, u8) = (133, 153, 0  );
    pub const YELLOW:  (u8, u8, u8) = (181, 137, 0  );
    pub const CYAN:    (u8, u8, u8) = (42,  161, 152);
    pub const BLUE:    (u8, u8, u8) = (38,  139, 210);
    pub const MAGENTA: (u8, u8, u8) = (211, 54,  130);
    pub const GRAY:    (u8, u8, u8) = (88,  110, 117);
    /// Dark Exo-OS background (Solarized Dark background).
    pub const BACKGROUND: (u8, u8, u8) = (0, 43, 54);
}

// ─── Framebuffer ─────────────────────────────────────────────────────────────

/// Access to the linear GOP framebuffer.
///
/// The framebuffer is in physical memory, identity-mapped during boot.
/// Remains accessible after ExitBootServices because the bootloader maintains the mapping.
pub struct Framebuffer {
    /// Physical start address of the framebuffer.
    pub phys_addr: u64,
    /// Width in pixels.
    pub width:      u32,
    /// Height in pixels.
    pub height:     u32,
    /// Stride: pixels per scanline (may be > width if padded).
    pub stride:     u32,
    /// Pixel format.
    pub format:     FramebufferFormat,
    /// Total size in bytes.
    pub size_bytes: u64,
}

impl Framebuffer {
    /// Constructs an "absent" Framebuffer (no display available).
    /// All accesses will be ignored because width/height == 0.
    #[inline]
    pub const fn absent() -> Self {
        Self {
            phys_addr:  0,
            width:      0,
            height:     0,
            stride:     0,
            format:     FramebufferFormat::Rgbx,
            size_bytes: 0,
        }
    }

    /// Returns `true` if this framebuffer is valid (width > 0 and non-null address).
    #[inline]
    pub fn is_present(&self) -> bool {
        self.width > 0 && self.phys_addr != 0
    }

    /// Writes a pixel at (x, y) with the encoded value `pixel`.
    #[inline]
    pub fn put_pixel(&self, x: u32, y: u32, pixel: u32) {
        if x >= self.width || y >= self.height {
            return;
        }
        let offset = (y * self.stride + x) as usize * 4;
        let addr   = self.phys_addr as usize + offset;
        // SAFETY: The offset is within framebuffer bounds (checked above).
        unsafe { core::ptr::write_volatile(addr as *mut u32, pixel) };
    }

    /// Draws a filled rectangle of color `pixel`.
    pub fn fill_rect(&self, x: u32, y: u32, w: u32, h: u32, pixel: u32) {
        let x_end = (x + w).min(self.width);
        let y_end = (y + h).min(self.height);
        for row in y..y_end {
            for col in x..x_end {
                self.put_pixel(col, row, pixel);
            }
        }
    }

    /// Clears the screen with the background color.
    pub fn clear(&self) {
        let bg = self.format.encode_rgb(
            Color::BACKGROUND.0, Color::BACKGROUND.1, Color::BACKGROUND.2,
        );
        self.fill_rect(0, 0, self.width, self.height, bg);
    }

    /// Draws a bitmap font glyph at (x, y) with colors fg/bg.
    pub fn draw_glyph(&self, x: u32, y: u32, ch: u8, fg: u32, bg: u32) {
        let glyph = glyph_for(ch);
        for (row, &bits) in glyph.iter().enumerate() {
            for col in 0..FONT_GLYPH_WIDTH as u32 {
                let bit = (bits >> (FONT_GLYPH_WIDTH as u32 - 1 - col)) & 1;
                let pixel = if bit != 0 { fg } else { bg };
                self.put_pixel(x + col, y + row as u32, pixel);
            }
        }
    }

    /// Converts to `FramebufferInfo` for BootInfo.
    pub fn to_info(&self) -> FramebufferInfo {
        let format = match self.format {
            FramebufferFormat::Rgbx => PixelFormat::Rgbx,
            FramebufferFormat::Bgrx => PixelFormat::Bgrx,
            FramebufferFormat::Unknown => PixelFormat::Custom,
        };
        FramebufferInfo {
            phys_addr:  self.phys_addr,
            width:      self.width,
            height:     self.height,
            stride:     self.stride,
            bpp:        32,
            format,
            size_bytes: self.size_bytes,
        }
    }
}

// ─── Global framebuffer ──────────────────────────────────────────────────────

/// Indicates whether a framebuffer has been initialized.
static FRAMEBUFFER_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Global framebuffer data (phys_addr, width, height, stride, format).
/// Encoded as:  [phys_addr u64][width u32][height u32][stride u32][format u32][size u64]
static FB_PHYS_ADDR:  AtomicU64 = AtomicU64::new(0);
static FB_WIDTH:      core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static FB_HEIGHT:     core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static FB_STRIDE:     core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static FB_FORMAT_U32: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static FB_SIZE:       AtomicU64 = AtomicU64::new(0);

/// Registers the GOP framebuffer globally.
pub fn init_global_framebuffer(fb: &Framebuffer) {
    let fmt_u32 = match fb.format {
        FramebufferFormat::Rgbx => 0,
        FramebufferFormat::Bgrx => 1,
        FramebufferFormat::Unknown => 2,
    };
    FB_PHYS_ADDR.store(fb.phys_addr, Ordering::Release);
    FB_WIDTH.store(fb.width, Ordering::Release);
    FB_HEIGHT.store(fb.height, Ordering::Release);
    FB_STRIDE.store(fb.stride, Ordering::Release);
    FB_FORMAT_U32.store(fmt_u32, Ordering::Release);
    FB_SIZE.store(fb.size_bytes, Ordering::Release);
    FRAMEBUFFER_INITIALIZED.store(true, Ordering::Release);
}

/// Attempts to retrieve the global framebuffer.
/// Returns a `Framebuffer` constructed from the atomics.
pub fn try_get_framebuffer() -> Option<Framebuffer> {
    if !FRAMEBUFFER_INITIALIZED.load(Ordering::Acquire) {
        return None;
    }
    let fmt = match FB_FORMAT_U32.load(Ordering::Relaxed) {
        0 => FramebufferFormat::Rgbx,
        1 => FramebufferFormat::Bgrx,
        _ => FramebufferFormat::Unknown,
    };
    Some(Framebuffer {
        phys_addr: FB_PHYS_ADDR.load(Ordering::Relaxed),
        width:      FB_WIDTH.load(Ordering::Relaxed),
        height:     FB_HEIGHT.load(Ordering::Relaxed),
        stride:     FB_STRIDE.load(Ordering::Relaxed),
        format:     fmt,
        size_bytes: FB_SIZE.load(Ordering::Relaxed),
    })
}

// ─── BootWriter — normal text ────────────────────────────────────────────────

/// Text cursor position.
struct TextCursor {
    col: u32,
    row: u32,
}

impl TextCursor {
    const fn new() -> Self { Self { col: 0, row: 0 } }
}

/// Spinlock for the BootWriter cursor.
static BOOT_CURSOR: Spinlock<TextCursor> = Spinlock::new(TextCursor::new());

/// `fmt::Write` implementation for printing text during boot.
///
/// Uses the 8×16 bitmap font and Cyan/dark-background colors.
pub struct BootWriter;

/// Copies boot messages to COM1 (`serial_debug` in exo-boot.cfg).
static SERIAL_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enable_serial() {
    SERIAL_ENABLED.store(true, Ordering::Relaxed);
}

/// Writes to COM1 as configured by the firmware. Gives up on a port that never gets ready.
fn serial_write(s: &str) {
    const COM1: u16 = 0x3F8;
    const LINE_STATUS: u16 = COM1 + 5;
    const TRANSMIT_EMPTY: u8 = 1 << 5;
    for byte in s.bytes() {
        for _ in 0..100_000 {
            let status: u8;
            // SAFETY: reading the line status register of COM1 has no side effect on memory.
            unsafe { core::arch::asm!("in al, dx", in("dx") LINE_STATUS, out("al") status, options(nomem, nostack)) };
            if status & TRANSMIT_EMPTY != 0 {
                break;
            }
        }
        // SAFETY: COM1 data register; at worst the byte is lost.
        unsafe { core::arch::asm!("out dx, al", in("dx") COM1, in("al") byte, options(nomem, nostack)) };
    }
}

impl fmt::Write for BootWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if SERIAL_ENABLED.load(Ordering::Relaxed) {
            serial_write(s);
        }
        let fb = match try_get_framebuffer() {
            Some(f) => f,
            None    => return Ok(()), // No framebuffer — silent
        };

        let fg = fb.format.encode_rgb(Color::CYAN.0, Color::CYAN.1, Color::CYAN.2);
        let bg = fb.format.encode_rgb(Color::BACKGROUND.0, Color::BACKGROUND.1, Color::BACKGROUND.2);

        let mut cursor = BOOT_CURSOR.lock();
        let cols = fb.width / FONT_GLYPH_WIDTH as u32;
        let rows = fb.height / FONT_GLYPH_HEIGHT as u32;

        for ch in s.bytes() {
            match ch {
                b'\n' => {
                    cursor.col = 0;
                    cursor.row += 1;
                }
                b'\r' => { cursor.col = 0; }
                b'\t' => {
                    let next_tab = (cursor.col + 4) & !3;
                    cursor.col = next_tab.min(cols.saturating_sub(1));
                }
                _ => {
                    let x = cursor.col * FONT_GLYPH_WIDTH as u32;
                    let y = cursor.row * FONT_GLYPH_HEIGHT as u32;
                    fb.draw_glyph(x, y, ch, fg, bg);
                    cursor.col += 1;
                    if cursor.col >= cols {
                        cursor.col = 0;
                        cursor.row += 1;
                    }
                }
            }

            // Scroll if last row reached
            if cursor.row >= rows {
                scroll_framebuffer(&fb, bg);
                cursor.row = rows - 1;
            }
        }

        Ok(())
    }
}

// ─── PanicWriter — red panic text ────────────────────────────────────────────

/// Spinlock for the PanicWriter cursor.
static PANIC_CURSOR: Spinlock<TextCursor> = Spinlock::new(TextCursor::new());

/// `fmt::Write` implementation for the panic handler.
/// Writes in red on a black background to maximize visibility.
pub struct PanicWriter;

impl fmt::Write for PanicWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let fb = match try_get_framebuffer() {
            Some(f) => f,
            None    => return Ok(()),
        };

        // Black background for panic
        let fg = fb.format.encode_rgb(Color::RED.0, Color::RED.1, Color::RED.2);
        let bg = fb.format.encode_rgb(0, 0, 0);

        let mut cursor = PANIC_CURSOR.lock();
        let cols = fb.width / FONT_GLYPH_WIDTH as u32;
        let rows = fb.height / FONT_GLYPH_HEIGHT as u32;

        for ch in s.bytes() {
            match ch {
                b'\n' => { cursor.col = 0; cursor.row += 1; }
                b'\r' => { cursor.col = 0; }
                _ => {
                    let x = cursor.col * FONT_GLYPH_WIDTH as u32;
                    let y = cursor.row * FONT_GLYPH_HEIGHT as u32;
                    fb.draw_glyph(x, y, ch, fg, bg);
                    cursor.col += 1;
                    if cursor.col >= cols {
                        cursor.col = 0;
                        cursor.row += 1;
                    }
                }
            }
            if cursor.row >= rows {
                scroll_framebuffer(&fb, bg);
                cursor.row = rows - 1;
            }
        }

        Ok(())
    }
}

/// Initializes PanicWriter (clears the entire lower half of the screen to black).
pub fn init_panic_display(fb: &Framebuffer) {
    let bg = fb.format.encode_rgb(0, 0, 0);
    let half_height = fb.height / 2;
    fb.fill_rect(0, half_height, fb.width, half_height, bg);

    // Reset panic cursor to the top of the panic region
    let rows = half_height / FONT_GLYPH_HEIGHT as u32;
    let _ = rows; // Used for positioning
    *PANIC_CURSOR.lock() = TextCursor { col: 0, row: half_height / FONT_GLYPH_HEIGHT as u32 };
}

// ─── Scroll framebuffer ──────────────────────────────────────────────────────

/// Scrolls the framebuffer up by one text row.
/// Copies pixels row by row from bottom to top.
fn scroll_framebuffer(fb: &Framebuffer, clear_color: u32) {
    let glyph_h = FONT_GLYPH_HEIGHT as usize;
    let scroll_pixels = glyph_h; // Scroll by one text line

    // AUDIT-BOOT1: headless / insufficient height guard (prevents usize underflow)
    if (fb.height as usize) <= scroll_pixels || fb.stride == 0 {
        return;
    }

    let bytes_per_row = fb.stride as usize * 4;

    // Move each scanline up by one glyph row
    for y in 0..(fb.height as usize - scroll_pixels) {
        let src_row = (y + scroll_pixels) * bytes_per_row;
        let dst_row = y * bytes_per_row;
        unsafe {
            let src = (fb.phys_addr as usize + src_row) as *const u8;
            let dst = (fb.phys_addr as usize + dst_row) as *mut u8;
            core::ptr::copy(src, dst, bytes_per_row);
        }
    }

    // Clear the last line
    let last_y = (fb.height as usize - scroll_pixels) as u32;
    fb.fill_rect(0, last_y, fb.width, scroll_pixels as u32, clear_color);
}

// ─── Boot progress bar ───────────────────────────────────────────────────────

/// Draws a progress bar at the bottom of the screen.
///
/// `progress`: 0‥=100 (percentage).
pub fn draw_progress_bar(fb: &Framebuffer, progress: u8) {
    let bar_h    = 8u32;
    let bar_y    = fb.height.saturating_sub(bar_h + 4);
    let bar_x    = 20u32;
    let bar_w    = fb.width.saturating_sub(40);
    let fill_w   = (bar_w as u64 * progress.min(100) as u64 / 100) as u32;

    // Bar background
    let bg = fb.format.encode_rgb(20, 20, 20);
    fb.fill_rect(bar_x, bar_y, bar_w, bar_h, bg);

    // Progress fill
    let fg = fb.format.encode_rgb(Color::CYAN.0, Color::CYAN.1, Color::CYAN.2);
    if fill_w > 0 {
        fb.fill_rect(bar_x, bar_y, fill_w, bar_h, fg);
    }
}

/// Displays the "Exo-OS" logo centered at the top of the screen (ASCII art, 5 lines).
pub fn draw_boot_logo(fb: &Framebuffer) {
    const LOGO: &[&[u8]] = &[
        b" ___                 ___  ____  ",
        b"|  _| _  _____     / _ \\/ ___| ",
        b"| |_ \\ \\/ / _ \\___| | | \\___ \\ ",
        b"|  _| >  < (_) |___| |_| |___) |",
        b"|___//_/\\_\\___/     \\___/|____/ ",
    ];

    let fg = fb.format.encode_rgb(Color::CYAN.0, Color::CYAN.1, Color::CYAN.2);
    let bg = fb.format.encode_rgb(Color::BACKGROUND.0, Color::BACKGROUND.1, Color::BACKGROUND.2);

    let start_row = 2u32; // 2-row top margin
    for (line_idx, &line) in LOGO.iter().enumerate() {
        let y = (start_row + line_idx as u32) * FONT_GLYPH_HEIGHT as u32;
        let start_col = fb.width.saturating_sub(line.len() as u32 * FONT_GLYPH_WIDTH as u32) / 2;
        for (col_idx, &ch) in line.iter().enumerate() {
            let x = start_col + col_idx as u32 * FONT_GLYPH_WIDTH as u32;
            fb.draw_glyph(x, y, ch, fg, bg);
        }
    }
}
