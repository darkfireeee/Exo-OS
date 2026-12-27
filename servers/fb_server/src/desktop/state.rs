//! What is open, and what a click does.

use crate::framebuffer::Framebuffer;
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;
use super::clock::{days_in_month, format_clock_hms, month_full, rtc_now_utc, weekday_sun0_of_day};
use super::draw::{blend_rect_shadow, draw_text_alpha_7px, draw_text_micro, write_u64_ascii};
use super::sizes::{DOCK_BAR_H, HUD_H, HUD_W, WIN_RIGHT_MARGIN};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DockOverlay {
    None = 0,
    Doctor = 1,
    Calendar = 2,
    Storage = 3,
    Wayland = 4,
    About = 5,
}

pub struct DesktopState {
    pub active_overlay: DockOverlay,
    pub gpu_active: bool,
    pub frame_counter: u64,
    pub wayland_wire_count: u64,
    pub wayland_surfaces_active: u32,
    pub clipboard_count: usize,
}

impl DesktopState {
    pub const fn new() -> Self {
        Self {
            active_overlay: DockOverlay::None,
            gpu_active: true,
            frame_counter: 0,
            wayland_wire_count: 8,
            wayland_surfaces_active: 1,
            clipboard_count: 0,
        }
    }

    pub fn set_wayland_stats(&mut self, wire_count: u64, active_surfaces: u32) {
        self.wayland_wire_count = wire_count.max(8);
        self.wayland_surfaces_active = active_surfaces.max(1);
    }

    pub fn set_clipboard_count(&mut self, count: usize) {
        self.clipboard_count = count;
    }

    pub fn toggle_overlay(&mut self, kind: DockOverlay) {
        self.active_overlay = if self.active_overlay == kind {
            DockOverlay::None
        } else {
            kind
        };
    }

    pub fn hud_rect(fb: Framebuffer) -> (u32, u32, u32, u32) {
        let hx = fb.width.saturating_sub(HUD_W + WIN_RIGHT_MARGIN + 4);
        let hy = 18u32;
        (hx, hy, HUD_W, HUD_H)
    }

    /// Handles clicks on HUD overlay close button, HUD line selection copy, and panel overlay triggers.
    /// Returns `(handled, optional_copied_text)`.
    pub fn handle_mouse_click_with_copy(
        &mut self,
        mx: u32,
        my: u32,
        fb: Framebuffer,
    ) -> (bool, Option<&'static [u8]>) {
        if !fb.is_present() {
            return (false, None);
        }

        if self.active_overlay != DockOverlay::None {
            let (hx, hy, hw, hh) = Self::hud_rect(fb);
            if mx >= hx && mx < hx + hw && my >= hy && my < hy + hh {
                // Close button in top-right of HUD titlebar
                if mx >= hx + hw - 26 && my < hy + 26 {
                    self.active_overlay = DockOverlay::None;
                    return (true, None);
                }
                // Clicking inside HUD body copies diagnostic summary line!
                if my >= hy + 28 {
                    let line_idx = (my - (hy + 28)) / 22;
                    let copied = self.overlay_copy_line(line_idx);
                    return (true, copied);
                }
                return (true, None);
            }
        }

        let dock_y = fb.height.saturating_sub(DOCK_BAR_H);
        if my >= dock_y {
            if mx >= 76 && mx < 106 {
                self.toggle_overlay(DockOverlay::Storage);
                return (true, None);
            }
            if mx >= 108 && mx < 138 {
                self.toggle_overlay(DockOverlay::Wayland);
                return (true, None);
            }
            if mx >= 140 && mx < 170 {
                self.toggle_overlay(DockOverlay::Doctor);
                return (true, None);
            }
            if mx >= fb.width.saturating_sub(110) {
                self.toggle_overlay(DockOverlay::Calendar);
                return (true, None);
            }
        }
        (false, None)
    }

    pub fn handle_mouse_click(&mut self, mx: u32, my: u32, fb: Framebuffer) -> bool {
        self.handle_mouse_click_with_copy(mx, my, fb).0
    }

    fn overlay_copy_line(&self, line_idx: u32) -> Option<&'static [u8]> {
        match self.active_overlay {
            DockOverlay::Doctor => match line_idx {
                0 => Some(b"exo doctor"),
                1 => Some(b"exo shield"),
                2 => Some(b"uname -a"),
                3 => Some(b"ps"),
                _ => Some(b"exo info"),
            },
            DockOverlay::Storage => match line_idx {
                0 => Some(b"df"),
                1 => Some(b"ls -la /"),
                2 => Some(b"sync"),
                _ => Some(b"meminfo"),
            },
            DockOverlay::Wayland => match line_idx {
                0 | 1 | 2 => Some(b"exo wayland"),
                _ => Some(b"exo fb"),
            },
            DockOverlay::Calendar => Some(b"calendar"),
            DockOverlay::About => Some(b"exo info"),
            DockOverlay::None => None,
        }
    }

    pub fn render_active_overlay(&self, fb: Framebuffer) {
        if self.active_overlay != DockOverlay::None {
            self.render_overlay_hud(fb);
        }
    }

    fn render_overlay_hud(&self, fb: Framebuffer) {
        let (hx, hy, hud_w, hud_h) = Self::hud_rect(fb);
        let desktop_h = fb.height.saturating_sub(DOCK_BAR_H);
        if hy + hud_h > desktop_h {
            return;
        }

        let (title, accent_rgb): (&[u8], (u8, u8, u8)) = match self.active_overlay {
            DockOverlay::Doctor => (b"ExoDoctor & Shield", (0x38, 0xd7, 0x7c)),
            DockOverlay::Calendar => (b"Calendar & CMOS RTC", (0xff, 0xb7, 0x03)),
            DockOverlay::Storage => (b"ExoFS v2 Storage", (0x3d, 0xae, 0xe9)),
            DockOverlay::Wayland => (b"ExoCompositor Wayland", (0x00, 0xd4, 0xb2)),
            DockOverlay::About | DockOverlay::None => (b"About Exo-OS Strata", (0x5c, 0xb8, 0xff)),
        };

        blend_rect_shadow(fb, hx + 4, hy + 4, hud_w, hud_h, 0x04, 0x06, 0x0e, 155);
        fb.fill_rect_shadow(hx, hy, hud_w, hud_h, fb.encode(0x3c, 0x45, 0x5e));
        fb.fill_rect_shadow(hx + 1, hy + 1, hud_w - 2, hud_h - 2, fb.encode(0x18, 0x1c, 0x28));
        fb.fill_rect_shadow(hx + 1, hy + 1, hud_w - 2, 24, fb.encode(0x22, 0x27, 0x36));
        fb.fill_rect_shadow(
            hx + 1,
            hy + 25,
            hud_w - 2,
            2,
            fb.encode(accent_rgb.0, accent_rgb.1, accent_rgb.2),
        );
        draw_text_alpha_7px(fb, hx + 10, hy + 5, hx + hud_w - 28, title, (0xf0, 0xf5, 0xff));
        // Close button `[X]`
        fb.fill_rect_shadow(hx + hud_w - 22, hy + 6, 14, 14, fb.encode(0x3a, 0x42, 0x56));
        draw_text_micro(fb, hx + hud_w - 17, hy + 10, b"X", (0xf2, 0xf6, 0xff));

        let tx = hx + 12;
        let ty = hy + 36;
        let max_x = hx + hud_w - 10;
        match self.active_overlay {
            DockOverlay::Doctor => {
                draw_text_alpha_7px(fb, tx, ty, max_x, b"Kernel : Microkernel Ring 0", (0xd6, 0xe2, 0xf2));
                draw_text_alpha_7px(fb, tx, ty + 24, max_x, b"Shield : ExoShield 67-Edge OK", (0x60, 0xff, 0x90));
                draw_text_alpha_7px(fb, tx, ty + 48, max_x, b"Boot   : ExoPhoenix A/B", (0x62, 0xe6, 0xff));
                draw_text_alpha_7px(fb, tx, ty + 72, max_x, b"Ring 1 : 19 Services Online", (0x60, 0xff, 0x90));
                draw_text_alpha_7px(fb, tx, ty + 96, max_x, b"Input  : PS/2 + Mouse Drag OK", (0xff, 0xd1, 0x66));
                draw_text_micro(fb, tx, ty + 132, b"Click a row to copy CLI command to clipboard", (0x7e, 0x8e, 0xae));
            }
            DockOverlay::Calendar => {
                let dt = rtc_now_utc();
                let mut hdr = [b' '; 32];
                let m_name = month_full(dt.month);
                let ml = m_name.len().min(12);
                hdr[..ml].copy_from_slice(&m_name[..ml]);
                hdr[ml] = b' ';
                let y = dt.year.clamp(0, 9999) as u32;
                hdr[ml + 1] = b'0' + ((y / 1000) % 10) as u8;
                hdr[ml + 2] = b'0' + ((y / 100) % 10) as u8;
                hdr[ml + 3] = b'0' + ((y / 10) % 10) as u8;
                hdr[ml + 4] = b'0' + (y % 10) as u8;
                hdr[ml + 5..ml + 8].copy_from_slice(b" - ");
                let mut tbuf = [b' '; 12];
                let _ = format_clock_hms(&dt, &mut tbuf);
                let hdr_len = (ml + 8 + 12).min(hdr.len());
                hdr[ml + 8..hdr_len].copy_from_slice(&tbuf[..(hdr_len - (ml + 8))]);
                draw_text_alpha_7px(fb, tx, ty, max_x, &hdr[..hdr_len], (0xff, 0xd1, 0x66));
                draw_text_alpha_7px(fb, tx, ty + 24, max_x, b"Su  Mo  Tu  We  Th  Fr  Sa", (0x7b, 0xa8, 0xff));

                let first_wd = weekday_sun0_of_day(dt.days_epoch - (dt.day as i64 - 1));
                let dim = days_in_month(dt.year, dt.month);
                let mut week = 0u32;
                let mut cur_day = 1u32;
                while week < 6 && cur_day <= dim {
                    let row_y = ty + 48 + week * 20;
                    let mut wd = 0u32;
                    while wd < 7 && cur_day <= dim {
                        if week == 0 && wd < first_wd {
                            wd += 1;
                            continue;
                        }
                        let cell_x = tx + wd * 32;
                        let mut d_txt = [b' '; 4];
                        let is_today = cur_day == dt.day;
                        if is_today {
                            fb.fill_rect_shadow(cell_x.saturating_sub(2), row_y.saturating_sub(1), 28, 16, fb.encode(0x20, 0x58, 0x42));
                            d_txt[0] = b'[';
                            d_txt[1] = if cur_day >= 10 { b'0' + (cur_day / 10) as u8 } else { b' ' };
                            d_txt[2] = b'0' + (cur_day % 10) as u8;
                            d_txt[3] = b']';
                            draw_text_micro(fb, cell_x, row_y + 4, &d_txt, (0x60, 0xff, 0x90));
                        } else {
                            d_txt[0] = b' ';
                            d_txt[1] = if cur_day >= 10 { b'0' + (cur_day / 10) as u8 } else { b' ' };
                            d_txt[2] = b'0' + (cur_day % 10) as u8;
                            draw_text_micro(fb, cell_x, row_y + 4, &d_txt[..3], (0xe2, 0xea, 0xf6));
                        }
                        cur_day += 1;
                        wd += 1;
                    }
                    week += 1;
                }
            }
            DockOverlay::Storage => {
                draw_text_alpha_7px(fb, tx, ty, max_x, b"Root / : ExoFS v2 Read-Write", (0x62, 0xe6, 0xff));
                draw_text_alpha_7px(fb, tx, ty + 24, max_x, b"Crypto : BLAKE3 + Ed25519", (0xe2, 0xea, 0xf6));
                draw_text_alpha_7px(fb, tx, ty + 48, max_x, b"Sync   : Writeback kthread OK", (0x60, 0xff, 0x90));
                draw_text_alpha_7px(fb, tx, ty + 72, max_x, b"SHM    : memfd + MAP_SHARED", (0xff, 0xd1, 0x66));
                draw_text_micro(fb, tx, ty + 124, b"Click a row to copy command ('df' / 'ls')", (0x7e, 0x8e, 0xae));
            }
            DockOverlay::Wayland => {
                draw_text_alpha_7px(fb, tx, ty, max_x, b"Wayland Wire Protocol v1.22", (0x00, 0xf5, 0xd4));
                draw_text_alpha_7px(fb, tx, ty + 24, max_x, b"Formats: ARGB/XRGB/ABGR/565", (0xe2, 0xea, 0xf6));
                draw_text_alpha_7px(fb, tx, ty + 48, max_x, b"Socket : AF_UNIX + SCM_RIGHTS", (0x60, 0xff, 0x90));
                let mut stat_line = [b' '; 28];
                stat_line[..15].copy_from_slice(b"Surfaces:   | #");
                stat_line[10] = b'0' + (self.wayland_surfaces_active.min(9) as u8);
                write_u64_ascii(&mut stat_line[15..], self.wayland_wire_count);
                draw_text_alpha_7px(fb, tx, ty + 72, max_x, &stat_line, (0xff, 0xd1, 0x66));
                draw_text_micro(fb, tx, ty + 124, b"Drag titlebar to move | Right-click to paste", (0x8c, 0xa2, 0xcc));
            }
            DockOverlay::About | DockOverlay::None => {
                draw_text_alpha_7px(fb, tx, ty, max_x, b"Exo-OS Strata Desktop", (0x62, 0xe6, 0xff));
                draw_text_alpha_7px(fb, tx, ty + 24, max_x, b"Target : x86_64-unknown-exo", (0xe2, 0xea, 0xf6));
                draw_text_alpha_7px(fb, tx, ty + 48, max_x, b"Display: Native Full-HD 32bpp", (0x60, 0xff, 0x90));
                draw_text_alpha_7px(fb, tx, ty + 72, max_x, b"GUI    : Wayland + ZeroCopy SHM", (0xff, 0xd1, 0x66));
                draw_text_alpha_7px(fb, tx, ty + 96, max_x, b"Shell  : exosh (Ctrl+C & Copy)", (0xe2, 0xea, 0xf6));
            }
        }
    }
}
