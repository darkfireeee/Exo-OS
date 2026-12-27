#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

//! # `fb_server` — Stratum 1 Framebuffer MMIO Guardian & Emergency Display Server (Endpoint `20`)
//!
//! Full Wayland wire & `/run/user/wayland-0` socket serving live exclusively in Stratum 2
//! (`servers/exo_compositor`). This binary wraps `exo_fb_server::FbService` in a
//! single-threaded event loop with atomic shadow-buffer scanout and bounded IPC replies.

#[cfg(target_os = "none")]
use core::cell::UnsafeCell;
#[cfg(target_os = "none")]
use exo_fb_server::cursor::MouseState;
#[cfg(target_os = "none")]
use exo_fb_server::desktop::{self, DockOverlay, KickoffAction, DOCK_BAR_H};
#[cfg(target_os = "none")]
use exo_fb_server::framebuffer::{self, Framebuffer};
#[cfg(target_os = "none")]
use exo_fb_server::protocol::{
    current_pid, recv_request, recv_request_nb, send_fb_reply, validate_reply_endpoint,
};
#[cfg(target_os = "none")]
use exo_fb_server::surface_table::{KernelSurfaceOps, UiAction};
#[cfg(target_os = "none")]
use exo_fb_server::{dispatch_request, DispatchContext, FbService};
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;

#[cfg(target_os = "none")]
const BATCH_DRAIN_MAX: usize = 64;

#[cfg(target_os = "none")]
struct FbServiceCell(UnsafeCell<FbService>);

// SAFETY: INVARIANT: `fb_server` is strictly single-threaded (no thread creation or ISR);
// all `UnsafeCell` access to `FB_SERVICE` is serialized on the main event loop.
#[cfg(target_os = "none")]
unsafe impl Sync for FbServiceCell {}

#[cfg(target_os = "none")]
static FB_SERVICE: FbServiceCell = FbServiceCell(UnsafeCell::new(FbService::new()));

#[cfg(target_os = "none")]
#[inline]
fn service_mut() -> &'static mut FbService {
    // SAFETY: Single-threaded server invariant — only `_start` and its synchronous callees
    // obtain a mutable reference, and never recursively.
    unsafe { &mut *FB_SERVICE.0.get() }
}

#[cfg(target_os = "none")]
fn exit_failed() -> ! {
    // SAFETY: Terminates this process with exit code 127 so `init_server` detects and respawns it.
    unsafe {
        let _ = syscall::syscall1(syscall::SYS_EXIT, 127);
        let _ = syscall::syscall1(syscall::SYS_EXIT_GROUP, 127);
    }
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(target_os = "none")]
fn map_framebuffer(svc: &mut FbService) -> bool {
    let mut info = syscall::FramebufferInfoWire::default();
    // SAFETY: `info` is a valid mutable stack buffer for `SYS_FRAMEBUFFER_INFO`.
    let info_rc = unsafe {
        syscall::syscall1(
            syscall::SYS_FRAMEBUFFER_INFO,
            &mut info as *mut syscall::FramebufferInfoWire as u64,
        )
    };
    if info_rc < 0
        || info.phys_addr == 0
        || info.width == 0
        || info.height == 0
        || info.size_bytes == 0
    {
        syscall::boot_log(b"fb_server: framebuffer_info invalid\n");
        return false;
    }
    // SAFETY: `info.phys_addr` and `info.size_bytes` were attested and claimed by `SYS_FRAMEBUFFER_INFO`.
    let virt = unsafe { syscall::syscall2(syscall::SYS_MMIO_MAP, info.phys_addr, info.size_bytes) };
    if virt <= 0 {
        syscall::boot_log(b"fb_server: mmio_map failed\n");
        return false;
    }
    // SAFETY: Private anonymous RW shadow buffer sized to `info.size_bytes`.
    let shadow_rc = unsafe {
        syscall::syscall6(
            syscall::SYS_MMAP,
            0,
            info.size_bytes,
            3,    // PROT_READ | PROT_WRITE
            0x22, // MAP_PRIVATE | MAP_ANONYMOUS
            u64::MAX,
            0,
        )
    };
    let shadow_addr = if shadow_rc > 0 {
        syscall::boot_log(b"fb_server: shadow buffer mapped\n");
        shadow_rc as u64
    } else {
        syscall::boot_log(b"fb_server: shadow buffer unavailable, using direct mmio\n");
        0
    };
    let fb = Framebuffer {
        virt_addr: virt as u64,
        shadow_addr,
        width: info.width,
        height: info.height,
        stride_pixels: info.stride_pixels,
        bpp: info.bpp,
        format: info.format,
        size_bytes: info.size_bytes,
    };
    if !fb.is_present() {
        syscall::boot_log(b"fb_server: framebuffer geometry failed bounds check\n");
        return false;
    }
    svc.configure_framebuffer(fb);
    true
}

#[cfg(target_os = "none")]
fn register_input_stream(self_pid: u32) -> Option<u64> {
    if self_pid == 0 {
        return None;
    }
    let endpoint = ((self_pid as u64) << 32) | 1;
    let name = b"fb_server_input";
    // SAFETY: `name` is a valid static byte slice and `endpoint` encodes `self_pid`.
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            endpoint,
        )
    };
    if rc < 0 && rc != syscall::EEXIST {
        return None;
    }
    let req = syscall::InputRequest {
        sender_pid: self_pid,
        msg_type: syscall::INPUT_MSG_ATTACH,
        reply_endpoint: endpoint,
        event: syscall::InputEventWire::default(),
    };
    let send_flags = syscall::ipc_send_timeout_flags(20);
    // SAFETY: `req` is a valid stack-allocated `InputRequest` sent with a bounded timeout.
    let send_rc = unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            syscall::INPUT_SERVER_ENDPOINT,
            &req as *const syscall::InputRequest as u64,
            core::mem::size_of::<syscall::InputRequest>() as u64,
            send_flags,
            0,
            0,
        )
    };
    if send_rc < 0 {
        return None;
    }
    Some(endpoint)
}

#[cfg(target_os = "none")]
fn push_keyboard_bytes(self_pid: u32, bytes: &[u8]) {
    let send_flags = syscall::ipc_send_timeout_flags(4);
    for &b in bytes {
        let ev = syscall::InputEventWire {
            device: syscall::INPUT_DEVICE_KEYBOARD,
            state: syscall::INPUT_KEY_PRESSED,
            code: 0,
            value: 1,
            ascii: b,
            modifiers: 0,
            _pad: [0; 4],
        };
        let req = syscall::InputRequest {
            sender_pid: self_pid,
            msg_type: syscall::INPUT_MSG_PUSH,
            reply_endpoint: 0,
            event: ev,
        };
        // SAFETY: `req` is a valid stack-allocated `InputRequest` sent with a bounded timeout.
        let _ = unsafe {
            syscall::syscall6(
                syscall::SYS_IPC_SEND,
                syscall::INPUT_SERVER_ENDPOINT,
                &req as *const syscall::InputRequest as u64,
                core::mem::size_of::<syscall::InputRequest>() as u64,
                send_flags,
                0,
                0,
            )
        };
    }
}

#[cfg(target_os = "none")]
fn compositor_repaint(svc: &mut FbService, mouse: &mut MouseState, y0: u32, y1: u32, full: bool) {
    let fb = svc.console.fb;
    if !fb.is_present() {
        return;
    }
    if mouse.drawn {
        mouse.restore_background(fb);
    }
    if full {
        svc.render_all_layers();
    } else {
        svc.render_band_layers(y0, y1);
    }
    svc.console
        .mark_dirty_rows(y0.min(fb.height), y1.min(fb.height));
    svc.console.flush_damage();
    mouse.draw_cursor(fb);
}

#[cfg(target_os = "none")]
fn execute_kickoff_action(
    self_pid: u32,
    svc: &mut FbService,
    action: KickoffAction,
    mouse: &mut MouseState,
) {
    let fb_h = svc.console.fb.height;
    match action {
        KickoffAction::OpenTerminal => {
            svc.surfaces.focus_surface(0);
            compositor_repaint(svc, mouse, 0, fb_h, true);
        }
        KickoffAction::RunCmd(cmd) => {
            svc.surfaces.focus_surface(0);
            compositor_repaint(svc, mouse, 0, fb_h, true);
            push_keyboard_bytes(self_pid, cmd);
        }
        KickoffAction::ToggleOverlay(ov) => {
            svc.desktop.toggle_overlay(ov);
            compositor_repaint(svc, mouse, 0, fb_h, true);
        }
        KickoffAction::ClearTerminal => {
            svc.surfaces.focus_surface(0);
            compositor_repaint(svc, mouse, 0, fb_h, true);
            push_keyboard_bytes(self_pid, b"clear\n");
        }
        KickoffAction::CloseMenu => {
            compositor_repaint(svc, mouse, 0, fb_h, true);
        }
        KickoffAction::Reboot => {
            svc.surfaces.focus_surface(0);
            compositor_repaint(svc, mouse, 0, fb_h, true);
            push_keyboard_bytes(self_pid, b"reboot\n");
        }
        KickoffAction::Shutdown => {
            svc.surfaces.focus_surface(0);
            compositor_repaint(svc, mouse, 0, fb_h, true);
            push_keyboard_bytes(self_pid, b"shutdown\n");
        }
    }
}

#[cfg(target_os = "none")]
fn drain_mouse_events(self_pid: u32, endpoint: u64, svc: &mut FbService, mouse: &mut MouseState) {
    let fb = svc.console.fb;
    let mut ops = KernelSurfaceOps;
    let mut drained = 0usize;
    let mut total_dx: i16 = 0;
    let mut total_dy: i16 = 0;
    while drained < 64 {
        let mut reply = syscall::InputReply::default();
        // SAFETY: `reply` is a valid mutable stack buffer for `SYS_EXO_IPC_RECV_NB`.
        let rc = unsafe {
            syscall::syscall4(
                syscall::SYS_EXO_IPC_RECV_NB,
                endpoint,
                &mut reply as *mut syscall::InputReply as u64,
                core::mem::size_of::<syscall::InputReply>() as u64,
                0,
            )
        };
        if rc < core::mem::size_of::<syscall::InputReply>() as i64 {
            break;
        }
        if reply.status == 0 && reply.event.device == syscall::INPUT_DEVICE_MOUSE {
            if svc.surfaces.has_active_root_compositor() {
                drained += 1;
                continue;
            }
            match reply.event.code {
                0x0110 => total_dx = total_dx.saturating_add(reply.event.value),
                0x0111 => total_dy = total_dy.saturating_add(reply.event.value),
                0 => {
                    total_dx = total_dx.saturating_add(reply.event.value);
                    total_dy = total_dy.saturating_add((reply.event.ascii as i8) as i16);
                }
                0x0100 | 1 => {
                    let pressed = reply.event.value != 0;
                    let was_pressed = mouse.left_button;
                    mouse.left_button = pressed;
                    if pressed && !was_pressed {
                        if total_dx != 0 || total_dy != 0 {
                            mouse.update_position(total_dx, total_dy, fb);
                            total_dx = 0;
                            total_dy = 0;
                        }
                        let (hud_hit, hud_copy) =
                            svc.desktop.handle_mouse_click_with_copy(mouse.x, mouse.y, fb);
                        if hud_hit {
                            if let Some(txt) = hud_copy {
                                mouse.set_clipboard(txt, &mut svc.desktop);
                            }
                            compositor_repaint(svc, mouse, 0, fb.height, true);
                        } else {
                            match svc.surfaces.handle_pointer_press_with(
                                &mut ops,
                                mouse.x,
                                mouse.y,
                                fb,
                            ) {
                                UiAction::Redraw(y0, y1) => {
                                    compositor_repaint(svc, mouse, y0, y1, true);
                                }
                                UiAction::Kickoff(act) => {
                                    execute_kickoff_action(self_pid, svc, act, mouse);
                                }
                                UiAction::StartDrag {
                                    surf_idx,
                                    off_x,
                                    off_y,
                                } => {
                                    mouse.drag_surface = Some((surf_idx, off_x, off_y));
                                    compositor_repaint(svc, mouse, 0, fb.height, true);
                                }
                                UiAction::StartResize {
                                    surf_idx,
                                    start_mx,
                                    start_my,
                                    orig_w,
                                    orig_h,
                                } => {
                                    mouse.resize_surface =
                                        Some((surf_idx, start_mx, start_my, orig_w, orig_h));
                                    compositor_repaint(svc, mouse, 0, fb.height, true);
                                }
                                UiAction::StartTermSelect { .. } => {
                                    let old_sel = svc.console.normalized_selection();
                                    svc.console.sel_start = None;
                                    svc.console.sel_end = None;
                                    if let Some((a, b)) = old_sel {
                                        if mouse.drawn {
                                            mouse.restore_background(fb);
                                        }
                                        svc.console.redraw_cell_rows(fb, &svc.surfaces, a.1, b.1);
                                        svc.console.flush_damage();
                                        mouse.draw_cursor(fb);
                                    }
                                    if let Some(cell) = svc.console.pixel_to_cell(mouse.x, mouse.y)
                                    {
                                        mouse.selecting_text = true;
                                        svc.console.sel_start = Some(cell);
                                        svc.console.sel_end = Some(cell);
                                    }
                                }
                                UiAction::ClientPointer { .. } => {
                                    compositor_repaint(svc, mouse, 0, fb.height, true);
                                }
                                UiAction::None => {}
                            }
                        }
                    } else if !pressed && was_pressed {
                        if total_dx != 0 || total_dy != 0 {
                            mouse.update_position(total_dx, total_dy, fb);
                            total_dx = 0;
                            total_dy = 0;
                        }
                        if mouse.drag_surface.is_some() || mouse.resize_surface.is_some() {
                            mouse.drag_surface = None;
                            mouse.resize_surface = None;
                        }
                        if mouse.selecting_text {
                            mouse.selecting_text = false;
                            let prev_sel = svc.console.sel_end;
                            let cur = svc.console.pixel_to_cell_clamped(mouse.x, mouse.y);
                            if Some(cur) != prev_sel {
                                let anchor = svc.console.sel_start.unwrap_or(cur);
                                let old_c = prev_sel.unwrap_or(cur);
                                let r0 = anchor.1.min(old_c.1).min(cur.1);
                                let r1 = anchor.1.max(old_c.1).max(cur.1);
                                svc.console.sel_end = Some(cur);
                                if mouse.drawn {
                                    mouse.restore_background(fb);
                                }
                                svc.console.redraw_cell_rows(fb, &svc.surfaces, r0, r1);
                                svc.console.flush_damage();
                                mouse.draw_cursor(fb);
                            }
                            if svc.console.has_active_selection() {
                                let mut clip_tmp = [0u8; 4096];
                                let n = svc.console.extract_selection(&mut clip_tmp);
                                mouse.set_clipboard(&clip_tmp[..n], &mut svc.desktop);
                            }
                        }
                    }
                }
                0x0101 | 0x0102 => {
                    let pressed = reply.event.value != 0;
                    let is_right = reply.event.code == 0x0101;
                    let was = if is_right {
                        mouse.right_button
                    } else {
                        mouse.middle_button
                    };
                    if is_right {
                        mouse.right_button = pressed;
                    } else {
                        mouse.middle_button = pressed;
                    }
                    if pressed && !was && mouse.clipboard_len > 0 {
                        if svc.console.pixel_to_cell(mouse.x, mouse.y).is_some()
                            && !svc.surfaces.surfaces[0].minimized
                        {
                            svc.surfaces.focus_surface(0);
                            svc.console.sel_start = None;
                            svc.console.sel_end = None;
                            compositor_repaint(svc, mouse, 0, fb.height, true);
                            push_keyboard_bytes(self_pid, &mouse.clipboard[..mouse.clipboard_len]);
                        }
                    }
                }
                _ => {}
            }
        }
        drained += 1;
    }

    if total_dx != 0 || total_dy != 0 {
        mouse.update_position(total_dx, total_dy, fb);

        if let Some((s_idx, off_x, off_y)) = mouse.drag_surface {
            if mouse.left_button {
                let old_bounds = svc.surfaces.surface_window_bounds(s_idx, fb);
                let target_x = mouse.x as i32 - off_x;
                let target_y = mouse.y as i32 - off_y;
                svc.surfaces.move_surface(s_idx, target_x, target_y, fb);
                let new_bounds = svc.surfaces.surface_window_bounds(s_idx, fb);
                let (mut y0, mut y1) = match (old_bounds, new_bounds) {
                    (Some((_, oy, _, oh)), Some((_, ny, _, nh))) => (
                        oy.min(ny),
                        oy.saturating_add(oh + 8).max(ny.saturating_add(nh + 8)),
                    ),
                    _ => (0, fb.height),
                };
                y1 = y1.min(fb.height);
                if y0 >= y1 {
                    y0 = 0;
                    y1 = fb.height;
                }
                compositor_repaint(svc, mouse, y0, y1, false);
            } else {
                mouse.drag_surface = None;
            }
        } else if let Some((s_idx, start_mx, start_my, orig_w, orig_h)) = mouse.resize_surface {
            if mouse.left_button {
                let old_bounds = svc.surfaces.surface_window_bounds(s_idx, fb);
                let dw = mouse.x as i32 - start_mx as i32;
                let dh = mouse.y as i32 - start_my as i32;
                let new_w = (orig_w as i32 + dw).max(320) as u32;
                let new_h = (orig_h as i32 + dh).max(180) as u32;
                svc.surfaces.resize_surface(s_idx, new_w, new_h, fb);
                let new_bounds = svc.surfaces.surface_window_bounds(s_idx, fb);
                let (y0, y1) = match (old_bounds, new_bounds) {
                    (Some((_, oy, _, oh)), Some((_, ny, _, nh))) => (
                        oy.min(ny),
                        oy.saturating_add(oh + 8)
                            .max(ny.saturating_add(nh + 8))
                            .min(fb.height),
                    ),
                    _ => (0, fb.height),
                };
                compositor_repaint(svc, mouse, y0, y1, false);
            } else {
                mouse.resize_surface = None;
            }
        } else if mouse.selecting_text && mouse.left_button {
            let cur = svc.console.pixel_to_cell_clamped(mouse.x, mouse.y);
            if Some(cur) != svc.console.sel_end {
                let anchor = svc.console.sel_start.unwrap_or(cur);
                let prev = svc.console.sel_end.unwrap_or(cur);
                let r0 = anchor.1.min(prev.1).min(cur.1);
                let r1 = anchor.1.max(prev.1).max(cur.1);
                svc.console.sel_end = Some(cur);
                if mouse.drawn {
                    mouse.restore_background(fb);
                }
                svc.console.redraw_cell_rows(fb, &svc.surfaces, r0, r1);
                svc.console.flush_damage();
                mouse.draw_cursor(fb);
            }
        }
    }
}

#[cfg(target_os = "none")]
fn process_one_request(
    svc: &mut FbService,
    self_pid: u32,
    req: &syscall::FbRequest,
    received_bytes: usize,
    mouse: &mut MouseState,
    cursor_moved: &mut bool,
    commit_replies: &mut [(u32, u64); BATCH_DRAIN_MAX + 1],
    commit_reply_len: &mut usize,
) {
    if req.msg_type == syscall::DISPLAY_OP_GET_INFO && !framebuffer::virtio_gpu_hw_active() {
        framebuffer::probe_virtio_gpu_status();
        svc.set_gpu_hw_active(framebuffer::virtio_gpu_hw_active());
    }

    let sender_pid = req.sender_pid;
    let ctx = DispatchContext {
        sender_pid,
        sender_class: syscall::peer_service_class(sender_pid),
        sender_restrictions: syscall::peer_restrictions(sender_pid),
        self_pid,
    };

    let reply = dispatch_request(svc, ctx, req, received_bytes);
    let fb = svc.console.fb;
    if fb.is_present() {
        if req.msg_type == syscall::DISPLAY_OP_CREATE_SURFACE
            && (req.a & syscall::DISPLAY_SURFACE_FLAG_ROOT_DESKTOP) != 0
            && reply.status > 0
        {
            mouse.x = fb.width / 2;
            mouse.y = fb.height / 2;
            *cursor_moved = true;
        } else if req.msg_type == syscall::DISPLAY_OP_MOVE_WINDOW
            && reply.status >= 0
            && svc.surfaces.has_active_root_compositor()
        {
            let nx = (req.a as u32).min(fb.width.saturating_sub(1));
            let ny = (req.b as u32).min(fb.height.saturating_sub(1));
            if nx != mouse.x || ny != mouse.y {
                mouse.x = nx;
                mouse.y = ny;
                *cursor_moved = true;
            }
        }
    }

    if !validate_reply_endpoint(sender_pid, req.reply_endpoint) {
        return;
    }

    let is_commit = req.msg_type == syscall::DISPLAY_OP_COMMIT_DAMAGE
        || req.msg_type == syscall::DISPLAY_OP_FLIP;
    if is_commit && reply.status >= 0 && req.reply_endpoint != 0 {
        let mut dup = false;
        let mut ci = 0usize;
        while ci < *commit_reply_len {
            if commit_replies[ci].1 == req.reply_endpoint {
                dup = true;
                break;
            }
            ci += 1;
        }
        if !dup && *commit_reply_len < commit_replies.len() {
            commit_replies[*commit_reply_len] = (sender_pid, req.reply_endpoint);
            *commit_reply_len += 1;
        }
    } else {
        let _ = send_fb_reply(sender_pid, req.reply_endpoint, &reply);
    }
}

#[cfg(target_os = "none")]
#[no_mangle]
pub extern "C" fn _start() -> ! {
    syscall::boot_log(b"fb_server: boot\n");
    let svc = service_mut();
    let _mapped = map_framebuffer(svc);
    let mut mouse = MouseState::new();
    if svc.console.fb.is_present() {
        mouse.x = svc.console.fb.width / 2;
        mouse.y = svc.console.fb.height / 2;
        mouse.draw_cursor(svc.console.fb);
    }
    if !syscall::register_endpoint(b"fb_server", syscall::FB_SERVER_ENDPOINT) {
        syscall::boot_log(b"fb_server: register failed\n");
        exit_failed();
    }
    syscall::boot_log(b"fb_server: registered\n");

    let self_pid = current_pid();
    let mut input_endpoint = register_input_stream(self_pid);
    let mut last_clock_min = desktop::current_rtc_minute();
    let mut req = syscall::FbRequest::zeroed();
    let mut input_watch = syscall::ServerWatch::new(syscall::INPUT_SERVER_ENDPOINT);

    loop {
        if input_watch.has_restarted() {
            input_endpoint = None;
        }
        if input_endpoint.is_none() {
            input_endpoint = register_input_stream(self_pid);
        }
        if let Some(ep) = input_endpoint {
            drain_mouse_events(self_pid, ep, svc, &mut mouse);
        }

        let now_min = desktop::current_rtc_minute();
        if now_min != last_clock_min
            && svc.console.fb.is_present()
            && !svc.surfaces.has_active_root_compositor()
        {
            last_clock_min = now_min;
            let fb = svc.console.fb;
            let dock_y = fb.height.saturating_sub(DOCK_BAR_H);
            if mouse.drawn {
                mouse.restore_background(fb);
            }
            desktop::render_bottom_panel_with_wayland(fb, &svc.surfaces);
            if svc.desktop.active_overlay == DockOverlay::Calendar {
                svc.desktop.render_active_overlay(fb);
                svc.console.mark_dirty_rows(0, fb.height);
            } else {
                svc.console.mark_dirty_rows(dock_y, fb.height);
            }
            svc.console.flush_damage();
            mouse.draw_cursor(fb);
        }

        let first_len = match recv_request(&mut req) {
            Ok(Some(len)) => len,
            Ok(None) | Err(_) => continue,
        };

        let fb = svc.console.fb;
        let old_cursor = mouse.saved_rect();
        if mouse.drawn {
            // Restore cursor background into RAM shadow ONLY (zero MMIO flicker).
            mouse.restore_background_shadow_only(fb);
        }
        let mut cursor_moved = old_cursor.is_none();
        let mut commit_replies = [(0u32, 0u64); BATCH_DRAIN_MAX + 1];
        let mut commit_reply_len = 0usize;

        process_one_request(
            svc,
            self_pid,
            &req,
            first_len,
            &mut mouse,
            &mut cursor_moved,
            &mut commit_replies,
            &mut commit_reply_len,
        );

        let mut batched = 0usize;
        while batched < BATCH_DRAIN_MAX {
            let nb_len = match recv_request_nb(&mut req) {
                Ok(Some(len)) => len,
                Ok(None) | Err(_) => break,
            };
            process_one_request(
                svc,
                self_pid,
                &req,
                nb_len,
                &mut mouse,
                &mut cursor_moved,
                &mut commit_replies,
                &mut commit_reply_len,
            );
            batched += 1;
        }

        if !svc.surfaces.has_active_root_compositor() {
            svc.console.draw_cursor(true, &svc.surfaces);
        }
        let fb_now = svc.console.fb;
        // Composite pointer into RAM shadow BEFORE flushing damage -> single atomic MMIO update.
        let new_cursor = mouse.draw_cursor_shadow_only(fb_now);
        if cursor_moved {
            if let Some((ox, oy, ow, oh)) = old_cursor {
                svc.console
                    .mark_dirty_rect(ox, oy, ox.saturating_add(ow), oy.saturating_add(oh));
            }
            if let Some((nx, ny, nw, nh)) = new_cursor {
                svc.console
                    .mark_dirty_rect(nx, ny, nx.saturating_add(nw), ny.saturating_add(nh));
            }
        }
        svc.console.flush_damage();

        // Acknowledge synchronous COMMIT_DAMAGE strictly AFTER shadow copy + MMIO flush.
        let ack = syscall::FbReply::default();
        let mut ri = 0usize;
        while ri < commit_reply_len {
            let (pid, ep) = commit_replies[ri];
            let _ = send_fb_reply(pid, ep, &ack);
            ri += 1;
        }
    }
}

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
exo_syscall_abi::ring1_nostd_panic_handler!(b"fb_server: PANIC!\n");
