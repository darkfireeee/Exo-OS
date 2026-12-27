//! Icons, made of lines and circles.

use crate::framebuffer::Framebuffer;
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;
use super::draw::{draw_circle_ring, draw_line_shadow, draw_text_micro, fill_circle_shadow};

pub(super) fn draw_launcher_emblem(fb: Framebuffer, x: u32, y: u32) {
    let teal = fb.encode(0x00, 0xd4, 0xb2);
    let cyan = fb.encode(0x3d, 0xae, 0xe9);
    fb.fill_rect_shadow(x + 4, y + 1, 12, 3, teal);
    fb.fill_rect_shadow(x + 1, y + 4, 4, 12, cyan);
    fb.fill_rect_shadow(x + 4, y + 16, 12, 3, teal);
    fb.fill_rect_shadow(x + 14, y + 4, 4, 3, cyan);
    fb.fill_rect_shadow(x + 14, y + 13, 4, 3, teal);
}

pub(super) fn draw_filter_icon(fb: Framebuffer, x: u32, y: u32, rgb: (u8, u8, u8)) {
    let col = fb.encode(rgb.0, rgb.1, rgb.2);
    fb.fill_rect_shadow(x, y + 2, 12, 1, col);
    fb.fill_rect_shadow(x + 3, y + 1, 2, 3, col);
    fb.fill_rect_shadow(x, y + 6, 12, 1, col);
    fb.fill_rect_shadow(x + 7, y + 5, 2, 3, col);
    fb.fill_rect_shadow(x, y + 10, 12, 1, col);
    fb.fill_rect_shadow(x + 4, y + 9, 2, 3, col);
}

pub(super) fn draw_pin_icon(fb: Framebuffer, x: u32, y: u32, rgb: (u8, u8, u8)) {
    let col = fb.encode(rgb.0, rgb.1, rgb.2);
    fb.fill_rect_shadow(x + 3, y + 1, 6, 2, col);
    fb.fill_rect_shadow(x + 4, y + 3, 4, 4, col);
    fb.fill_rect_shadow(x + 2, y + 7, 8, 2, col);
    fb.fill_rect_shadow(x + 5, y + 9, 2, 4, col);
}

pub(super) fn draw_category_icon(fb: Framebuffer, x: u32, y: u32, kind: u8, rgb: (u8, u8, u8)) {
    let col = fb.encode(rgb.0, rgb.1, rgb.2);
    match kind {
        0 => {
            fb.fill_rect_shadow(x + 5, y + 1, 2, 10, col);
            fb.fill_rect_shadow(x + 1, y + 5, 10, 2, col);
            fb.fill_rect_shadow(x + 3, y + 3, 6, 6, col);
        }
        1 => {
            fb.fill_rect_shadow(x + 1, y + 1, 4, 4, col);
            fb.fill_rect_shadow(x + 7, y + 1, 4, 4, col);
            fb.fill_rect_shadow(x + 1, y + 7, 4, 4, col);
            fb.fill_rect_shadow(x + 7, y + 7, 4, 4, col);
        }
        2 => {
            draw_circle_ring(fb, (x + 6) as i32, (y + 6) as i32, 4, rgb);
            fb.fill_rect_shadow(x + 5, y + 5, 2, 2, col);
        }
        3 => {
            fb.fill_rect_shadow(x + 1, y + 2, 10, 8, col);
            fb.fill_rect_shadow(x + 2, y + 3, 8, 6, fb.encode(0x1b, 0x1e, 0x28));
            fb.fill_rect_shadow(x + 4, y + 4, 4, 4, col);
        }
        4 => {
            fb.fill_rect_shadow(x + 2, y + 2, 2, 8, col);
            fb.fill_rect_shadow(x + 8, y + 2, 2, 8, col);
            fb.fill_rect_shadow(x + 5, y + 4, 2, 4, col);
        }
        5 => {
            draw_circle_ring(fb, (x + 6) as i32, (y + 6) as i32, 5, rgb);
            fb.fill_rect_shadow(x + 2, y + 6, 8, 1, col);
            fb.fill_rect_shadow(x + 6, y + 2, 1, 8, col);
        }
        6 => {
            fb.fill_rect_shadow(x + 1, y + 2, 10, 8, col);
            fb.fill_rect_shadow(x + 2, y + 4, 8, 2, fb.encode(0x1b, 0x1e, 0x28));
        }
        _ => {
            draw_filter_icon(fb, x, y, rgb);
        }
    }
}

pub(super) fn draw_app_icon_22(fb: Framebuffer, x: u32, y: u32, kind: u8) {
    match kind {
        0 => {
            fb.fill_rect_shadow(x, y, 22, 22, fb.encode(0x2a, 0x33, 0x45));
            fb.fill_rect_shadow(x + 2, y + 2, 18, 18, fb.encode(0x11, 0x16, 0x22));
            draw_line_shadow(
                fb,
                (x + 5) as i32,
                (y + 6) as i32,
                (x + 11) as i32,
                (y + 11) as i32,
                (0x00, 0xd4, 0xb2),
            );
            draw_line_shadow(
                fb,
                (x + 11) as i32,
                (y + 11) as i32,
                (x + 5) as i32,
                (y + 16) as i32,
                (0x00, 0xd4, 0xb2),
            );
            fb.fill_rect_shadow(x + 12, y + 14, 6, 2, fb.encode(0x45, 0x9c, 0xff));
        }
        1 => {
            fb.fill_rect_shadow(x + 2, y + 3, 18, 13, fb.encode(0xc8, 0xd0, 0xde));
            fb.fill_rect_shadow(x + 4, y + 5, 14, 9, fb.encode(0x21, 0x26, 0x32));
            fb.fill_rect_shadow(x + 9, y + 16, 4, 2, fb.encode(0x9a, 0xa2, 0xb2));
            fb.fill_rect_shadow(x + 6, y + 18, 10, 2, fb.encode(0x9a, 0xa2, 0xb2));
        }
        2 => {
            fill_circle_shadow(fb, (x + 11) as i32, (y + 11) as i32, 9, (0x00, 0xb8, 0xa8));
            fill_circle_shadow(fb, (x + 11) as i32, (y + 11) as i32, 6, (0x14, 0x2c, 0x38));
            draw_text_micro(fb, x + 9, y + 8, b"E", (0x54, 0xf2, 0xd8));
        }
        3 => {
            fb.fill_rect_shadow(x + 2, y + 4, 8, 3, fb.encode(0x2a, 0x7e, 0xc2));
            fb.fill_rect_shadow(x + 2, y + 6, 18, 12, fb.encode(0x3d, 0xae, 0xe9));
            fb.fill_rect_shadow(x + 3, y + 8, 16, 3, fb.encode(0x73, 0xc8, 0xf5));
        }
        4 => {
            fb.fill_rect_shadow(x + 2, y + 3, 18, 16, fb.encode(0x2a, 0x36, 0x4c));
            fb.fill_rect_shadow(x + 2, y + 3, 18, 4, fb.encode(0xff, 0xb7, 0x03));
            fb.fill_rect_shadow(x + 5, y + 10, 3, 3, fb.encode(0xe6, 0xee, 0xf8));
            fb.fill_rect_shadow(x + 10, y + 10, 3, 3, fb.encode(0x60, 0xff, 0x90));
            fb.fill_rect_shadow(x + 15, y + 10, 3, 3, fb.encode(0xe6, 0xee, 0xf8));
        }
        5 => {
            fill_circle_shadow(fb, (x + 11) as i32, (y + 11) as i32, 9, (0x3a, 0x86, 0xff));
            fb.fill_rect_shadow(x + 5, y + 6, 10, 5, fb.encode(0x00, 0xd4, 0xb2));
            fb.fill_rect_shadow(x + 8, y + 11, 8, 5, fb.encode(0xff, 0xb7, 0x03));
        }
        _ => {
            fill_circle_shadow(fb, (x + 11) as i32, (y + 11) as i32, 9, (0x2e, 0xcc, 0x71));
            fb.fill_rect_shadow(x + 9, y + 6, 4, 10, fb.encode(0x0c, 0x28, 0x18));
            fb.fill_rect_shadow(x + 6, y + 9, 10, 4, fb.encode(0x0c, 0x28, 0x18));
        }
    }
}

pub(super) fn draw_tray_icons(fb: Framebuffer, x: u32, y: u32, rgb: (u8, u8, u8)) {
    let col = fb.encode(rgb.0, rgb.1, rgb.2);
    fb.fill_rect_shadow(x, y + 1, 9, 11, col);
    fb.fill_rect_shadow(x + 2, y + 3, 5, 7, fb.encode(0x18, 0x1b, 0x24));
    draw_circle_ring(fb, (x + 24) as i32, (y + 6) as i32, 4, rgb);
    fb.fill_rect_shadow(x + 38, y + 4, 3, 4, col);
    fb.fill_rect_shadow(x + 41, y + 2, 3, 8, col);
    fb.fill_rect_shadow(x + 54, y + 2, 8, 8, fb.encode(0x60, 0xff, 0x90));
    fb.fill_rect_shadow(x + 56, y + 4, 4, 4, fb.encode(0x18, 0x1b, 0x24));
    fb.fill_rect_shadow(x + 70, y + 8, 2, 4, col);
    fb.fill_rect_shadow(x + 73, y + 5, 2, 7, col);
    fb.fill_rect_shadow(x + 76, y + 2, 2, 10, col);
    draw_text_micro(fb, x + 88, y + 3, b"^", rgb);
}
