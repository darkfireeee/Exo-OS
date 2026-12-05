//! vga.rs — 80×25 VGA text output (BIOS boot debug).
//!
//! Direct access to the 80×25 text-mode VGA video buffer.
//! The buffer is memory-mapped at physical address 0xB8000.
//!
//! VGA cell structure (2 bytes):
//!   Low byte  : ASCII character
//!   High byte : attribute (background color × 16 + foreground color)
//!
//! LIMITATION: This module uses only the ASCII character set.
//! Accents and non-ASCII characters are replaced with '?'.
//!
//! Used for:
//!   - Displaying status messages during BIOS boot
//!   - Displaying fatal errors (bootloader panic)
//!   - Indicating loading progress

use core::fmt;

// ─── Constants ────────────────────────────────────────────────────────────────

/// Physical address of the VGA text framebuffer (0xB8000 — MMIO video plane).
const VGA_BUFFER_BASE: usize = 0xB8000;

/// Standard VGA text screen dimensions.
const VGA_COLS: usize = 80;
const VGA_ROWS: usize = 25;

/// Total number of cells in the VGA buffer.
const VGA_CELLS: usize = VGA_COLS * VGA_ROWS;

/// VGA CRT controller I/O ports (for positioning the hardware cursor).
const VGA_CRT_INDEX_PORT: u16 = 0x3D4;
const VGA_CRT_DATA_PORT:  u16 = 0x3D5;

// ─── VGA Colors ───────────────────────────────────────────────────────────────

/// Available colors in VGA text mode (4-bit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Color {
    Black         = 0,
    Blue          = 1,
    Green         = 2,
    Cyan          = 3,
    Red           = 4,
    Magenta       = 5,
    Brown         = 6,
    LightGray     = 7,
    DarkGray      = 8,
    LightBlue     = 9,
    LightGreen    = 10,
    LightCyan     = 11,
    LightRed      = 12,
    LightMagenta  = 13,
    Yellow        = 14,
    White         = 15,
}

impl Color {
    /// Builds a VGA attribute (background × 16 + foreground).
    #[inline]
    pub fn attr(foreground: Color, background: Color) -> u8 {
        (background as u8) << 4 | (foreground as u8)
    }
}

// ─── VgaWriter ────────────────────────────────────────────────────────────────

/// 80×25 VGA text writer.
///
/// Automatically handles:
/// - Line feed (`\n`)
/// - Carriage return (`\r`)
/// - Scrolling when the cursor exceeds row 24
/// - Colorization via VGA attribute
/// - Hardware cursor positioning
pub struct VgaWriter {
    /// Current attribute (background + foreground).
    attr:    u8,
    /// Current column (0–79).
    col:     usize,
    /// Current row (0–24).
    row:     usize,
    /// Pointer to the 80×25 VGA buffer (physical MMIO).
    buffer:  *mut u16,
}

// SAFETY: VgaWriter accesses physical MMIO. In a single-core pre-kernel BIOS
// bootloader, there is no concurrency. The pointer is always valid.
unsafe impl Send for VgaWriter {}

impl VgaWriter {
    /// Creates a VgaWriter at the top-left of the screen (row 0, column 0).
    pub fn new(fg: Color, bg: Color) -> Self {
        let mut w = Self {
            attr:   Color::attr(fg, bg),
            col:    0,
            row:    0,
            // SAFETY: 0xB8000 is the standard address of the VGA text framebuffer.
            buffer: VGA_BUFFER_BASE as *mut u16,
        };
        w.clear();
        w
    }

    /// Creates a VgaWriter positioned at a specific row (for the panic handler).
    pub fn new_at_row(row: usize, fg: Color, bg: Color) -> Self {
        Self {
            attr:   Color::attr(fg, bg),
            col:    0,
            row:    row.min(VGA_ROWS - 1),
            buffer: VGA_BUFFER_BASE as *mut u16,
        }
    }

    /// Clears the screen with the current attribute (space character).
    pub fn clear(&mut self) {
        let blank = self.make_cell(b' ');
        for i in 0..VGA_CELLS {
            // SAFETY: i < VGA_CELLS = 2000, buffer is the valid VGA framebuffer.
            unsafe { self.buffer.add(i).write_volatile(blank); }
        }
        self.col = 0;
        self.row = 0;
        self.move_cursor();
    }

    /// Sets the text color.
    #[inline]
    pub fn set_color(&mut self, fg: Color, bg: Color) {
        self.attr = Color::attr(fg, bg);
    }

    /// Prints a horizontal line ('─' character converted to ASCII '-').
    pub fn draw_separator(&mut self) {
        for _ in 0..VGA_COLS {
            self.write_byte(b'-');
        }
    }

    // ── Byte writing ──────────────────────────────────────────────────────────

    fn write_byte(&mut self, byte: u8) {
        match byte {
            b'\n' => {
                self.col = 0;
                self.next_row();
            }
            b'\r' => {
                self.col = 0;
            }
            b'\t' => {
                // Tab: aligns to the next multiple-of-8 column
                let next_tab = (self.col + 8) & !7;
                while self.col < next_tab && self.col < VGA_COLS {
                    self.write_printable(b' ');
                }
            }
            byte => {
                // Replace non-ASCII characters (accents, etc.) with '?'
                let safe_byte = if byte.is_ascii_graphic() || byte == b' ' { byte } else { b'?' };
                self.write_printable(safe_byte);
            }
        }
    }

    fn write_printable(&mut self, byte: u8) {
        if self.col >= VGA_COLS {
            self.col = 0;
            self.next_row();
        }
        let idx = self.row * VGA_COLS + self.col;
        // SAFETY: idx < VGA_CELLS because row < VGA_ROWS and col < VGA_COLS.
        unsafe {
            self.buffer.add(idx).write_volatile(self.make_cell(byte));
        }
        self.col += 1;
    }

    fn next_row(&mut self) {
        if self.row + 1 < VGA_ROWS {
            self.row += 1;
        } else {
            // Scroll: shifts rows 1…24 to 0…23 and clears row 24
            self.scroll_up();
        }
        self.move_cursor();
    }

    fn scroll_up(&mut self) {
        // Copy rows 1..24 to 0..23
        for r in 0..(VGA_ROWS - 1) {
            for c in 0..VGA_COLS {
                let src = (r + 1) * VGA_COLS + c;
                let dst = r * VGA_COLS + c;
                // SAFETY: src and dst < VGA_CELLS.
                unsafe {
                    let val = self.buffer.add(src).read_volatile();
                    self.buffer.add(dst).write_volatile(val);
                }
            }
        }
        // Clear the last row
        let blank = self.make_cell(b' ');
        for c in 0..VGA_COLS {
            let idx = (VGA_ROWS - 1) * VGA_COLS + c;
            // SAFETY: idx < VGA_CELLS.
            unsafe { self.buffer.add(idx).write_volatile(blank); }
        }
        // row remains at VGA_ROWS - 1 after a scroll
        self.row = VGA_ROWS - 1;
    }

    /// Creates an encoded VGA cell: attribute (high byte) + character (low byte).
    #[inline]
    fn make_cell(&self, ch: u8) -> u16 {
        (self.attr as u16) << 8 | ch as u16
    }

    /// Moves the VGA hardware cursor to the current position.
    ///
    /// Uses the VGA CRT controller I/O ports (index 0x0E = cursor high, 0x0F = cursor low).
    fn move_cursor(&self) {
        let pos = (self.row * VGA_COLS + self.col) as u16;
        // SAFETY: Standard VGA I/O ports, direct Ring 0 bootloader access.
        unsafe {
            outb(VGA_CRT_INDEX_PORT, 0x0F);         // Cursor location low
            outb(VGA_CRT_DATA_PORT, (pos & 0xFF) as u8);
            outb(VGA_CRT_INDEX_PORT, 0x0E);         // Cursor location high
            outb(VGA_CRT_DATA_PORT, ((pos >> 8) & 0xFF) as u8);
        }
    }
}

// ─── fmt::Write Implementation ────────────────────────────────────────────────

impl fmt::Write for VgaWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            self.write_byte(byte);
        }
        self.move_cursor();
        Ok(())
    }
}

// ─── I/O Port helpers ─────────────────────────────────────────────────────────

/// Writes a byte to an x86 I/O port.
///
/// SAFETY: Ring 0 only (bootloader, before switching to user mode).
#[inline]
unsafe fn outb(port: u16, val: u8) {
    // SAFETY: the function is already unsafe, but unsafe_op_in_unsafe_fn requires an explicit block.
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") val,
            options(nomem, nostack)
        );
    }
}
