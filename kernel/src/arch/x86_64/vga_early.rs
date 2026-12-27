// kernel/src/arch/x86_64/vga_early.rs
//
// Minimal 80×25 VGA text display — available from boot (before drivers).
//
// Direct access to physical VGA buffer 0xB8000 via the physmap. No initialization required.
//
// Used for:
//   - Displaying boot status on screen (Phase 1 "graphical tester")
//   - Displaying fatal exceptions (panic visible on screen)
//   - Replaces simple port 0xE9 probes for user visibility
//
// Layer 0 — no external dependencies.

use core::sync::atomic::{AtomicUsize, Ordering};

// ── Constants ─────────────────────────────────────────────────────────────────

/// The VGA text buffer, in the physmap: both boot loaders map its first GiB.
#[inline(always)]
fn vga_base() -> *mut u8 {
    crate::memory::core::phys_to_virt(crate::memory::core::PhysAddr::new(0xB8000)).as_u64() as *mut u8
}
const VGA_COLS: usize = 80;
const VGA_ROWS: usize = 25;

// ── Colors ────────────────────────────────────────────────────────────────────
pub const BLACK: u8 = 0;
pub const BLUE: u8 = 1;
pub const LIGHT_GRAY: u8 = 7;
pub const DARK_GRAY: u8 = 8;
pub const LIGHT_GREEN: u8 = 10;
pub const LIGHT_CYAN: u8 = 11;
pub const YELLOW: u8 = 14;
pub const WHITE: u8 = 15;

/// Constructs a VGA attribute: background × 16 + foreground.
#[inline(always)]
pub const fn attr(fg: u8, bg: u8) -> u8 {
    (bg << 4) | (fg & 0x0F)
}

// ── Cursor position ───────────────────────────────────────────────────────────

static VGA_COL: AtomicUsize = AtomicUsize::new(0);
static VGA_ROW: AtomicUsize = AtomicUsize::new(0);

// ── Buffer access ─────────────────────────────────────────────────────────────

/// Writes a VGA cell (char + attribute) at position (col, row).
///
/// SAFETY: the place is checked below, and the buffer stays mapped.
#[inline(always)]
unsafe fn put_cell(col: usize, row: usize, ch: u8, attribute: u8) {
    if col >= VGA_COLS || row >= VGA_ROWS {
        return;
    }
    let offset = (row * VGA_COLS + col) * 2;
    let ptr = vga_base().add(offset);
    core::ptr::write_volatile(ptr, ch);
    core::ptr::write_volatile(ptr.add(1), attribute);
}

/// Clears the entire screen with the given attribute.
pub fn clear(background: u8) {
    let attribute = attr(LIGHT_GRAY, background);
    for row in 0..VGA_ROWS {
        for col in 0..VGA_COLS {
            // SAFETY: see put_cell
            unsafe {
                put_cell(col, row, b' ', attribute);
            }
        }
    }
    VGA_COL.store(0, Ordering::Relaxed);
    VGA_ROW.store(0, Ordering::Relaxed);
}

/// Scrolls the screen up by one line and clears the last line.
fn scroll(attribute: u8) {
    // SAFETY: inside the text buffer.
    unsafe {
        let base = vga_base();
        // Copy lines 1..ROWS to 0..ROWS-1
        core::ptr::copy(base.add(VGA_COLS * 2), base, (VGA_ROWS - 1) * VGA_COLS * 2);
        // Clear the last line
        for col in 0..VGA_COLS {
            put_cell(col, VGA_ROWS - 1, b' ', attribute);
        }
    }
}

/// Writes a character at the current cursor position.
pub fn write_char(ch: u8, attribute: u8) {
    let col = VGA_COL.load(Ordering::Relaxed);
    let row = VGA_ROW.load(Ordering::Relaxed);

    match ch {
        0x08 => {
            let new_col = col.saturating_sub(1);
            VGA_COL.store(new_col, Ordering::Relaxed);
            unsafe {
                put_cell(new_col, row, b' ', attribute);
            }
        }
        b'\n' => {
            VGA_COL.store(0, Ordering::Relaxed);
            let new_row = row + 1;
            if new_row >= VGA_ROWS {
                scroll(attribute);
                VGA_ROW.store(VGA_ROWS - 1, Ordering::Relaxed);
            } else {
                VGA_ROW.store(new_row, Ordering::Relaxed);
            }
        }
        b'\r' => {
            VGA_COL.store(0, Ordering::Relaxed);
        }
        _ => {
            let ch_out = if (0x20..0x7F).contains(&ch) { ch } else { b'?' };
            // SAFETY: see put_cell
            unsafe {
                put_cell(col, row, ch_out, attribute);
            }
            let new_col = col + 1;
            if new_col >= VGA_COLS {
                VGA_COL.store(0, Ordering::Relaxed);
                let new_row = row + 1;
                if new_row >= VGA_ROWS {
                    scroll(attribute);
                    VGA_ROW.store(VGA_ROWS - 1, Ordering::Relaxed);
                } else {
                    VGA_ROW.store(new_row, Ordering::Relaxed);
                }
            } else {
                VGA_COL.store(new_col, Ordering::Relaxed);
            }
        }
    }
}

/// Writes a string at the current position.
pub fn write_str(s: &str, attribute: u8) {
    for byte in s.bytes() {
        write_char(byte, attribute);
    }
}

/// Writes a horizontally centered line (80 columns).
pub fn write_centered(s: &str, attribute: u8) {
    let len = s.len().min(VGA_COLS);
    let pad = (VGA_COLS - len) / 2;
    let row = VGA_ROW.load(Ordering::Relaxed);
    for col in 0..pad {
        unsafe {
            put_cell(col, row, b' ', attribute);
        }
    }
    VGA_COL.store(pad, Ordering::Relaxed);
    write_str(s, attribute);
    // Move to next line
    write_char(b'\n', attribute);
}

/// Fills a line with spaces.
pub fn blank_row(row: usize, attribute: u8) {
    for col in 0..VGA_COLS {
        // SAFETY: `put_cell` checks the place.
        unsafe { put_cell(col, row, b' ', attribute) };
    }
}

/// Writes a horizontal line (character '─' = 0xC4 in CP437).
pub fn write_hline(attribute: u8) {
    let row = VGA_ROW.load(Ordering::Relaxed);
    for col in 0..VGA_COLS {
        unsafe {
            put_cell(col, row, 0xC4, attribute);
        }
    }
    write_char(b'\n', attribute);
}

/// Sets the cursor to an absolute position.
pub fn set_cursor(col: usize, row: usize) {
    VGA_COL.store(col.min(VGA_COLS - 1), Ordering::Relaxed);
    VGA_ROW.store(row.min(VGA_ROWS - 1), Ordering::Relaxed);
}
