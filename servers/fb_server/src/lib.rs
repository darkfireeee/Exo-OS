#![no_std]

//! # exo-fb-server — Stratum 1 Framebuffer MMIO Guardian & Emergency Display Server (Endpoint `20`)
//!
//! Coordinates framebuffer MMIO scanout, RAM shadow compositing, typed `SurfaceGrant`
//! lifecycle, and emergency VT100 fallback rendering without heap allocation.

pub use exo_font as shared_font;

pub mod cursor;
pub mod desktop;
pub mod framebuffer;
pub mod protocol;
pub mod surface_table;
pub mod vt_console;

use exo_syscall_abi as syscall;

use desktop::{DesktopState, DOCK_BAR_H};
use framebuffer::Framebuffer;
use protocol::{
    reply_error, reply_ok, validate_reply_endpoint, FB_MSG_HEARTBEAT, FB_MSG_STATS,
    FB_REQ_HEADER_SIZE,
};
use surface_table::{is_console_service_class, KernelSurfaceOps, SurfaceOps, SurfaceTable};
use vt_console::Console;

/// Authenticated caller context passed into `dispatch_request_with`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispatchContext {
    pub sender_pid: u32,
    pub sender_class: u8,
    pub sender_restrictions: u32,
    pub self_pid: u32,
}

/// Read-only aggregate telemetry snapshot of `fb_server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbStatsSnapshot {
    pub active_surfaces: u32,
    pub root_compositor_active: bool,
    pub fb_present: bool,
    pub gpu_hw_active: bool,
    pub wire_messages_processed: u64,
    pub total_allocated_bytes: u64,
    pub denied_requests: u32,
}

/// Self-contained Stratum 1 display service state (no hidden global `UnsafeCell` aliasing).
pub struct FbService {
    pub surfaces: SurfaceTable,
    pub console: Console,
    pub desktop: DesktopState,
    denied_requests: u32,
    gpu_hw_active: bool,
}

#[inline]
pub fn is_root_compositor_caller(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER | syscall::SVC_EXO_COMPOSITOR
        )
}

#[inline]
pub fn is_surface_client_caller(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER
                | syscall::SVC_EXO_COMPOSITOR
                | syscall::SVC_EXOSH
                | syscall::SVC_TTY_SERVER
                | syscall::SVC_EXO_SHIELD
        )
}

/// Exact inbound peers of `FbServer` in `kernel/src/security/ipc_policy.rs` and
/// `servers/ipc_router/src/exocordon.rs`.
#[inline]
pub fn is_display_info_peer(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER
                | syscall::SVC_EXO_SHIELD
                | syscall::SVC_TTY_SERVER
                | syscall::SVC_FB_SERVER
                | syscall::SVC_EXOSH
                | syscall::SVC_EXO_COMPOSITOR
                | syscall::SVC_DEVICE_SERVER
                | syscall::SVC_INPUT_SERVER
                | syscall::SVC_VIRTIO_DRIVER
        )
}

impl FbService {
    pub const fn new() -> Self {
        Self {
            surfaces: SurfaceTable::new(),
            console: Console::new(),
            desktop: DesktopState::new(),
            denied_requests: 0,
            gpu_hw_active: false,
        }
    }

    pub fn record_denied(&mut self) {
        self.denied_requests = self.denied_requests.saturating_add(1);
    }

    pub fn set_gpu_hw_active(&mut self, active: bool) {
        self.gpu_hw_active = active;
    }

    pub fn configure_framebuffer(&mut self, fb: Framebuffer) {
        self.console
            .configure(fb, &mut self.surfaces, &self.desktop);
    }

    pub fn stats_snapshot(&self) -> FbStatsSnapshot {
        FbStatsSnapshot {
            active_surfaces: self.surfaces.active_surface_count(),
            root_compositor_active: self.surfaces.has_active_root_compositor(),
            fb_present: self.console.fb.is_present(),
            gpu_hw_active: self.gpu_hw_active,
            wire_messages_processed: self.surfaces.wire_messages_processed,
            total_allocated_bytes: self.surfaces.total_allocated_bytes(),
            denied_requests: self.denied_requests,
        }
    }

    pub fn render_all_layers(&mut self) {
        let fb = self.console.fb;
        if !fb.is_present() {
            return;
        }
        desktop::render_desktop_base_with_wayland(fb, &self.surfaces);
        self.console.redraw_all(fb, &mut self.surfaces);
        self.desktop.render_active_overlay(fb);
        if self.surfaces.kickoff_open && fb.height > DOCK_BAR_H + 260 && fb.width > 380 {
            desktop::render_kickoff_menu(
                fb,
                self.surfaces.selected_category,
                self.surfaces.selected_app,
            );
        }
        desktop::render_bottom_panel_with_wayland(fb, &self.surfaces);
    }

    pub fn render_band_layers(&mut self, y0: u32, y1: u32) {
        let fb = self.console.fb;
        if !fb.is_present() {
            return;
        }
        let desktop_h = fb.height.saturating_sub(DOCK_BAR_H);
        let by0 = y0.min(desktop_h);
        let by1 = y1.min(desktop_h);
        if by0 < by1 {
            desktop::render_wallpaper_rect(fb, 0, by0, fb.width, by1 - by0);
        }
        self.surfaces.composite_all_surfaces(fb);
        self.console.redraw_all(fb, &mut self.surfaces);
        self.desktop.render_active_overlay(fb);
        if self.surfaces.kickoff_open && fb.height > DOCK_BAR_H + 260 && fb.width > 380 {
            desktop::render_kickoff_menu(
                fb,
                self.surfaces.selected_category,
                self.surfaces.selected_app,
            );
        }
        if y1 > desktop_h {
            desktop::render_bottom_panel_with_wayland(fb, &self.surfaces);
        }
    }
}

impl Default for FbService {
    fn default() -> Self {
        Self::new()
    }
}

/// Dispatches an authenticated `FbRequest` against `service` using `ops`.
///
/// Global security invariants enforced before any handler executes:
/// 1. Rejects unauthenticated `sender_pid == 0` (`EACCES`).
/// 2. Rejects forged cross-PID `reply_endpoint` values (`EPERM`).
/// 3. Rejects `EXO_RESTRICT_SANDBOX_FULL` on ALL opcodes including heartbeat (`EPERM`).
/// 4. Rejects `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on ALL non-heartbeat opcodes (`EPERM`).
pub fn dispatch_request_with<O: SurfaceOps>(
    service: &mut FbService,
    ops: &mut O,
    ctx: DispatchContext,
    req: &syscall::FbRequest,
    received_bytes: usize,
) -> syscall::FbReply {
    if ctx.sender_pid == 0 {
        service.record_denied();
        return reply_error(syscall::EACCES);
    }

    if !validate_reply_endpoint(ctx.sender_pid, req.reply_endpoint) {
        service.record_denied();
        return reply_error(syscall::EPERM);
    }

    if (ctx.sender_restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
        service.record_denied();
        return reply_error(syscall::EPERM);
    }

    if req.msg_type == FB_MSG_HEARTBEAT {
        let stats = service.stats_snapshot();
        let flags = (stats.fb_present as u32)
            | ((stats.root_compositor_active as u32) << 1)
            | ((stats.gpu_hw_active as u32) << 2);
        return syscall::FbReply {
            status: 0,
            len: stats.active_surfaces,
            _pad: flags,
        };
    }

    if (ctx.sender_restrictions & syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0 {
        service.record_denied();
        return reply_error(syscall::EPERM);
    }

    let available_data = received_bytes
        .saturating_sub(FB_REQ_HEADER_SIZE)
        .min(syscall::FB_TEXT_MAX);

    match req.msg_type {
        FB_MSG_STATS => {
            let allowed = ctx.sender_pid == 1
                || matches!(
                    ctx.sender_class,
                    syscall::SVC_INIT_SERVER
                        | syscall::SVC_EXO_SHIELD
                        | syscall::SVC_EXO_COMPOSITOR
                );
            if !allowed {
                service.record_denied();
                return reply_error(syscall::EPERM);
            }
            let s = service.stats_snapshot();
            let packed_status = ((s.active_surfaces as u64) & 0xFFFF)
                | ((s.root_compositor_active as u64) << 16)
                | ((s.fb_present as u64) << 17)
                | ((s.gpu_hw_active as u64) << 18)
                | ((s.wire_messages_processed & 0x7FFF_FFFF) << 32);
            let alloc_kib = (s.total_allocated_bytes / 1024).min(u32::MAX as u64) as u32;
            syscall::FbReply {
                status: packed_status as i64,
                len: s.denied_requests,
                _pad: alloc_kib,
            }
        }
        syscall::FB_MSG_WRITE => {
            if !is_console_service_class(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return reply_error(syscall::EACCES);
            }
            let n = (req.a as usize).min(available_data);
            if !service.surfaces.has_active_root_compositor() {
                service
                    .console
                    .write_all_no_cursor(&req.data[..n], &mut service.surfaces, &service.desktop);
            }
            syscall::FbReply {
                status: 0,
                len: n as u32,
                _pad: 0,
            }
        }
        syscall::FB_MSG_CLEAR => {
            if !is_console_service_class(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return reply_error(syscall::EACCES);
            }
            if !service.surfaces.has_active_root_compositor() {
                service.console.clear(&mut service.surfaces, &service.desktop);
            }
            reply_ok()
        }
        syscall::FB_MSG_SCROLL => {
            if !is_console_service_class(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return reply_error(syscall::EACCES);
            }
            if !service.surfaces.has_active_root_compositor() {
                service.console.scroll_lines(req.a as u32, &service.surfaces);
            }
            reply_ok()
        }
        syscall::FB_MSG_SET_CURSOR => {
            if !is_console_service_class(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return reply_error(syscall::EACCES);
            }
            if !service.surfaces.has_active_root_compositor() {
                if service.console.cursor_drawn {
                    service.console.draw_cursor(false, &service.surfaces);
                }
                service.console.col = (req.a as u32).min(service.console.cols.saturating_sub(1));
                service.console.row =
                    ((req.b & 0xffff_ffff) as u32).min(service.console.rows.saturating_sub(1));
                service.console.cursor_visible = req.b & (1u64 << 63) != 0;
            }
            reply_ok()
        }
        syscall::DISPLAY_OP_GET_INFO => {
            if !is_display_info_peer(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return reply_error(syscall::EPERM);
            }
            let fb = service.console.fb;
            if !fb.is_present() {
                return reply_error(syscall::ENODEV);
            }
            let gpu_flag = if service.gpu_hw_active { 1u32 << 31 } else { 0 };
            syscall::FbReply {
                status: ((fb.width as i64) << 32) | (fb.height as i64),
                len: fb.bpp,
                _pad: (fb.format & 0x7FFF_FFFF) | gpu_flag,
            }
        }
        syscall::DISPLAY_OP_CREATE_SURFACE => {
            let is_root = (req.a & syscall::DISPLAY_SURFACE_FLAG_ROOT_DESKTOP) != 0;
            // Reject undefined high flag bits in `req.a` or `req.b`.
            if ((req.a & !syscall::DISPLAY_SURFACE_FLAG_ROOT_DESKTOP) >> 32) != 0
                || (req.b >> 32) != 0
            {
                return reply_error(syscall::EINVAL);
            }
            if is_root {
                if !is_root_compositor_caller(ctx.sender_pid, ctx.sender_class) {
                    service.record_denied();
                    return reply_error(syscall::EPERM);
                }
            } else if !is_surface_client_caller(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return reply_error(syscall::EPERM);
            }
            let w = (req.a & 0xFFFF_FFFF) as u32;
            let h = (req.b & 0xFFFF_FFFF) as u32;
            let res = if is_root {
                service
                    .surfaces
                    .alloc_root_surface_with(ops, ctx.sender_pid, w, h)
            } else {
                let exempt = is_root_compositor_caller(ctx.sender_pid, ctx.sender_class);
                service
                    .surfaces
                    .alloc_surface_with(ops, ctx.sender_pid, w, h, exempt)
            };
            match res {
                Ok(idx) => {
                    let s = service.surfaces.surfaces[idx];
                    let return_addr = if s.shm_handle != 0 {
                        s.shm_handle
                    } else {
                        s.virt_addr
                    };
                    syscall::FbReply {
                        status: return_addr as i64,
                        len: s.surface_id,
                        _pad: s.stride_bytes,
                    }
                }
                Err(err) => reply_error(err),
            }
        }
        syscall::DISPLAY_OP_DESTROY_SURFACE => {
            match service.surfaces.destroy_surface_with(
                ops,
                req.a as u32,
                ctx.sender_pid,
                ctx.sender_class,
            ) {
                Ok(()) => reply_ok(),
                Err(err) => {
                    if err == syscall::EPERM || err == syscall::EACCES {
                        service.record_denied();
                    }
                    reply_error(err)
                }
            }
        }
        syscall::DISPLAY_OP_COMMIT_DAMAGE | syscall::DISPLAY_OP_FLIP => {
            let target_surface_id = if (req.a >> 32) != 0 {
                (req.a >> 32) as u32
            } else {
                req.a as u32
            };
            let rect = syscall::DamageRect {
                x: (req.a & 0xFFFF) as u32,
                y: ((req.a >> 16) & 0xFFFF) as u32,
                width: (req.b & 0xFFFF) as u32,
                height: ((req.b >> 16) & 0xFFFF) as u32,
            };
            let fb = service.console.fb;
            let wire_cnt = service.surfaces.wire_messages_processed;
            let surf_cnt = service.surfaces.active_surface_count();
            service.desktop.set_wayland_stats(wire_cnt, surf_cnt);
            match service.surfaces.commit_surface_damage_with(
                ops,
                target_surface_id,
                ctx.sender_pid,
                ctx.sender_class,
                rect,
                fb,
            ) {
                Ok((y_min, y_max)) => {
                    if service.surfaces.has_active_root_compositor() {
                        let x0 = rect.x.min(fb.width);
                        let x1 = if rect.width == 0 {
                            fb.width
                        } else {
                            rect.x.saturating_add(rect.width).min(fb.width)
                        };
                        service.console.mark_dirty_rect(
                            x0,
                            y_min.min(fb.height),
                            x1,
                            y_max.min(fb.height),
                        );
                    } else {
                        service.render_band_layers(y_min, y_max);
                        service
                            .console
                            .mark_dirty_rows(y_min.min(fb.height), y_max.min(fb.height));
                    }
                    reply_ok()
                }
                Err(err) => {
                    if err == syscall::EACCES || err == syscall::EPERM {
                        service.record_denied();
                    }
                    reply_error(err)
                }
            }
        }
        syscall::DISPLAY_OP_MOVE_WINDOW => {
            if !is_root_compositor_caller(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return reply_error(syscall::EPERM);
            }
            if req.a > u32::MAX as u64 || req.b > u32::MAX as u64 {
                return reply_error(syscall::EINVAL);
            }
            reply_ok()
        }
        syscall::DISPLAY_OP_WAYLAND_WIRE => {
            if !is_console_service_class(ctx.sender_pid, ctx.sender_class) {
                service.record_denied();
                return reply_error(syscall::EPERM);
            }
            let raw_len = if req.a != 0 { req.a } else { req.b };
            let n = (raw_len as usize).min(available_data);
            let count = service.surfaces.acknowledge_terminal_wire(n);
            let wire_cnt = service.surfaces.wire_messages_processed;
            let surf_cnt = service.surfaces.active_surface_count();
            service.desktop.set_wayland_stats(wire_cnt, surf_cnt);
            syscall::FbReply {
                status: count,
                len: n as u32,
                _pad: 0,
            }
        }
        syscall::DISPLAY_OP_SET_BRIGHTNESS => reply_error(syscall::ENOSYS),
        _ => reply_error(syscall::EINVAL),
    }
}

/// Live bare-metal dispatch helper backed by `KernelSurfaceOps`.
pub fn dispatch_request(
    service: &mut FbService,
    ctx: DispatchContext,
    req: &syscall::FbRequest,
    received_bytes: usize,
) -> syscall::FbReply {
    let mut ops = KernelSurfaceOps;
    dispatch_request_with(service, &mut ops, ctx, req, received_bytes)
}
