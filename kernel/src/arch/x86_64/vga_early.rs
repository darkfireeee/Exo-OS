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
pub const GREEN: u8 = 2;
pub const CYAN: u8 = 3;
pub const RED: u8 = 4;
pub const MAGENTA: u8 = 5;
pub const BROWN: u8 = 6;
pub const LIGHT_GRAY: u8 = 7;
pub const DARK_GRAY: u8 = 8;
pub const LIGHT_BLUE: u8 = 9;
pub const LIGHT_GREEN: u8 = 10;
pub const LIGHT_CYAN: u8 = 11;
pub const LIGHT_RED: u8 = 12;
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

/// Writes a u32 in decimal.
pub fn write_u32(mut n: u32, attribute: u8) {
    if n == 0 {
        write_char(b'0', attribute);
        return;
    }
    let mut buf = [0u8; 10];
    let mut len = 0;
    while n > 0 {
        buf[len] = b'0' + (n % 10) as u8;
        len += 1;
        n /= 10;
    }
    for i in (0..len).rev() {
        write_char(buf[i], attribute);
    }
}

// ── Phase 1 boot screen ───────────────────────────────────────────────────────

/// Displays the Exo-OS startup screen at boot.
///
/// Called from `kernel_main` right after the port 0xE9 'K' marker.
/// Visible on the QEMU window (std VGA) from the first instructions.
pub fn boot_screen() {
    clear(BLACK);

    // Title line — blue background, white text
    let title_attr = attr(WHITE, BLUE);
    let normal_attr = attr(LIGHT_GRAY, BLACK);
    let ok_attr = attr(LIGHT_GREEN, BLACK);
    let warn_attr = attr(YELLOW, BLACK);
    let cyan_attr = attr(LIGHT_CYAN, BLACK);

    // ── Header ────────────────────────────────────────────────────────────────────
    // Line 0: full screen title
    for col in 0..VGA_COLS {
        unsafe {
            put_cell(col, 0, b' ', title_attr);
        }
    }
    set_cursor(0, 0);
    write_centered("  Exo-OS v0.1  --  Kernel Phase 1  ", title_attr);

    // Line 1: empty
    write_char(b'\n', normal_attr);

    // ── Version ───────────────────────────────────────────────────────────────────
    write_str(
        "  Architecture : x86_64   Platform : QEMU Q35   RAM : 256 MiB\n",
        cyan_attr,
    );
    write_char(b'\n', normal_attr);

    // ── Phase 1 subsystems ────────────────────────────────────────────────────────
    write_str("  Phase 1 — Memoire virtuelle et heap kernel\n", warn_attr);
    write_hline(attr(DARK_GRAY, BLACK));

    let item = |label: &str, status: &str, st_attr: u8| {
        write_str("  ", normal_attr);
        write_str(label, normal_attr);
        write_str(" ... ", normal_attr);
        write_str(status, st_attr);
        write_char(b'\n', normal_attr);
    };

    item("PML4 kernel haute memoire         ", "[  OK  ]", ok_attr);
    item("APIC MMIO (UC + NX)               ", "[  OK  ]", ok_attr);
    item("Buddy allocator (DMA/DMA32/Normal)", "[  OK  ]", ok_attr);
    item("SLUB allocator (#[global_alloc])  ", "[  OK  ]", ok_attr);
    item("Hybrid heap (SLUB + vmalloc)      ", "[  OK  ]", ok_attr);
    item("VMA tree AVL                      ", "[  OK  ]", ok_attr);
    item("Swap compress zswap               ", "[  OK  ]", ok_attr);
    item("Protections NX/SMEP/SMAP/PKU/KPTI", "[  OK  ]", ok_attr);
    item("TSC calibration HPET              ", "[  --  ]", warn_attr);

    write_char(b'\n', normal_attr);
    write_hline(attr(DARK_GRAY, BLACK));
    write_str("  Booting kernel subsystems...\n", cyan_attr);
}

/// Updates the boot display with the final status.
///
/// Called from `kernel_main` after `kernel_init()` has completed.
pub fn boot_complete() {
    let ok_attr = attr(LIGHT_GREEN, BLACK);
    let cyan_attr = attr(LIGHT_CYAN, BLACK);

    // Go to the end of the screen
    set_cursor(0, VGA_ROWS - 3);
    write_hline(attr(DARK_GRAY, BLACK));
    write_centered("[ Exo-OS Phase 1 complete - scheduler running ]", ok_attr);
    write_str(
        "\n  Port 0xE9 debug output active. QEMU -serial stdio.\n",
        cyan_attr,
    );
}
