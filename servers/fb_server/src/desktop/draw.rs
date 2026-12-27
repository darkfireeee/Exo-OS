//! Pixels, lines, circles and small letters.

use crate::framebuffer::Framebuffer;
use crate::shared_font::{glyph_for, FONT_GLYPH_HEIGHT, FONT_GLYPH_WIDTH};
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;
use super::sizes::{MICRO_ADV, MICRO_H, MICRO_W};

#[inline]
pub fn write_shadow_px(row_addr: usize, x: u32, bpp: usize, pixel: u32) {
    // SAFETY: Callers compute `row_addr` inside a validated `Framebuffer` shadow buffer
    // with `x < fb.width` and `bpp` in `{3, 4}`.
    unsafe {
        if bpp == 4 {
            core::ptr::write((row_addr + (x as usize) * 4) as *mut u32, pixel);
        } else if bpp == 3 {
            let bytes = pixel.to_le_bytes();
            let addr = row_addr + (x as usize) * 3;
            core::ptr::write(addr as *mut u8, bytes[0]);
            core::ptr::write((addr + 1) as *mut u8, bytes[1]);
            core::ptr::write((addr + 2) as *mut u8, bytes[2]);
        }
    }
}

pub(super) fn blend_rect_shadow(
    fb: Framebuffer,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    sr: u32,
    sg: u32,
    sb: u32,
    alpha: u32,
) {
    if !fb.is_present() || w == 0 || h == 0 {
        return;
    }
    let x_end = x.saturating_add(w).min(fb.width);
    let y_end = y.saturating_add(h).min(fb.height);
    let inv_a = 255 - alpha.min(255);
    let bpp = fb.bytes_per_pixel() as usize;
    let stride = (fb.stride_pixels as usize).saturating_mul(bpp);
    let base = fb.draw_target_base();
    let is_bgr = fb.format == 1;

    let mut ry = y;
    while ry < y_end {
        let row_addr = base.saturating_add((ry as usize).saturating_mul(stride));
        let mut rx = x;
        while rx < x_end {
            let dst = fb.read_pixel(rx, ry);
            let (dr, dg, db) = if is_bgr {
                (dst & 0xff, (dst >> 8) & 0xff, (dst >> 16) & 0xff)
            } else {
                ((dst >> 16) & 0xff, (dst >> 8) & 0xff, dst & 0xff)
            };
            let nr = (sr * alpha + dr * inv_a) / 255;
            let ng = (sg * alpha + dg * inv_a) / 255;
            let nb = (sb * alpha + db * inv_a) / 255;
            let col = if is_bgr {
                (nb << 16) | (ng << 8) | nr
            } else {
                (nr << 16) | (ng << 8) | nb
            };
            write_shadow_px(row_addr, rx, bpp, col);
            rx += 1;
        }
        ry += 1;
    }
}

pub(super) fn fill_circle_shadow(fb: Framebuffer, cx: i32, cy: i32, r: i32, rgb: (u8, u8, u8)) {
    let col = fb.encode(rgb.0, rgb.1, rgb.2);
    let r2 = r * r;
    let bpp = fb.bytes_per_pixel() as usize;
    let stride = (fb.stride_pixels as usize).saturating_mul(bpp);
    let base = fb.draw_target_base();
    let mut dy = -r;
    while dy <= r {
        let py = cy + dy;
        if py >= 0 && (py as u32) < fb.height {
            let row_addr = base.saturating_add((py as usize).saturating_mul(stride));
            let mut dx = -r;
            while dx <= r {
                if dx * dx + dy * dy <= r2 {
                    let px = cx + dx;
                    if px >= 0 && (px as u32) < fb.width {
                        write_shadow_px(row_addr, px as u32, bpp, col);
                    }
                }
                dx += 1;
            }
        }
        dy += 1;
    }
}

pub(super) fn draw_circle_ring(fb: Framebuffer, cx: i32, cy: i32, r: i32, rgb: (u8, u8, u8)) {
    let col = fb.encode(rgb.0, rgb.1, rgb.2);
    let r_out = r * r + r;
    let r_in = (r - 1).max(0) * (r - 1).max(0);
    let bpp = fb.bytes_per_pixel() as usize;
    let stride = (fb.stride_pixels as usize).saturating_mul(bpp);
    let base = fb.draw_target_base();
    let mut dy = -r;
    while dy <= r {
        let py = cy + dy;
        if py >= 0 && (py as u32) < fb.height {
            let row_addr = base.saturating_add((py as usize).saturating_mul(stride));
            let mut dx = -r;
            while dx <= r {
                let d2 = dx * dx + dy * dy;
                if d2 <= r_out && d2 >= r_in {
                    let px = cx + dx;
                    if px >= 0 && (px as u32) < fb.width {
                        write_shadow_px(row_addr, px as u32, bpp, col);
                    }
                }
                dx += 1;
            }
        }
        dy += 1;
    }
}

pub(super) fn draw_line_shadow(
    fb: Framebuffer,
    mut x0: i32,
    mut y0: i32,
    x1: i32,
    y1: i32,
    rgb: (u8, u8, u8),
) {
    let col = fb.encode(rgb.0, rgb.1, rgb.2);
    let bpp = fb.bytes_per_pixel() as usize;
    let stride = (fb.stride_pixels as usize).saturating_mul(bpp);
    let base = fb.draw_target_base();
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        if x0 >= 0 && y0 >= 0 && (x0 as u32) < fb.width && (y0 as u32) < fb.height {
            let row_addr = base.saturating_add((y0 as usize).saturating_mul(stride));
            write_shadow_px(row_addr, x0 as u32, bpp, col);
        }
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = err * 2;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}

pub(super) fn write_u64_ascii(out: &mut [u8], mut val: u64) {
    if out.is_empty() {
        return;
    }
    let mut tmp = [b'0'; 20];
    let mut n = 0usize;
    if val == 0 {
        tmp[0] = b'0';
        n = 1;
    } else {
        while val > 0 && n < tmp.len() {
            tmp[n] = b'0' + (val % 10) as u8;
            val /= 10;
            n += 1;
        }
    }
    let count = n.min(out.len());
    let mut i = 0usize;
    while i < count {
        out[i] = tmp[n - 1 - i];
        i += 1;
    }
}

pub fn draw_text_alpha(
    fb: Framebuffer,
    px: u32,
    py: u32,
    max_x: u32,
    text: &[u8],
    fg_rgb: (u8, u8, u8),
) {
    draw_text_step(fb, px, py, max_x, text, fg_rgb, FONT_GLYPH_WIDTH as u32);
}

pub fn draw_text_alpha_7px(
    fb: Framebuffer,
    px: u32,
    py: u32,
    max_x: u32,
    text: &[u8],
    fg_rgb: (u8, u8, u8),
) {
    draw_text_step(fb, px, py, max_x, text, fg_rgb, 7);
}

fn draw_text_step(
    fb: Framebuffer,
    px: u32,
    py: u32,
    max_x: u32,
    text: &[u8],
    fg_rgb: (u8, u8, u8),
    advance: u32,
) {
    let fg = fb.encode(fg_rgb.0, fg_rgb.1, fg_rgb.2);
    let bpp = fb.bytes_per_pixel() as usize;
    let stride = (fb.stride_pixels as usize).saturating_mul(bpp);
    let base = fb.draw_target_base();

    let mut cx = px;
    let limit_x = max_x.min(fb.width);
    for &byte in text {
        if cx.saturating_add(7) >= limit_x {
            break;
        }
        let glyph = glyph_for(byte);
        let mut gy = 0usize;
        while gy < FONT_GLYPH_HEIGHT {
            let row_y = py + (gy as u32);
            if row_y < fb.height {
                let bits = glyph[gy];
                if bits != 0 {
                    let row_addr = base.saturating_add((row_y as usize).saturating_mul(stride));
                    let mut gx = 0usize;
                    while gx < FONT_GLYPH_WIDTH {
                        if (bits & (0x80 >> gx)) != 0 {
                            write_shadow_px(row_addr, cx + (gx as u32), bpp, fg);
                        }
                        gx += 1;
                    }
                }
            }
            gy += 1;
        }
        cx += advance;
    }
}

pub fn draw_text_micro(fb: Framebuffer, px: u32, py: u32, text: &[u8], fg_rgb: (u8, u8, u8)) {
    draw_text_micro_clipped(fb, px, py, fb.width, text, fg_rgb);
}

pub fn draw_text_micro_clipped(
    fb: Framebuffer,
    px: u32,
    py: u32,
    max_x: u32,
    text: &[u8],
    fg_rgb: (u8, u8, u8),
) {
    let fg = fb.encode(fg_rgb.0, fg_rgb.1, fg_rgb.2);
    let bpp = fb.bytes_per_pixel() as usize;
    let stride = (fb.stride_pixels as usize).saturating_mul(bpp);
    let base = fb.draw_target_base();
    let limit_x = max_x.min(fb.width);

    let mut cx = px;
    for &byte in text {
        if cx.saturating_add(MICRO_W) >= limit_x {
            break;
        }
        let glyph = glyph_for(byte);
        let mut my = 0u32;
        while my < MICRO_H {
            let row_y = py + my;
            if row_y < fb.height {
                let g_r0 = (2 + (my as usize * 12) / (MICRO_H as usize)).min(15);
                let g_r1 = (g_r0 + 1).min(15);
                let bits = glyph[g_r0] | glyph[g_r1];
                if bits != 0 {
                    let row_addr = base.saturating_add((row_y as usize).saturating_mul(stride));
                    let mut mx = 0usize;
                    while mx < MICRO_W as usize {
                        let mask: u8 = match mx {
                            0 => 0xC0,
                            1 => 0x20,
                            2 => 0x10,
                            3 => 0x08,
                            _ => 0x07,
                        };
                        if (bits & mask) != 0 {
                            write_shadow_px(row_addr, cx + (mx as u32), bpp, fg);
                        }
                        mx += 1;
                    }
                }
            }
            my += 1;
        }
        cx += MICRO_ADV;
    }
}

#[inline]
pub fn blend_argb8888(dst: u32, src: u32) -> u32 {
    let a = (src >> 24) & 0xFF;
    if a == 0 {
        return dst;
    }
    if a == 255 {
        return src & 0x00FF_FFFF;
    }
    let inv_a = 255 - a;
    let sr = (src >> 16) & 0xFF;
    let sg = (src >> 8) & 0xFF;
    let sb = src & 0xFF;

    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;

    let r = (sr * a + dr * inv_a) / 255;
    let g = (sg * a + dg * inv_a) / 255;
    let b = (sb * a + db * inv_a) / 255;

    (r << 16) | (g << 8) | b
}

#[inline]
pub fn blend_rgba_to_fb(dst_px: u32, r: u32, g: u32, b: u32, a: u32, is_bgr: bool) -> u32 {
    if a == 0 {
        return dst_px;
    }
    let (nr, ng, nb) = if a >= 255 {
        (r, g, b)
    } else {
        let inv_a = 255 - a;
        let (dr, dg, db) = if is_bgr {
            (dst_px & 0xff, (dst_px >> 8) & 0xff, (dst_px >> 16) & 0xff)
        } else {
            ((dst_px >> 16) & 0xff, (dst_px >> 8) & 0xff, dst_px & 0xff)
        };
        (
            (r * a + dr * inv_a) / 255,
            (g * a + dg * inv_a) / 255,
            (b * a + db * inv_a) / 255,
        )
    };
    if is_bgr {
        (nb << 16) | (ng << 8) | nr
    } else {
        (nr << 16) | (ng << 8) | nb
    }
}
