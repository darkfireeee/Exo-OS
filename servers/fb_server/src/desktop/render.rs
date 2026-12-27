//! Wallpaper, windows, menu and bar.

use crate::framebuffer::Framebuffer;
use crate::surface_table::{SurfaceTable as WaylandState, MAX_SHM_SURFACES};
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;
use super::clock::{format_clock_hm, format_date_line, rtc_now_utc};
use super::draw::{
    blend_rect_shadow, draw_circle_ring, draw_line_shadow, draw_text_alpha, draw_text_alpha_7px,
    draw_text_micro, draw_text_micro_clipped, fill_circle_shadow, write_shadow_px, write_u64_ascii,
};
use super::icons::{
    draw_app_icon_22, draw_category_icon, draw_filter_icon, draw_launcher_emblem, draw_pin_icon,
    draw_tray_icons,
};
use super::menu::{KICKOFF_CATEGORIES, kickoff_items_for_category, kickoff_layout};
use super::sizes::{DOCK_BAR_H, KICKOFF_CAT_Y_OFFSET, WIN_TITLE_H, WP_SRC_H, WP_SRC_W};

static WALLPAPER_RGB565: &[u8] =
    include_bytes!("../../../../assets/wallpapers/wallpaper_640x348_rgb565.bin");

pub fn render_desktop_base_with_wayland(fb: Framebuffer, wayland: &WaylandState) {
    if !fb.is_present() || fb.height < 240 || fb.width < 320 {
        return;
    }
    render_wallpaper(fb);
    wayland.composite_all_surfaces(fb);
}

pub fn render_desktop_with_wayland(fb: Framebuffer, wayland: &WaylandState) {
    if !fb.is_present() || fb.height < 240 || fb.width < 320 {
        return;
    }
    render_wallpaper(fb);
    wayland.composite_all_surfaces(fb);
    if wayland.kickoff_open && fb.height > DOCK_BAR_H + 260 && fb.width > 380 {
        render_kickoff_menu(fb, wayland.selected_category, wayland.selected_app);
    }
    render_bottom_panel_with_wayland(fb, wayland);
}

#[inline(always)]
fn decode_rgb565_idx(idx: usize) -> (u32, u32, u32) {
    let off = idx * 2;
    let v = (WALLPAPER_RGB565[off] as u32) | ((WALLPAPER_RGB565[off + 1] as u32) << 8);
    let r5 = (v >> 11) & 0x1F;
    let g6 = (v >> 5) & 0x3F;
    let b5 = v & 0x1F;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);
    (r, g, b)
}

pub fn render_wallpaper_rect(fb: Framebuffer, rx: u32, ry: u32, rw: u32, rh: u32) {
    if !fb.is_present() || WALLPAPER_RGB565.len() < (WP_SRC_W * WP_SRC_H * 2) as usize {
        return;
    }
    let desktop_h = fb.height.saturating_sub(DOCK_BAR_H);
    let x0 = rx.min(fb.width);
    let y0 = ry.min(desktop_h);
    let x1 = rx.saturating_add(rw).min(fb.width);
    let y1 = ry.saturating_add(rh).min(desktop_h);
    if x0 >= x1 || y0 >= y1 || fb.width == 0 || desktop_h == 0 {
        return;
    }

    let bpp = fb.bytes_per_pixel() as usize;
    let stride = (fb.stride_pixels as usize).saturating_mul(bpp);
    let base = fb.draw_target_base();
    let is_bgr = fb.format == 1;

    let step_x: u64 = (((WP_SRC_W - 1) as u64) << 16) / (fb.width.saturating_sub(1).max(1) as u64);
    let step_y: u64 = (((WP_SRC_H - 1) as u64) << 16) / (desktop_h.saturating_sub(1).max(1) as u64);

    let mut y = y0;
    while y < y1 {
        let fy = ((y as u64) * step_y).min(((WP_SRC_H - 1) as u64) << 16);
        let ys0 = (fy >> 16).min((WP_SRC_H - 1) as u64) as usize;
        let ys1 = (ys0 + 1).min((WP_SRC_H - 1) as usize);
        let ty = ((fy >> 8) & 0xFF) as u32;
        let inv_ty = 256 - ty;

        let src_row0 = ys0 * (WP_SRC_W as usize);
        let src_row1 = ys1 * (WP_SRC_W as usize);
        let row_addr = base.saturating_add((y as usize).saturating_mul(stride));

        let mut fx = (x0 as u64) * step_x;
        let max_fx = ((WP_SRC_W - 1) as u64) << 16;
        let mut x = x0;
        while x < x1 {
            let clamped_fx = fx.min(max_fx);
            let xs0 = (clamped_fx >> 16) as usize;
            let xs1 = (xs0 + 1).min((WP_SRC_W - 1) as usize);
            let tx = ((clamped_fx >> 8) & 0xFF) as u32;
            let inv_tx = 256 - tx;

            let (r00, g00, b00) = decode_rgb565_idx(src_row0 + xs0);
            let (r10, g10, b10) = decode_rgb565_idx(src_row0 + xs1);
            let (r01, g01, b01) = decode_rgb565_idx(src_row1 + xs0);
            let (r11, g11, b11) = decode_rgb565_idx(src_row1 + xs1);

            let w00 = inv_tx * inv_ty;
            let w10 = tx * inv_ty;
            let w01 = inv_tx * ty;
            let w11 = tx * ty;

            let r = (r00 * w00 + r10 * w10 + r01 * w01 + r11 * w11) >> 16;
            let g = (g00 * w00 + g10 * w10 + g01 * w01 + g11 * w11) >> 16;
            let b = (b00 * w00 + b10 * w10 + b01 * w01 + b11 * w11) >> 16;

            let px = if is_bgr {
                (b << 16) | (g << 8) | r
            } else {
                (r << 16) | (g << 8) | b
            };
            write_shadow_px(row_addr, x, bpp, px);

            fx += step_x;
            x += 1;
        }
        y += 1;
    }
}

pub fn render_wallpaper(fb: Framebuffer) {
    let desktop_h = fb.height.saturating_sub(DOCK_BAR_H);
    render_wallpaper_rect(fb, 0, 0, fb.width, desktop_h);
}

pub fn render_terminal_window_at(
    fb: Framebuffer,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    title: &[u8],
    surface_id: u32,
    focused: bool,
    fill_interior: bool,
) {
    if !fb.is_present() || w < 120 || h < 80 {
        return;
    }

    let win_border = if focused {
        fb.encode(0x3d, 0xae, 0xe9)
    } else {
        fb.encode(0x38, 0x41, 0x59)
    };
    let title_bg = fb.encode(0x1d, 0x20, 0x2b);
    let div_col = fb.encode(0x2d, 0x33, 0x45);

    blend_rect_shadow(fb, x + w, y + 4, 5, h, 0x04, 0x05, 0x0b, 145);
    blend_rect_shadow(fb, x + 4, y + h, w.saturating_sub(4), 5, 0x04, 0x05, 0x0b, 145);

    fb.fill_rect_shadow(x, y, 2, h, win_border);
    fb.fill_rect_shadow(x + w - 2, y, 2, h, win_border);
    fb.fill_rect_shadow(x, y, w, 1, win_border);
    fb.fill_rect_shadow(x, y + h - 2, w, 2, win_border);

    fb.fill_rect_shadow(x + 2, y + 1, w - 4, WIN_TITLE_H - 2, title_bg);
    fb.fill_rect_shadow(x + 2, y + WIN_TITLE_H - 1, w - 4, 1, div_col);

    // Interactive Traffic-Light dots (Close, Minimize, Maximize)
    fb.fill_rect_shadow(x + 10, y + 8, 8, 8, fb.encode(0xff, 0x5f, 0x56));
    fb.fill_rect_shadow(x + 24, y + 8, 8, 8, fb.encode(0xff, 0xbd, 0x2e));
    fb.fill_rect_shadow(x + 38, y + 8, 8, 8, fb.encode(0x27, 0xc9, 0x3f));

    let effective_title = if title.is_empty() {
        b"ExoTerm - exosh (Wayland)"
    } else {
        title
    };
    let title_w = (effective_title.len() as u32) * 7;
    let title_x = (x + (w / 2).saturating_sub(title_w / 2)).max(x + 56);
    draw_text_alpha_7px(fb, title_x, y + 4, x + w - 58, effective_title, (0xd8, 0xe1, 0xf2));

    let mut badge = [b' '; 6];
    badge[..3].copy_from_slice(b"wl#");
    write_u64_ascii(&mut badge[3..], surface_id as u64);
    let badge_len = if surface_id >= 10 { 5 } else { 4 };
    draw_text_micro(fb, x + w - 42, y + 8, &badge[..badge_len], (0x3d, 0xae, 0xe9));

    if fill_interior {
        let term_bg = fb.encode(0x12, 0x14, 0x1d);
        fb.fill_rect_shadow(
            x + 2,
            y + WIN_TITLE_H,
            w - 4,
            h.saturating_sub(WIN_TITLE_H + 2),
            term_bg,
        );
    }

    // Bottom-right corner resize grip accent
    let grip = fb.encode(0x52, 0x62, 0x80);
    fb.fill_rect_shadow(x + w - 10, y + h - 5, 6, 1, grip);
    fb.fill_rect_shadow(x + w - 7, y + h - 8, 3, 1, grip);
}

pub fn render_wayland_window_chrome(
    fb: Framebuffer,
    wx: u32,
    wy: u32,
    content_w: u32,
    content_h: u32,
    title: &[u8],
    surface_id: u32,
    focused: bool,
) {
    let w = content_w + 4;
    let h = content_h + 28;
    let border = if focused {
        fb.encode(0x3d, 0xae, 0xe9)
    } else {
        fb.encode(0x38, 0x41, 0x59)
    };
    let title_bg = fb.encode(0x1d, 0x20, 0x2b);
    let body_bg = fb.encode(0x14, 0x17, 0x22);

    blend_rect_shadow(fb, wx + w, wy + 4, 4, h, 0x04, 0x05, 0x0b, 140);
    blend_rect_shadow(fb, wx + 4, wy + h, w.saturating_sub(4), 4, 0x04, 0x05, 0x0b, 140);

    fb.fill_rect_shadow(wx, wy, w, h, border);
    fb.fill_rect_shadow(wx + 2, wy + 1, content_w, 24, title_bg);
    fb.fill_rect_shadow(wx + 2, wy + 26, content_w, content_h, body_bg);

    fb.fill_rect_shadow(wx + 10, wy + 9, 8, 8, fb.encode(0xff, 0x5f, 0x56));
    fb.fill_rect_shadow(wx + 24, wy + 9, 8, 8, fb.encode(0xff, 0xbd, 0x2e));
    fb.fill_rect_shadow(wx + 38, wy + 9, 8, 8, fb.encode(0x27, 0xc9, 0x3f));

    let effective_title = if title.is_empty() { b"Wayland App" } else { title };
    draw_text_alpha_7px(fb, wx + 54, wy + 5, wx + w - 46, effective_title, (0xe6, 0xee, 0xf8));

    let mut badge = [b' '; 6];
    badge[..3].copy_from_slice(b"wl#");
    write_u64_ascii(&mut badge[3..], surface_id as u64);
    let badge_len = if surface_id >= 10 { 5 } else { 4 };
    draw_text_micro(fb, wx + w - 40, wy + 9, &badge[..badge_len], (0x00, 0xd4, 0xb2));
}

pub fn render_kickoff_menu(fb: Framebuffer, selected_category: u8, selected_app: u8) {
    let (mx, my, mw, mh, sidebar_w, cat_pitch, row_h) = kickoff_layout(fb);

    let panel_bg = fb.encode(0x20, 0x24, 0x2f);
    let sidebar_bg = fb.encode(0x1b, 0x1e, 0x28);
    let header_bg = fb.encode(0x22, 0x26, 0x32);
    let footer_bg = fb.encode(0x1a, 0x1d, 0x26);
    let border_col = fb.encode(0x3a, 0x41, 0x54);
    let divider_col = fb.encode(0x2d, 0x33, 0x44);

    blend_rect_shadow(fb, mx + 4, my + 4, mw, mh, 0x05, 0x07, 0x10, 150);

    fb.fill_rect_shadow(mx, my, mw, mh, border_col);
    fb.fill_rect_shadow(mx + 1, my + 1, mw - 2, mh - 2, panel_bg);

    let header_h = 42u32;
    fb.fill_rect_shadow(mx + 1, my + 1, mw - 2, header_h, header_bg);
    fb.fill_rect_shadow(mx + 1, my + header_h, mw - 2, 1, divider_col);

    // Exo-OS native identity avatar ("E") & user/session header
    fill_circle_shadow(fb, (mx + 22) as i32, (my + 22) as i32, 12, (0x00, 0xd4, 0xb2));
    fill_circle_shadow(fb, (mx + 22) as i32, (my + 22) as i32, 10, (0x16, 0x26, 0x34));
    draw_text_micro(fb, mx + 19, my + 18, b"E", (0x54, 0xf2, 0xd8));
    draw_text_alpha(fb, mx + 40, my + 14, mx + 142, b"exo@exo-os", (0xe8, 0xf0, 0xfa));

    // Exo-OS Launcher badge / filter box
    let sx = mx + sidebar_w + 6;
    let sw = mw.saturating_sub(sidebar_w + 54);
    let sy = my + 9;
    let sh = 24u32;
    fb.fill_rect_shadow(sx, sy, sw, sh, fb.encode(0x34, 0x3b, 0x4e));
    fb.fill_rect_shadow(sx + 1, sy + 1, sw - 2, sh - 2, fb.encode(0x13, 0x16, 0x1f));
    draw_circle_ring(fb, (sx + 12) as i32, (sy + 11) as i32, 4, (0x00, 0xd4, 0xb2));
    draw_line_shadow(
        fb,
        (sx + 15) as i32,
        (sy + 14) as i32,
        (sx + 18) as i32,
        (sy + 17) as i32,
        (0x00, 0xd4, 0xb2),
    );
    draw_text_micro_clipped(fb, sx + 24, sy + 9, sx + sw - 4, b"Strata Launcher (FHD)", (0x92, 0xa2, 0xc2));

    draw_filter_icon(fb, mx + mw - 40, my + 15, (0xa0, 0xaa, 0xbe));
    draw_pin_icon(fb, mx + mw - 22, my + 15, (0xa0, 0xaa, 0xbe));

    let body_y = my + header_h + 1;
    let footer_h = 38u32;
    let footer_y = my + mh - footer_h - 1;
    let body_h = footer_y.saturating_sub(body_y);

    // Left Category Sidebar
    fb.fill_rect_shadow(mx + 1, body_y, sidebar_w - 1, body_h, sidebar_bg);
    fb.fill_rect_shadow(mx + sidebar_w, body_y, 1, body_h, divider_col);

    let mut c_idx = 0usize;
    while c_idx < KICKOFF_CATEGORIES.len() {
        let label = KICKOFF_CATEGORIES[c_idx];
        let kind = c_idx as u8;
        let cy = body_y + KICKOFF_CAT_Y_OFFSET + (c_idx as u32) * cat_pitch;
        if cy + cat_pitch - 2 > footer_y {
            break;
        }
        let active = selected_category == kind;
        if active {
            let pill_x = mx + 5;
            let pill_w = sidebar_w - 9;
            fb.fill_rect_shadow(pill_x, cy, pill_w, cat_pitch - 6, fb.encode(0x3d, 0xae, 0xe9));
            fb.fill_rect_shadow(
                pill_x + 1,
                cy + 1,
                pill_w - 2,
                cat_pitch - 8,
                fb.encode(0x28, 0x4b, 0x6e),
            );
        }
        draw_category_icon(
            fb,
            mx + 11,
            cy + (cat_pitch / 2).saturating_sub(8),
            kind,
            if active { (0xff, 0xff, 0xff) } else { (0xb2, 0xbc, 0xce) },
        );
        draw_text_micro_clipped(
            fb,
            mx + 29,
            cy + (cat_pitch / 2).saturating_sub(5),
            mx + sidebar_w - 6,
            label,
            if active { (0xf2, 0xf6, 0xff) } else { (0xc8, 0xd0, 0xde) },
        );
        c_idx += 1;
    }

    // Right Application List
    let list_x = mx + sidebar_w + 8;
    let list_w = mw.saturating_sub(sidebar_w + 16);
    let cat_title = KICKOFF_CATEGORIES[(selected_category as usize).min(KICKOFF_CATEGORIES.len() - 1)];
    draw_text_micro_clipped(fb, list_x + 4, body_y + 6, list_x + list_w, cat_title, (0x7e, 0x88, 0x9c));

    let items = kickoff_items_for_category(selected_category);
    let mut r_idx = 0usize;
    while r_idx < items.len() {
        let item = &items[r_idx];
        let ry = body_y + 20 + (r_idx as u32) * (row_h + 2);
        if ry + row_h > footer_y {
            break;
        }
        render_app_row(
            fb,
            list_x,
            ry,
            list_w,
            row_h,
            item.icon,
            item.title,
            item.subtitle,
            selected_app == r_idx as u8,
        );
        r_idx += 1;
    }

    // Footer Bar
    fb.fill_rect_shadow(mx + 1, footer_y, mw - 2, footer_h, footer_bg);
    fb.fill_rect_shadow(mx + 1, footer_y, mw - 2, 1, divider_col);
    fb.fill_rect_shadow(mx + 1, footer_y, 88, 2, fb.encode(0x3d, 0xae, 0xe9));

    draw_category_icon(fb, mx + 10, footer_y + 13, 1, (0xe6, 0xee, 0xf8));
    draw_text_micro(fb, mx + 26, footer_y + 16, b"Apps", (0xf0, 0xf4, 0xfc));

    draw_category_icon(fb, mx + 92, footer_y + 13, 0, (0x00, 0xd4, 0xb2));
    draw_text_micro(fb, mx + 108, footer_y + 16, b"Terminal", (0xd4, 0xe6, 0xff));

    draw_text_micro(fb, mx + mw - 184, footer_y + 16, b"Calendar", (0xff, 0xd1, 0x66));
    draw_text_micro(fb, mx + mw - 118, footer_y + 16, b"Restart", (0xb4, 0xbe, 0xd0));
    draw_text_micro(fb, mx + mw - 62, footer_y + 16, b"PowerOff", (0xff, 0x7b, 0x72));
}

fn render_app_row(
    fb: Framebuffer,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    icon_kind: u8,
    title: &[u8],
    subtitle: &[u8],
    selected: bool,
) {
    if selected {
        fb.fill_rect_shadow(x, y, w, h, fb.encode(0x3d, 0xae, 0xe9));
        fb.fill_rect_shadow(x + 1, y + 1, w - 2, h - 2, fb.encode(0x21, 0x38, 0x52));
    }

    draw_app_icon_22(fb, x + 6, y + (h.saturating_sub(22)) / 2, icon_kind);

    let text_x = x + 34;
    let max_x = x + w - 4;
    let title_y = y + (h / 2).saturating_sub(17);
    let sub_y = y + (h / 2).saturating_add(4);
    draw_text_alpha_7px(fb, text_x, title_y, max_x, title, (0xed, 0xf2, 0xfa));
    draw_text_micro_clipped(fb, text_x, sub_y, max_x, subtitle, (0x8c, 0x96, 0xaa));
}

pub fn render_bottom_panel_with_wayland(fb: Framebuffer, wayland: &WaylandState) {
    let dock_y = fb.height.saturating_sub(DOCK_BAR_H);
    let panel_bg = fb.encode(0x18, 0x1b, 0x24);
    let top_border = fb.encode(0x2e, 0x34, 0x46);

    fb.fill_rect_shadow(0, dock_y, fb.width, 1, top_border);
    fb.fill_rect_shadow(0, dock_y + 1, fb.width, DOCK_BAR_H - 1, panel_bg);

    // Launcher button emblem (`x = 4..40`)
    if wayland.kickoff_open {
        fb.fill_rect_shadow(4, dock_y + 2, 34, DOCK_BAR_H - 4, fb.encode(0x26, 0x2c, 0x3c));
        fb.fill_rect_shadow(4, dock_y + 1, 34, 2, fb.encode(0x3d, 0xae, 0xe9));
    }
    draw_launcher_emblem(fb, 11, dock_y + 8);

    // Quick-launch Dock Icons (`44..172`)
    if !wayland.surfaces[0].minimized {
        let ind = if wayland.surfaces[0].focused {
            fb.encode(0x3d, 0xae, 0xe9)
        } else {
            fb.encode(0x4c, 0x62, 0x80)
        };
        fb.fill_rect_shadow(44, dock_y + 1, 26, 2, ind);
        fb.fill_rect_shadow(44, dock_y + 3, 26, DOCK_BAR_H - 5, fb.encode(0x23, 0x29, 0x38));
    }
    draw_app_icon_22(fb, 46, dock_y + 7, 0); // ExoTerm
    draw_app_icon_22(fb, 78, dock_y + 7, 3); // ExoFS Storage
    draw_app_icon_22(fb, 110, dock_y + 7, 5); // Wayland Compositor
    draw_app_icon_22(fb, 142, dock_y + 7, 6); // ExoDoctor & Shield

    let clock_x = fb.width.saturating_sub(96);
    let tray_x = clock_x.saturating_sub(154);

    // Dynamic Window Task Pills (ALL active committed toplevel surfaces, including ExoTerm `idx = 0`)
    let mut pill_x = 180u32;
    let pill_w = 136u32;
    let mut idx = 0usize;
    while idx < MAX_SHM_SURFACES && pill_x + pill_w < tray_x {
        let s = &wayland.surfaces[idx];
        if s.active && s.committed {
            let pill_bg = if s.focused && !s.minimized {
                fb.encode(0x24, 0x3b, 0x58)
            } else if s.minimized {
                fb.encode(0x1b, 0x1e, 0x28)
            } else {
                fb.encode(0x20, 0x25, 0x33)
            };
            let pill_top = if s.focused && !s.minimized {
                fb.encode(0x00, 0xd4, 0xb2)
            } else if s.minimized {
                fb.encode(0xff, 0xbd, 0x2e)
            } else {
                fb.encode(0x52, 0x60, 0x78)
            };
            fb.fill_rect_shadow(pill_x, dock_y + 1, pill_w, 2, pill_top);
            fb.fill_rect_shadow(pill_x, dock_y + 3, pill_w, DOCK_BAR_H - 6, pill_bg);
            draw_text_micro_clipped(
                fb,
                pill_x + 8,
                dock_y + 14,
                pill_x + pill_w - 6,
                s.title_str(),
                if s.minimized { (0x92, 0x9e, 0xb4) } else { (0xe6, 0xee, 0xfa) },
            );
            pill_x = pill_x.saturating_add(pill_w + 6);
        }
        idx += 1;
    }

    // Live Wayland badge (`WL:N`) + Tray + Live UTC Clock & Date
    let active_wl = wayland.active_surface_count();
    let mut wl_badge = [b'W', b'L', b':', b'1', b' '];
    wl_badge[3] = b'0' + (active_wl.min(9) as u8);
    draw_text_micro(fb, tray_x.saturating_sub(38), dock_y + 14, &wl_badge[..4], (0x00, 0xd4, 0xb2));

    let tray_y = dock_y + 11;
    draw_tray_icons(fb, tray_x, tray_y, (0xc4, 0xcd, 0xde));

    let dt = rtc_now_utc();
    let mut time_buf = [b' '; 9];
    let t_len = format_clock_hm(&dt, &mut time_buf);
    let mut date_buf = [b' '; 11];
    let d_len = format_date_line(&dt, &mut date_buf);

    draw_text_micro(fb, clock_x + 12, dock_y + 7, &time_buf[..t_len], (0xe8, 0xee, 0xf8));
    draw_text_micro(fb, clock_x + 8, dock_y + 20, &date_buf[..d_len], (0xb2, 0xbc, 0xd0));
}
