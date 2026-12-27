//! Windows become one picture.

use crate::desktop;
use crate::framebuffer::Framebuffer;
use exo_syscall_abi as syscall;
use super::ops::{MAX_SHM_SURFACES, SurfaceOps, is_console_service_class, unmap_surface_slot};
use super::surface::ShmPixelEncoding;
use super::table::SurfaceTable;

impl SurfaceTable {

    pub fn commit_surface_damage_with<O: SurfaceOps>(
        &mut self,
        ops: &mut O,
        surface_id: u32,
        sender_pid: u32,
        sender_class: u8,
        rect: syscall::DamageRect,
        fb: Framebuffer,
    ) -> Result<(u32, u32), i64> {
        if sender_pid == 0 {
            return Err(syscall::EACCES);
        }
        let is_supervisor = sender_pid == 1 || sender_class == syscall::SVC_EXO_SHIELD;
        let mut i = 0usize;
        while i < MAX_SHM_SURFACES {
            if self.surfaces[i].active && self.surfaces[i].surface_id == surface_id {
                let authorized = if self.surfaces[i].is_terminal || self.surfaces[i].owner_pid == 0 {
                    is_console_service_class(sender_pid, sender_class)
                } else {
                    is_supervisor || self.surfaces[i].owner_pid == sender_pid
                };
                if !authorized {
                    return Err(syscall::EACCES);
                }

                let is_root = self.surfaces[i].is_root_compositor;
                let s_width = self.surfaces[i].width;
                let s_height = self.surfaces[i].height;
                let s_stride = self.surfaces[i].stride_bytes;
                let s_buf_size = self.surfaces[i].buf_size_bytes;
                let s_buf_off = self.surfaces[i].buffer_offset;
                let s_shm = self.surfaces[i].shm_handle;
                let s_virt = self.surfaces[i].virt_addr;
                let s_owner = self.surfaces[i].owner_pid;
                let s_terminal = self.surfaces[i].is_terminal;

                let dmg_x = rect.x.min(s_width);
                let dmg_y = rect.y.min(s_height);
                let dmg_w = if rect.width == 0 {
                    s_width.saturating_sub(dmg_x)
                } else {
                    rect.width.min(s_width.saturating_sub(dmg_x))
                };
                let dmg_h = if rect.height == 0 {
                    s_height.saturating_sub(dmg_y)
                } else {
                    rect.height.min(s_height.saturating_sub(dmg_y))
                };

                let base_off = (s_buf_off as u64)
                    .checked_add((dmg_y as u64).saturating_mul(s_stride as u64))
                    .ok_or(syscall::EINVAL)?;
                let band_bytes = (dmg_h as u64)
                    .checked_mul(s_stride as u64)
                    .ok_or(syscall::EINVAL)?;
                let band_end = base_off.checked_add(band_bytes).ok_or(syscall::EINVAL)?;

                let direct_shadow_copy = is_root
                    && fb.is_present()
                    && fb.shadow_addr != 0
                    && fb.bytes_per_pixel() == 4
                    && fb.format != 1
                    && fb.stride_pixels == s_width
                    && dmg_x == 0
                    && dmg_w == s_width
                    && s_buf_off == 0
                    && dmg_y.saturating_add(dmg_h) <= fb.height
                    && band_end <= fb.size_bytes;

                if !s_terminal && s_shm != 0 && s_virt != 0 && s_owner > 1 && dmg_h > 0 {
                    if band_end > s_buf_size {
                        return Err(syscall::EINVAL);
                    }
                    let remote_src = s_shm.checked_add(base_off).ok_or(syscall::EINVAL)?;
                    let local_dst = if direct_shadow_copy {
                        fb.shadow_addr.checked_add(base_off).ok_or(syscall::EINVAL)?
                    } else {
                        s_virt.checked_add(base_off).ok_or(syscall::EINVAL)?
                    };
                    let copy_rc = ops.copy_from_pid(s_owner, remote_src, local_dst, band_bytes);
                    if copy_rc == syscall::ENOENT || copy_rc == syscall::ESRCH {
                        let was_focused = self.surfaces[i].focused;
                        unmap_surface_slot(&mut self.surfaces[i], ops);
                        if was_focused {
                            self.focus_surface(0);
                        }
                        return Err(syscall::ENOENT);
                    }
                    if copy_rc < 0 {
                        return Err(copy_rc);
                    }
                }

                let first_commit = !self.surfaces[i].committed && !s_terminal;
                self.surfaces[i].damaged = true;
                self.surfaces[i].committed = true;
                self.surfaces[i].damage = rect;
                if first_commit {
                    self.focus_surface(i);
                }

                if is_root {
                    if !direct_shadow_copy {
                        self.blit_root_compositor_rect(i, fb, dmg_x, dmg_y, dmg_w, dmg_h);
                    }
                    return Ok((
                        dmg_y.min(fb.height),
                        dmg_y.saturating_add(dmg_h).min(fb.height),
                    ));
                }

                self.composite_surface(i, fb);

                let y_start = self.surfaces[i].y.max(0) as u32;
                let y_end =
                    (self.surfaces[i].y + self.surfaces[i].height as i32 + 34).max(0) as u32;
                return Ok((y_start.min(fb.height), y_end.min(fb.height)));
            }
            i += 1;
        }
        Err(syscall::ENOENT)
    }

    /// Ultra-fast borderless scanout of the Stratum 2 root desktop compositor surface (`0xAARRGGBB`).
    fn blit_root_compositor_rect(
        &self,
        s_idx: usize,
        fb: Framebuffer,
        dmg_x: u32,
        dmg_y: u32,
        dmg_w: u32,
        dmg_h: u32,
    ) {
        if !fb.is_present() || s_idx >= MAX_SHM_SURFACES {
            return;
        }
        let s = &self.surfaces[s_idx];
        if !s.active || s.virt_addr == 0 || dmg_w == 0 || dmg_h == 0 {
            return;
        }
        let base = fb.draw_target_base();
        if base == 0 {
            return;
        }
        let bpp = fb.bytes_per_pixel() as usize;
        let dst_stride = (fb.stride_pixels as usize).saturating_mul(bpp);
        let src_stride = s.stride_bytes as usize;
        let x0 = dmg_x.min(fb.width).min(s.width) as usize;
        let y0 = dmg_y.min(fb.height).min(s.height) as usize;
        let x1 = dmg_x.saturating_add(dmg_w).min(fb.width).min(s.width) as usize;
        let y1 = dmg_y.saturating_add(dmg_h).min(fb.height).min(s.height) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let is_bgr = fb.format == 1;
        let copy_px = x1 - x0;

        let mut row = y0;
        while row < y1 {
            let src_off = (row as u64)
                .saturating_mul(src_stride as u64)
                .saturating_add((x0 as u64).saturating_mul(4));
            if src_off.saturating_add((copy_px as u64).saturating_mul(4)) > s.buf_size_bytes {
                break;
            }
            let src_ptr = (s.virt_addr.saturating_add(src_off)) as *const u32;
            let dst_row_addr = base
                .saturating_add(row.saturating_mul(dst_stride))
                .saturating_add(x0.saturating_mul(bpp));

            if bpp == 4 && !is_bgr {
                // SAFETY: `src_off + copy_px * 4 <= s.buf_size_bytes`, `fb.is_present()` guarantees
                // destination row bounds, and surface buffer is disjoint from framebuffer/shadow.
                unsafe {
                    core::ptr::copy_nonoverlapping(src_ptr, dst_row_addr as *mut u32, copy_px);
                }
            } else if bpp == 4 {
                let dst_ptr = dst_row_addr as *mut u32;
                let mut col = 0usize;
                while col < copy_px {
                    // SAFETY: `col < copy_px`, validated against both `s.buf_size_bytes` and `fb.size_bytes`.
                    unsafe {
                        let p = core::ptr::read(src_ptr.add(col));
                        let r = (p >> 16) & 0xFF;
                        let g = (p >> 8) & 0xFF;
                        let b = p & 0xFF;
                        core::ptr::write(dst_ptr.add(col), (b << 16) | (g << 8) | r);
                    }
                    col += 1;
                }
            } else if bpp == 3 {
                let dst_ptr = dst_row_addr as *mut u8;
                let mut col = 0usize;
                while col < copy_px {
                    // SAFETY: `col < copy_px`, validated against `s.buf_size_bytes` and 24-bit `fb.size_bytes`.
                    unsafe {
                        let p = core::ptr::read(src_ptr.add(col));
                        let r = ((p >> 16) & 0xFF) as u8;
                        let g = ((p >> 8) & 0xFF) as u8;
                        let b = (p & 0xFF) as u8;
                        let o = col * 3;
                        if is_bgr {
                            core::ptr::write(dst_ptr.add(o), r);
                            core::ptr::write(dst_ptr.add(o + 1), g);
                            core::ptr::write(dst_ptr.add(o + 2), b);
                        } else {
                            core::ptr::write(dst_ptr.add(o), b);
                            core::ptr::write(dst_ptr.add(o + 1), g);
                            core::ptr::write(dst_ptr.add(o + 2), r);
                        }
                    }
                    col += 1;
                }
            }
            row += 1;
        }
    }

    /// Lightweight compatibility handler for `exosh` boot registration over `DISPLAY_OP_WAYLAND_WIRE`.
    ///
    /// Keeps `surfaces[0].owner_pid == 0` permanently immutable so no caller can hijack
    /// ownership of the protected system console surface (`surface_id = 1`).
    pub fn acknowledge_terminal_wire(&mut self, byte_len: usize) -> i64 {
        if byte_len < 8 {
            return 0;
        }
        self.surfaces[0].committed = true;
        self.wire_messages_processed = self.wire_messages_processed.saturating_add(1);
        1
    }

    pub fn composite_surface(&self, s_idx: usize, fb: Framebuffer) {
        self.composite_surface_inner(s_idx, fb, false);
    }

    pub fn composite_all_surfaces(&self, fb: Framebuffer) {
        if !fb.is_present() {
            return;
        }
        let mut order = [0usize; MAX_SHM_SURFACES];
        let mut count = 0usize;
        let mut i = 0usize;
        while i < MAX_SHM_SURFACES {
            let s = &self.surfaces[i];
            if s.active && s.committed && !s.minimized {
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
                if zb < za {
                    order.swap(a, b);
                }
                b += 1;
            }
            a += 1;
        }
        let mut k = 0usize;
        while k < count {
            self.composite_surface_inner(order[k], fb, true);
            k += 1;
        }
    }

    fn composite_surface_inner(&self, s_idx: usize, fb: Framebuffer, fill_term_interior: bool) {
        if s_idx >= MAX_SHM_SURFACES
            || !self.surfaces[s_idx].active
            || !self.surfaces[s_idx].committed
            || self.surfaces[s_idx].minimized
        {
            return;
        }
        let s = &self.surfaces[s_idx];
        if s.is_terminal {
            let (wx, wy, ww, wh) = self.terminal_window_bounds(fb);
            desktop::render_terminal_window_at(
                fb,
                wx,
                wy,
                ww,
                wh,
                s.title_str(),
                s.surface_id,
                s.focused,
                fill_term_interior,
            );
            return;
        }

        if s.virt_addr == 0 || s.width == 0 || s.height == 0 {
            return;
        }
        let base = fb.draw_target_base();
        if base == 0 {
            return;
        }

        let Some((wx, wy, ww, wh)) = self.surface_window_bounds(s_idx, fb) else {
            return;
        };
        let content_w = ww.saturating_sub(4);
        let content_h = wh.saturating_sub(28);
        desktop::render_wayland_window_chrome(
            fb,
            wx,
            wy,
            content_w,
            content_h,
            s.title_str(),
            s.surface_id,
            s.focused,
        );

        let bpp = fb.bytes_per_pixel() as usize;
        let dst_stride = (fb.stride_pixels as usize).saturating_mul(bpp);
        let src_stride = s.stride_bytes as usize;
        let encoding = ShmPixelEncoding::from_wl_shm_format(s.format);
        let src_bpp = encoding.bytes_per_pixel() as usize;
        let desktop_h = fb.height.saturating_sub(desktop::DOCK_BAR_H);
        let is_bgr = fb.format == 1;

        let content_x = wx + 2;
        let content_y = wy + 26;
        let clip_w = content_w.min(fb.width.saturating_sub(content_x));
        let clip_h = content_h.min(desktop_h.saturating_sub(content_y));

        let mut sy = 0u32;
        while sy < clip_h {
            let dy = content_y + sy;
            let Some(row_stride_off) = (sy as u64).checked_mul(src_stride as u64) else {
                break;
            };
            let Some(row_rel_off) = (s.buffer_offset as u64).checked_add(row_stride_off) else {
                break;
            };
            let Some(row_bytes) = (clip_w as u64).checked_mul(src_bpp as u64) else {
                break;
            };
            let Some(row_end) = row_rel_off.checked_add(row_bytes) else {
                break;
            };
            if row_end > s.buf_size_bytes {
                break;
            }
            let Some(row_src_u64) = s.virt_addr.checked_add(row_rel_off) else {
                break;
            };
            let row_src = row_src_u64 as usize;
            let row_dst = base
                .saturating_add((dy as usize).saturating_mul(dst_stride))
                .saturating_add((content_x as usize).saturating_mul(bpp));

            let mut col = 0usize;
            while col < clip_w as usize {
                // SAFETY: `row_end <= s.buf_size_bytes` and `col < clip_w` guarantee every
                // pixel read stays strictly inside the surface's mapped local backing buffer.
                let (r, g, b, a) = unsafe {
                    match encoding {
                        ShmPixelEncoding::Argb8888 => {
                            let p = core::ptr::read((row_src + col * 4) as *const u32);
                            ((p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF, (p >> 24) & 0xFF)
                        }
                        ShmPixelEncoding::Xrgb8888 => {
                            let p = core::ptr::read((row_src + col * 4) as *const u32);
                            ((p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF, 255)
                        }
                        ShmPixelEncoding::Abgr8888 => {
                            let p = core::ptr::read((row_src + col * 4) as *const u32);
                            (p & 0xFF, (p >> 8) & 0xFF, (p >> 16) & 0xFF, (p >> 24) & 0xFF)
                        }
                        ShmPixelEncoding::Xbgr8888 => {
                            let p = core::ptr::read((row_src + col * 4) as *const u32);
                            (p & 0xFF, (p >> 8) & 0xFF, (p >> 16) & 0xFF, 255)
                        }
                        ShmPixelEncoding::Rgb565 => {
                            let v = core::ptr::read((row_src + col * 2) as *const u16) as u32;
                            let r5 = (v >> 11) & 0x1F;
                            let g6 = (v >> 5) & 0x3F;
                            let b5 = v & 0x1F;
                            (
                                (r5 << 3) | (r5 >> 2),
                                (g6 << 2) | (g6 >> 4),
                                (b5 << 3) | (b5 >> 2),
                                255,
                            )
                        }
                        ShmPixelEncoding::Rgb888 => {
                            let p = (row_src + col * 3) as *const u8;
                            (
                                core::ptr::read(p) as u32,
                                core::ptr::read(p.add(1)) as u32,
                                core::ptr::read(p.add(2)) as u32,
                                255,
                            )
                        }
                        ShmPixelEncoding::Bgr888 => {
                            let p = (row_src + col * 3) as *const u8;
                            (
                                core::ptr::read(p.add(2)) as u32,
                                core::ptr::read(p.add(1)) as u32,
                                core::ptr::read(p) as u32,
                                255,
                            )
                        }
                    }
                };
                if a != 0 {
                    let dst_px = if a >= 255 {
                        0
                    } else if bpp == 4 {
                        // SAFETY: `content_x + col < fb.width` and `dy < fb.height` inside validated `fb`.
                        unsafe { core::ptr::read((row_dst + col * 4) as *const u32) }
                    } else {
                        // SAFETY: `content_x + col < fb.width` and `dy < fb.height` inside 24-bit `fb`.
                        unsafe {
                            let p = (row_dst + col * 3) as *const u8;
                            u32::from_le_bytes([
                                core::ptr::read(p),
                                core::ptr::read(p.add(1)),
                                core::ptr::read(p.add(2)),
                                0,
                            ])
                        }
                    };
                    let out_px = desktop::blend_rgba_to_fb(dst_px, r, g, b, a, is_bgr);
                    desktop::write_shadow_px(row_dst, col as u32, bpp, out_px);
                }
                col += 1;
            }
            sy += 1;
        }
    }
}
