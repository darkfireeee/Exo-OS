//! What a click does, and which window it is for.

use crate::desktop;
use crate::framebuffer::Framebuffer;
use super::ops::{MAX_SHM_SURFACES, SurfaceOps};
use super::surface::{PointerEventRecord, UiAction};
use super::table::SurfaceTable;

impl SurfaceTable {

    pub fn handle_pointer_press_with<O: SurfaceOps>(
        &mut self,
        ops: &mut O,
        mx: u32,
        my: u32,
        fb: Framebuffer,
    ) -> UiAction {
        if !fb.is_present() {
            return UiAction::None;
        }
        self.ensure_terminal_bounds(fb);
        let dock_y = fb.height.saturating_sub(desktop::DOCK_BAR_H);

        if my >= dock_y {
            if mx >= 4 && mx < 42 {
                self.kickoff_open = !self.kickoff_open;
                return UiAction::Redraw(0, fb.height);
            }
            if mx >= 44 && mx < 74 {
                if self.surfaces[0].minimized || !self.surfaces[0].focused {
                    self.focus_surface(0);
                } else {
                    self.minimize_surface(0);
                }
                return UiAction::Redraw(0, fb.height);
            }
            let clock_x = fb.width.saturating_sub(96);
            let tray_x = clock_x.saturating_sub(154);
            let mut pill_x = 180u32;
            let pill_w = 136u32;
            let mut i = 0usize;
            while i < MAX_SHM_SURFACES && pill_x + pill_w < tray_x {
                if self.surfaces[i].active && self.surfaces[i].committed {
                    if mx >= pill_x && mx < pill_x + pill_w {
                        if self.surfaces[i].minimized || !self.surfaces[i].focused {
                            self.focus_surface(i);
                        } else {
                            self.minimize_surface(i);
                        }
                        return UiAction::Redraw(0, fb.height);
                    }
                    pill_x = pill_x.saturating_add(pill_w + 6);
                }
                i += 1;
            }
            return UiAction::None;
        }

        if self.kickoff_open {
            let (menu_x, menu_y, menu_w, menu_h, sidebar_w, cat_pitch, row_h) =
                desktop::kickoff_layout(fb);
            let menu_bottom = menu_y + menu_h;
            let header_h = 42u32;
            let footer_h = 38u32;
            let body_y = menu_y + header_h + 1;
            let footer_y = menu_bottom.saturating_sub(footer_h + 1);

            if mx >= menu_x && mx < menu_x + menu_w && my >= menu_y && my < menu_bottom {
                let cat_y0 = body_y + desktop::KICKOFF_CAT_Y_OFFSET;
                if mx >= menu_x + 4 && mx < menu_x + sidebar_w && my >= cat_y0 && my < footer_y {
                    let cat_idx = (my - cat_y0) / cat_pitch;
                    if cat_idx < desktop::KICKOFF_CATEGORIES.len() as u32 {
                        self.selected_category = cat_idx as u8;
                        self.selected_app = 0;
                        return UiAction::Redraw(menu_y, fb.height);
                    }
                }
                if mx >= menu_x + sidebar_w && my >= body_y + 20 && my < footer_y {
                    let items = desktop::kickoff_items_for_category(self.selected_category);
                    let row_pitch = row_h + 2;
                    let idx = ((my - (body_y + 20)) / row_pitch) as usize;
                    if idx < items.len() {
                        self.selected_app = idx as u8;
                        let action = items[idx].action;
                        self.kickoff_open = false;
                        return UiAction::Kickoff(action);
                    }
                }
                if my >= footer_y && my < menu_bottom {
                    if mx < menu_x + 86 {
                        self.selected_category = 1;
                        self.selected_app = 0;
                        return UiAction::Redraw(menu_y, fb.height);
                    } else if mx < menu_x + 174 {
                        self.kickoff_open = false;
                        return UiAction::Kickoff(desktop::KickoffAction::OpenTerminal);
                    } else if mx >= menu_x + menu_w - 190 && mx < menu_x + menu_w - 122 {
                        return UiAction::Kickoff(desktop::KickoffAction::ToggleOverlay(
                            desktop::DockOverlay::Calendar,
                        ));
                    } else if mx >= menu_x + menu_w - 122 && mx < menu_x + menu_w - 66 {
                        self.kickoff_open = false;
                        return UiAction::Kickoff(desktop::KickoffAction::Reboot);
                    } else if mx >= menu_x + menu_w - 66 {
                        self.kickoff_open = false;
                        return UiAction::Kickoff(desktop::KickoffAction::Shutdown);
                    }
                }
                return UiAction::None;
            }
        }

        let mut order = [0usize; MAX_SHM_SURFACES];
        let mut count = 0usize;
        let mut i = 0usize;
        while i < MAX_SHM_SURFACES {
            if self.surfaces[i].active && self.surfaces[i].committed && !self.surfaces[i].minimized
            {
                order[count] = i;
                count += 1;
            }
            i += 1;
        }
        let mut a = 0usize;
        while a < count {
            let mut b = a + 1;
            while b < count {
                let za = (self.surfaces[order[a]].z_order as u16)
                    + if self.surfaces[order[a]].focused { 256 } else { 0 };
                let zb = (self.surfaces[order[b]].z_order as u16)
                    + if self.surfaces[order[b]].focused { 256 } else { 0 };
                if zb > za {
                    order.swap(a, b);
                }
                b += 1;
            }
            a += 1;
        }

        let mut k = 0usize;
        while k < count {
            let s_idx = order[k];
            if let Some((wx, wy, ww, wh)) = self.surface_window_bounds(s_idx, fb) {
                if mx >= wx && mx < wx + ww && my >= wy && my < wy + wh {
                    self.kickoff_open = false;
                    let title_h = if self.surfaces[s_idx].is_terminal {
                        desktop::WIN_TITLE_H
                    } else {
                        26
                    };
                    if my < wy + title_h {
                        if my >= wy + 4 && my <= wy + 21 {
                            if mx >= wx + 6 && mx < wx + 21 {
                                if s_idx == 0 {
                                    self.minimize_surface(0);
                                } else {
                                    let s_id = self.surfaces[s_idx].surface_id;
                                    self.destroy_surface_internal_with(ops, s_id);
                                }
                                return UiAction::Redraw(0, fb.height);
                            }
                            if mx >= wx + 21 && mx < wx + 35 {
                                self.minimize_surface(s_idx);
                                return UiAction::Redraw(0, fb.height);
                            }
                            if mx >= wx + 35 && mx < wx + 49 {
                                self.toggle_maximize_surface(s_idx);
                                return UiAction::Redraw(0, fb.height);
                            }
                        }
                        self.focus_surface(s_idx);
                        if self.surfaces[s_idx].maximized {
                            self.surfaces[s_idx].maximized = false;
                        }
                        let (cur_wx, cur_wy, _, _) =
                            self.surface_window_bounds(s_idx, fb).unwrap_or((wx, wy, ww, wh));
                        return UiAction::StartDrag {
                            surf_idx: s_idx,
                            off_x: mx as i32 - cur_wx as i32,
                            off_y: my as i32 - cur_wy as i32,
                        };
                    }

                    if self.surfaces[s_idx].is_terminal
                        && mx >= wx + ww.saturating_sub(18)
                        && my >= wy + wh.saturating_sub(18)
                    {
                        self.focus_surface(s_idx);
                        return UiAction::StartResize {
                            surf_idx: s_idx,
                            start_mx: mx,
                            start_my: my,
                            orig_w: ww,
                            orig_h: wh,
                        };
                    }

                    self.focus_surface(s_idx);
                    if self.surfaces[s_idx].is_terminal {
                        return UiAction::StartTermSelect { surf_idx: s_idx };
                    }

                    let sx = (mx - wx).saturating_sub(2) as i32;
                    let sy = (my - wy).saturating_sub(26) as i32;
                    self.last_pointer = PointerEventRecord {
                        valid: true,
                        surface_idx: s_idx as u8,
                        surface_id: self.surfaces[s_idx].surface_id,
                        sx,
                        sy,
                        button: 0x110,
                        pressed: true,
                    };
                    return UiAction::ClientPointer {
                        surf_idx: s_idx,
                        sx,
                        sy,
                    };
                }
            }
            k += 1;
        }

        if self.kickoff_open {
            self.kickoff_open = false;
            return UiAction::Redraw(0, fb.height);
        }

        UiAction::None
    }
}
