//! Windows are moved, resized, put in front.

use crate::desktop;
use crate::framebuffer::Framebuffer;
use super::ops::MAX_SHM_SURFACES;
use super::table::SurfaceTable;

impl SurfaceTable {

    pub fn ensure_terminal_bounds(&mut self, fb: Framebuffer) {
        if !fb.is_present() {
            return;
        }
        let s = &mut self.surfaces[0];
        if s.width == 0 || s.height == 0 {
            let desktop_h = fb.height.saturating_sub(desktop::DOCK_BAR_H);
            if fb.width >= 1280 && fb.height >= 720 {
                s.x = desktop::WIN_LEFT_X as i32;
                s.y = desktop::WIN_TOP_Y as i32;
                s.width = fb.width.saturating_sub(desktop::WIN_LEFT_X + 36).min(1360);
                s.height = desktop_h.saturating_sub(desktop::WIN_TOP_Y + 32).min(920);
            } else {
                s.x = 374.min(fb.width.saturating_sub(340) as i32).max(4);
                s.y = 140.min(desktop_h.saturating_sub(240) as i32).max(4);
                s.width = fb.width.saturating_sub(s.x as u32 + 14).max(320);
                s.height = desktop_h.saturating_sub(s.y as u32 + 12).max(200);
            }
        }
    }

    pub(super) fn bump_z(&mut self) -> u8 {
        if self.next_z >= 240 {
            let mut i = 0usize;
            while i < MAX_SHM_SURFACES {
                if self.surfaces[i].active {
                    self.surfaces[i].z_order = if self.surfaces[i].focused { 2 } else { 1 };
                }
                i += 1;
            }
            self.next_z = 3;
        }
        let z = self.next_z;
        self.next_z = self.next_z.saturating_add(1);
        z
    }

    pub fn focus_surface(&mut self, idx: usize) {
        if idx >= MAX_SHM_SURFACES || !self.surfaces[idx].active {
            return;
        }
        let mut i = 0usize;
        while i < MAX_SHM_SURFACES {
            self.surfaces[i].focused = i == idx;
            i += 1;
        }
        self.surfaces[idx].minimized = false;
        self.surfaces[idx].z_order = self.bump_z();
        self.focused_surface_idx = idx as u8;
    }

    pub fn minimize_surface(&mut self, idx: usize) {
        if idx >= MAX_SHM_SURFACES || !self.surfaces[idx].active {
            return;
        }
        self.surfaces[idx].minimized = true;
        self.surfaces[idx].focused = false;
        let mut best_idx: Option<usize> = None;
        let mut best_z = 0u8;
        let mut i = 0usize;
        while i < MAX_SHM_SURFACES {
            if self.surfaces[i].active && self.surfaces[i].committed && !self.surfaces[i].minimized
            {
                if best_idx.is_none() || self.surfaces[i].z_order >= best_z {
                    best_idx = Some(i);
                    best_z = self.surfaces[i].z_order;
                }
            }
            i += 1;
        }
        if let Some(next_i) = best_idx {
            self.surfaces[next_i].focused = true;
            self.focused_surface_idx = next_i as u8;
        }
    }

    pub fn toggle_maximize_surface(&mut self, idx: usize) {
        if idx >= MAX_SHM_SURFACES || !self.surfaces[idx].active {
            return;
        }
        self.focus_surface(idx);
        self.surfaces[idx].maximized = !self.surfaces[idx].maximized;
    }

    pub fn move_surface(&mut self, idx: usize, x: i32, y: i32, fb: Framebuffer) {
        if idx >= MAX_SHM_SURFACES || !self.surfaces[idx].active || !fb.is_present() {
            return;
        }
        let desktop_h = fb.height.saturating_sub(desktop::DOCK_BAR_H) as i32;
        self.surfaces[idx].maximized = false;
        let max_x = (fb.width as i32 - 120).max(0);
        let max_y = (desktop_h - desktop::WIN_TITLE_H as i32 - 20).max(0);
        self.surfaces[idx].x = x.clamp(0, max_x);
        self.surfaces[idx].y = y.clamp(0, max_y);
    }

    pub fn resize_surface(&mut self, idx: usize, new_w: u32, new_h: u32, fb: Framebuffer) {
        if idx >= MAX_SHM_SURFACES || !self.surfaces[idx].active || !fb.is_present() {
            return;
        }
        if !self.surfaces[idx].is_terminal {
            return;
        }
        let desktop_h = fb.height.saturating_sub(desktop::DOCK_BAR_H);
        let sx = self.surfaces[idx].x.max(0) as u32;
        let sy = self.surfaces[idx].y.max(0) as u32;
        let max_w = fb.width.saturating_sub(sx).max(320);
        let max_h = desktop_h.saturating_sub(sy).max(180);
        self.surfaces[idx].maximized = false;
        self.surfaces[idx].width = new_w.clamp(320, max_w);
        self.surfaces[idx].height = new_h.clamp(180, max_h);
    }

    pub fn surface_window_bounds(&self, idx: usize, fb: Framebuffer) -> Option<(u32, u32, u32, u32)> {
        if idx >= MAX_SHM_SURFACES || !self.surfaces[idx].active || !self.surfaces[idx].committed {
            return None;
        }
        if idx == 0 || self.surfaces[idx].is_terminal {
            return Some(self.terminal_window_bounds(fb));
        }
        let s = &self.surfaces[idx];
        let desktop_h = fb.height.saturating_sub(desktop::DOCK_BAR_H);
        let max_w = fb.width.saturating_sub(16);
        let max_h = desktop_h.saturating_sub(36);
        let content_w = s.width.min(max_w);
        let content_h = s.height.min(max_h);
        if content_w < 16 || content_h < 16 {
            return None;
        }
        let wx = if s.maximized {
            8u32
        } else {
            (s.x.max(0) as u32).min(fb.width.saturating_sub(content_w + 6))
        };
        let wy = if s.maximized {
            8u32
        } else {
            (s.y.max(0) as u32).min(desktop_h.saturating_sub(content_h + 30))
        };
        Some((wx, wy, content_w + 4, content_h + 28))
    }

    pub fn terminal_window_bounds(&self, fb: Framebuffer) -> (u32, u32, u32, u32) {
        let s = &self.surfaces[0];
        let desktop_h = fb.height.saturating_sub(desktop::DOCK_BAR_H);
        if s.maximized {
            return (8, 8, fb.width.saturating_sub(16), desktop_h.saturating_sub(16));
        }
        let (init_x, init_y, init_w, init_h) = if fb.width >= 1280 && fb.height >= 720 {
            (
                desktop::WIN_LEFT_X,
                desktop::WIN_TOP_Y,
                fb.width.saturating_sub(desktop::WIN_LEFT_X + 36).min(1360),
                desktop_h.saturating_sub(desktop::WIN_TOP_Y + 32).min(920),
            )
        } else {
            let cx = 374.min(fb.width.saturating_sub(340));
            let cy = 140.min(desktop_h.saturating_sub(240));
            (
                cx,
                cy,
                fb.width.saturating_sub(cx + 14).max(320),
                desktop_h.saturating_sub(cy + 12).max(180),
            )
        };
        let req_w = if s.width == 0 { init_w } else { s.width.max(320) };
        let req_h = if s.height == 0 { init_h } else { s.height.max(180) };
        let x = if s.width == 0 {
            init_x
        } else {
            (s.x.max(0) as u32).min(fb.width.saturating_sub(160))
        };
        let y = if s.height == 0 {
            init_y
        } else {
            (s.y.max(0) as u32).min(desktop_h.saturating_sub(64))
        };
        let w = req_w.min(fb.width.saturating_sub(x).max(320));
        let h = req_h.min(desktop_h.saturating_sub(y).max(180));
        (x, y, w, h)
    }
}
