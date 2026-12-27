//! Unit tests of `fb_server`.

use exo_fb_server::framebuffer::Framebuffer;
use exo_fb_server::protocol::{
    validate_reply_endpoint, FB_MSG_HEARTBEAT, FB_MSG_STATS, FB_REQ_HEADER_SIZE,
    MAX_SURFACES_PER_CLIENT,
};
use exo_fb_server::surface_table::{validate_surface_dimensions, SurfaceOps};
use exo_fb_server::{dispatch_request_with, DispatchContext, FbService};
use exo_syscall_abi as syscall;
use std::collections::HashMap;

struct MockSurfaceOps {
    local_bufs: HashMap<u64, Vec<u8>>,
    remote_bufs: HashMap<(u32, u64), Vec<u8>>,
    next_remote_addr: u64,
    mmap_local_calls: usize,
    munmap_local_calls: Vec<(u64, u64)>,
    map_remote_calls: Vec<(u32, u64)>,
    munmap_remote_calls: Vec<(u32, u64, u64)>,
    copy_calls: Vec<(u32, u64, u64, u64)>,
    fail_map_remote: Option<i64>,
    fail_copy_from_pid: Option<i64>,
}

impl MockSurfaceOps {
    fn new() -> Self {
        Self {
            local_bufs: HashMap::new(),
            remote_bufs: HashMap::new(),
            next_remote_addr: 0x7000_0000_0000,
            mmap_local_calls: 0,
            munmap_local_calls: Vec::new(),
            map_remote_calls: Vec::new(),
            munmap_remote_calls: Vec::new(),
            copy_calls: Vec::new(),
            fail_map_remote: None,
            fail_copy_from_pid: None,
        }
    }

    fn fill_remote(&mut self, pid: u32, handle: u64, byte: u8) {
        if let Some(buf) = self.remote_bufs.get_mut(&(pid, handle)) {
            buf.fill(byte);
        }
    }
}

impl SurfaceOps for MockSurfaceOps {
    fn mmap_local(&mut self, size_bytes: u64) -> Result<u64, i64> {
        self.mmap_local_calls += 1;
        let buf = vec![0u8; size_bytes as usize];
        let ptr = buf.as_ptr() as u64;
        self.local_bufs.insert(ptr, buf);
        Ok(ptr)
    }

    fn munmap_local(&mut self, addr: u64, size_bytes: u64) -> i64 {
        self.munmap_local_calls.push((addr, size_bytes));
        self.local_bufs.remove(&addr);
        0
    }

    fn map_remote(&mut self, owner_pid: u32, size_bytes: u64) -> Result<u64, i64> {
        self.map_remote_calls.push((owner_pid, size_bytes));
        if let Some(err) = self.fail_map_remote {
            return Err(err);
        }
        let handle = self.next_remote_addr;
        self.next_remote_addr += size_bytes + 0x10000;
        self.remote_bufs
            .insert((owner_pid, handle), vec![0xA5u8; size_bytes as usize]);
        Ok(handle)
    }

    fn munmap_remote(&mut self, owner_pid: u32, addr: u64, size_bytes: u64) -> i64 {
        self.munmap_remote_calls.push((owner_pid, addr, size_bytes));
        self.remote_bufs.remove(&(owner_pid, addr));
        0
    }

    fn copy_from_pid(
        &mut self,
        owner_pid: u32,
        remote_src: u64,
        local_dst: u64,
        len: u64,
    ) -> i64 {
        self.copy_calls.push((owner_pid, remote_src, local_dst, len));
        if let Some(err) = self.fail_copy_from_pid {
            return err;
        }
        for ((pid, base), src_buf) in &self.remote_bufs {
            if *pid == owner_pid
                && remote_src >= *base
                && (remote_src - *base).saturating_add(len) <= src_buf.len() as u64
            {
                let off = (remote_src - *base) as usize;
                let slice = &src_buf[off..off + len as usize];
                // SAFETY: `local_dst` points into a live `Vec<u8>` owned by `local_bufs` or
                // the test framebuffer `shadow` buffer with at least `len` valid bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        slice.as_ptr(),
                        local_dst as *mut u8,
                        len as usize,
                    );
                }
                return len as i64;
            }
        }
        syscall::EFAULT
    }

    fn log(&mut self, _msg: &[u8]) {}
}

fn make_ctx(pid: u32, class: u8, restrictions: u32) -> DispatchContext {
    DispatchContext {
        sender_pid: pid,
        sender_class: class,
        sender_restrictions: restrictions,
        self_pid: 20,
    }
}

fn make_req(msg_type: u32, reply_endpoint: u64, a: u64, b: u64) -> syscall::FbRequest {
    let mut r = syscall::FbRequest::zeroed();
    r.msg_type = msg_type;
    r.reply_endpoint = reply_endpoint;
    r.a = a;
    r.b = b;
    r
}

#[test]
fn test_fb_confinement_sender_auth_and_reply_endpoint_anti_spoofing() {
    let mut svc = FbService::new();
    let mut ops = MockSurfaceOps::new();

    // Direct validate_reply_endpoint invariants.
    assert!(validate_reply_endpoint(40, 0));
    assert!(validate_reply_endpoint(40, 40));
    assert!(validate_reply_endpoint(40, (40u64 << 32) | 7));
    assert!(!validate_reply_endpoint(0, 1));
    assert!(!validate_reply_endpoint(40, 1));
    assert!(!validate_reply_endpoint(40, 20));
    assert!(!validate_reply_endpoint(40, (41u64 << 32) | 1));

    // sender_pid == 0 rejected with EACCES even on heartbeat.
    let hb = make_req(FB_MSG_HEARTBEAT, 0, 0, 0);
    let r0 = dispatch_request_with(
        &mut svc,
        &mut ops,
        make_ctx(0, syscall::SVC_UNKNOWN, 0),
        &hb,
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(r0.status, syscall::EACCES);

    // Forged cross-PID reply_endpoint rejected with EPERM.
    let spoof_req = make_req(syscall::DISPLAY_OP_GET_INFO, 1, 0, 0);
    let r_spoof = dispatch_request_with(
        &mut svc,
        &mut ops,
        make_ctx(40, syscall::SVC_EXOSH, 0),
        &spoof_req,
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(r_spoof.status, syscall::EPERM);

    // SANDBOX_FULL blocked on ALL opcodes including heartbeat.
    let sb_ctx = make_ctx(
        41,
        syscall::SVC_EXO_COMPOSITOR,
        syscall::EXO_RESTRICT_SANDBOX_FULL,
    );
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, sb_ctx, &hb, FB_REQ_HEADER_SIZE).status,
        syscall::EPERM
    );

    // NO_RING1_CRITICAL_IPC allowed on heartbeat, denied on non-heartbeat opcodes.
    let no_r1_ctx = make_ctx(
        41,
        syscall::SVC_EXO_COMPOSITOR,
        syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
    );
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, no_r1_ctx, &hb, FB_REQ_HEADER_SIZE).status,
        0
    );
    let info_req = make_req(syscall::DISPLAY_OP_GET_INFO, 41, 0, 0);
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, no_r1_ctx, &info_req, FB_REQ_HEADER_SIZE)
            .status,
        syscall::EPERM
    );

    // Unauthorized service classes denied on display/console/stats/move/wire opcodes.
    let net_ctx = make_ctx(21, syscall::SVC_NETWORK_SERVER, 0);
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            net_ctx,
            &make_req(syscall::DISPLAY_OP_GET_INFO, 21, 0, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EPERM
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            net_ctx,
            &make_req(syscall::FB_MSG_WRITE, 0, 4, 0),
            FB_REQ_HEADER_SIZE + 4,
        )
        .status,
        syscall::EACCES
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            net_ctx,
            &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 21, 64, 64),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EPERM
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            net_ctx,
            &make_req(syscall::DISPLAY_OP_WAYLAND_WIRE, 0, 16, 0),
            FB_REQ_HEADER_SIZE + 16,
        )
        .status,
        syscall::EPERM
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            net_ctx,
            &make_req(FB_MSG_STATS, 21, 0, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EPERM
    );
    assert_eq!(ops.mmap_local_calls, 0);
    assert_eq!(svc.stats_snapshot().denied_requests, 9);
}

#[test]
fn test_fb_surface_creation_bounds_flags_quota_and_root_respawn_unmap() {
    let mut svc = FbService::new();
    let mut ops = MockSurfaceOps::new();

    // Direct dimension validator bounds.
    assert_eq!(validate_surface_dimensions(0, 100), Err(syscall::EINVAL));
    assert_eq!(validate_surface_dimensions(100, 0), Err(syscall::EINVAL));
    assert_eq!(validate_surface_dimensions(4097, 16), Err(syscall::EINVAL));
    assert_eq!(validate_surface_dimensions(16, 4097), Err(syscall::EINVAL));
    assert_eq!(validate_surface_dimensions(4096, 2049), Err(syscall::ENOMEM));
    assert_eq!(validate_surface_dimensions(64, 64), Ok((256, 16384)));

    let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
    let comp_ctx_1 = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
    let comp_ctx_2 = make_ctx(42, syscall::SVC_EXO_COMPOSITOR, 0);

    // Non-compositor cannot allocate root desktop surface.
    let root_req = make_req(
        syscall::DISPLAY_OP_CREATE_SURFACE,
        0,
        syscall::DISPLAY_SURFACE_FLAG_ROOT_DESKTOP | 128,
        64,
    );
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, exosh_ctx, &root_req, FB_REQ_HEADER_SIZE)
            .status,
        syscall::EPERM
    );

    // Undefined high bits in req.a or req.b rejected with EINVAL.
    let bad_flag_a = make_req(
        syscall::DISPLAY_OP_CREATE_SURFACE,
        0,
        (1u64 << 40) | 64,
        64,
    );
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, comp_ctx_1, &bad_flag_a, FB_REQ_HEADER_SIZE)
            .status,
        syscall::EINVAL
    );
    let bad_flag_b = make_req(
        syscall::DISPLAY_OP_CREATE_SURFACE,
        0,
        64,
        (1u64 << 32) | 64,
    );
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, comp_ctx_1, &bad_flag_b, FB_REQ_HEADER_SIZE)
            .status,
        syscall::EINVAL
    );
    assert_eq!(ops.mmap_local_calls, 0);

    // map_remote failure rolls back mmap_local cleanly (zero leak).
    ops.fail_map_remote = Some(syscall::ENOMEM);
    let r_fail = dispatch_request_with(
        &mut svc,
        &mut ops,
        exosh_ctx,
        &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 64, 64),
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(r_fail.status, syscall::ENOMEM);
    assert_eq!(ops.mmap_local_calls, 1);
    assert_eq!(ops.munmap_local_calls.len(), 1);
    assert!(ops.local_bufs.is_empty());
    ops.fail_map_remote = None;

    // Per-PID quota caps non-compositor clients at MAX_SURFACES_PER_CLIENT (4).
    for _ in 0..MAX_SURFACES_PER_CLIENT {
        let r = dispatch_request_with(
            &mut svc,
            &mut ops,
            exosh_ctx,
            &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 32, 32),
            FB_REQ_HEADER_SIZE,
        );
        assert!(r.status > 0);
        assert!(r.len >= 2);
        assert_eq!(r._pad, 128);
    }
    let r_over = dispatch_request_with(
        &mut svc,
        &mut ops,
        exosh_ctx,
        &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 32, 32),
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(r_over.status, syscall::ENOMEM);

    // Root compositor allocates root surface, then respawns under PID 42:
    // stale root surface from PID 41 MUST be unmapped locally AND remotely!
    let r_root1 = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx_1,
        &root_req,
        FB_REQ_HEADER_SIZE,
    );
    assert!(r_root1.status > 0);
    let root1_handle = r_root1.status as u64;
    let local_unmaps_before = ops.munmap_local_calls.len();
    let remote_unmaps_before = ops.munmap_remote_calls.len();

    let r_root2 = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx_2,
        &root_req,
        FB_REQ_HEADER_SIZE,
    );
    assert!(r_root2.status > 0);
    assert_eq!(ops.munmap_local_calls.len(), local_unmaps_before + 1);
    assert_eq!(ops.munmap_remote_calls.len(), remote_unmaps_before + 1);
    assert_eq!(ops.munmap_remote_calls.last().unwrap().0, 41);
    assert_eq!(ops.munmap_remote_calls.last().unwrap().1, root1_handle);
}

#[test]
fn test_fb_surface_destroy_ownership_acl_and_zero_leak() {
    let mut svc = FbService::new();
    let mut ops = MockSurfaceOps::new();

    let owner_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
    let other_ctx = make_ctx(45, syscall::SVC_EXOSH, 0);
    let shield_ctx = make_ctx(9, syscall::SVC_EXO_SHIELD, 0);

    let r1 = dispatch_request_with(
        &mut svc,
        &mut ops,
        owner_ctx,
        &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 64, 64),
        FB_REQ_HEADER_SIZE,
    );
    assert!(r1.status > 0);
    let sid1 = r1.len;
    let r2 = dispatch_request_with(
        &mut svc,
        &mut ops,
        owner_ctx,
        &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 64, 64),
        FB_REQ_HEADER_SIZE,
    );
    assert!(r2.status > 0);
    let sid2 = r2.len;
    assert_eq!(svc.surfaces.total_allocated_bytes(), 32768);

    // Surface IDs 0 and 1 (system console) cannot be destroyed.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            owner_ctx,
            &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 40, 0, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EINVAL
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            shield_ctx,
            &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 9, 1, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EINVAL
    );

    // Non-owner cannot destroy PID 40's surface.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            other_ctx,
            &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 45, sid1 as u64, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EPERM
    );
    assert!(ops.munmap_local_calls.is_empty());
    assert!(ops.munmap_remote_calls.is_empty());

    // Owner destroys sid1 -> both local and remote mappings released.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            owner_ctx,
            &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 40, sid1 as u64, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        0
    );
    assert_eq!(ops.munmap_local_calls.len(), 1);
    assert_eq!(ops.munmap_remote_calls.len(), 1);

    // Supervisor (ExoShield) destroys sid2 -> both local and remote mappings released.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            shield_ctx,
            &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 9, sid2 as u64, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        0
    );
    assert_eq!(ops.munmap_local_calls.len(), 2);
    assert_eq!(ops.munmap_remote_calls.len(), 2);
    assert!(ops.local_bufs.is_empty());
    assert!(ops.remote_bufs.is_empty());
    assert_eq!(svc.surfaces.total_allocated_bytes(), 0);

    // Destroying missing surface returns ENOENT.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            owner_ctx,
            &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 40, sid1 as u64, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::ENOENT
    );
}

#[test]
fn test_fb_commit_damage_bounds_error_propagation_dead_client_and_wayland_wire() {
    let mut svc = FbService::new();
    let mut ops = MockSurfaceOps::new();

    // Backing framebuffer: 64x32 32-bit RGB (8192 bytes).
    let mut mmio = vec![0u8; 64 * 32 * 4];
    let mut shadow = vec![0u8; 64 * 32 * 4];
    let fb = Framebuffer {
        virt_addr: mmio.as_mut_ptr() as u64,
        shadow_addr: shadow.as_mut_ptr() as u64,
        width: 64,
        height: 32,
        stride_pixels: 64,
        bpp: 32,
        format: 0,
        size_bytes: (64 * 32 * 4) as u64,
    };
    svc.configure_framebuffer(fb);

    // DISPLAY_OP_WAYLAND_WIRE from exosh succeeds, updates telemetry, and NEVER hijacks surfaces[0].owner_pid.
    let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
    let wire_rep = dispatch_request_with(
        &mut svc,
        &mut ops,
        exosh_ctx,
        &make_req(syscall::DISPLAY_OP_WAYLAND_WIRE, 0, 12, 0),
        FB_REQ_HEADER_SIZE + 12,
    );
    assert_eq!(wire_rep.status, 1);
    assert_eq!(wire_rep.len, 12);
    assert_eq!(svc.surfaces.surfaces[0].owner_pid, 0);
    assert_eq!(svc.surfaces.wire_messages_processed, 1);

    // Unauthorized peer cannot commit damage to system console surface 1.
    let dev_ctx = make_ctx(6, syscall::SVC_DEVICE_SERVER, 0);
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            dev_ctx,
            &make_req(syscall::DISPLAY_OP_COMMIT_DAMAGE, 6, 1u64 << 32, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EACCES
    );

    // Root surface taller than framebuffer (64x48 > 64x32):
    // Full-height commit MUST NOT direct-copy past fb.size_bytes; it copies to s_virt and blits clipped.
    let comp_ctx = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
    let root_rep = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx,
        &make_req(
            syscall::DISPLAY_OP_CREATE_SURFACE,
            41,
            syscall::DISPLAY_SURFACE_FLAG_ROOT_DESKTOP | 64,
            48,
        ),
        FB_REQ_HEADER_SIZE,
    );
    assert!(root_rep.status > 0);
    let root_sid = root_rep.len;
    let root_handle = root_rep.status as u64;
    ops.fill_remote(41, root_handle, 0x55);

    // Full-surface commit (48 rows > fb.height 32): destination must be s_virt, NOT shadow.
    let c_tall = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx,
        &make_req(
            syscall::DISPLAY_OP_COMMIT_DAMAGE,
            41,
            (root_sid as u64) << 32,
            0,
        ),
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(c_tall.status, 0);
    assert_ne!(ops.copy_calls.last().unwrap().2, fb.shadow_addr);
    assert!(shadow.iter().all(|&b| b == 0x55));

    // Partial in-bounds band (y=0, h=16 <= fb.height 32): direct_shadow_copy writes straight to shadow!
    ops.fill_remote(41, root_handle, 0x77);
    let c_direct = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx,
        &make_req(
            syscall::DISPLAY_OP_COMMIT_DAMAGE,
            41,
            (root_sid as u64) << 32,
            (16u64 << 16) | 64,
        ),
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(c_direct.status, 0);
    assert_eq!(ops.copy_calls.last().unwrap().2, fb.shadow_addr);
    assert!(shadow[..(64 * 16 * 4)].iter().all(|&b| b == 0x77));
    assert!(shadow[(64 * 16 * 4)..].iter().all(|&b| b == 0x55));

    // Transient EFAULT from copy_from_pid propagates (not masked as 0) and preserves slot.
    ops.fail_copy_from_pid = Some(syscall::EFAULT);
    let c_efault = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx,
        &make_req(
            syscall::DISPLAY_OP_COMMIT_DAMAGE,
            41,
            (root_sid as u64) << 32,
            (4u64 << 16) | 64,
        ),
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(c_efault.status, syscall::EFAULT);
    assert!(svc.surfaces.has_active_root_compositor());

    // Dead client (ESRCH) reclaims slot and unmaps BOTH local and remote buffers.
    ops.fail_copy_from_pid = Some(syscall::ESRCH);
    let c_dead = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx,
        &make_req(
            syscall::DISPLAY_OP_COMMIT_DAMAGE,
            41,
            (root_sid as u64) << 32,
            (4u64 << 16) | 64,
        ),
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(c_dead.status, syscall::ENOENT);
    assert!(!svc.surfaces.has_active_root_compositor());
    assert!(ops.local_bufs.is_empty());
    assert!(ops.remote_bufs.is_empty());
    assert_eq!(ops.munmap_local_calls.len(), 1);
    assert_eq!(ops.munmap_remote_calls.len(), 1);
}

#[test]
fn test_fb_geometry_flush_rect_write_clamping_and_misc_opcodes() {
    // Framebuffer::is_present rejects unsupported bpp, stride < width, and undersized buffer.
    let mut mmio24 = vec![0u8; 9 * 4 * 3];
    let mut shadow24 = vec![0u8; 9 * 4 * 3];
    let bad_bpp = Framebuffer {
        virt_addr: mmio24.as_mut_ptr() as u64,
        shadow_addr: shadow24.as_mut_ptr() as u64,
        width: 9,
        height: 4,
        stride_pixels: 9,
        bpp: 16,
        format: 0,
        size_bytes: (9 * 4 * 3) as u64,
    };
    assert!(!bad_bpp.is_present());
    let bad_size = Framebuffer {
        bpp: 24,
        size_bytes: (9 * 4 * 3 - 1) as u64,
        ..bad_bpp
    };
    assert!(!bad_size.is_present());
    let bad_stride = Framebuffer {
        bpp: 24,
        stride_pixels: 8,
        ..bad_bpp
    };
    assert!(!bad_stride.is_present());

    // Valid 24-bit odd-width (9x4, 108 bytes = 13*8 + 4 trailing bytes!) flush_rect test.
    let fb24 = Framebuffer {
        bpp: 24,
        ..bad_bpp
    };
    assert!(fb24.is_present());
    for (i, b) in shadow24.iter_mut().enumerate() {
        *b = ((i * 7 + 3) & 0xFF) as u8;
    }
    fb24.flush_rect(0, 0, 9, 4);
    assert_eq!(mmio24, shadow24);

    // Partial rect flush on 32-bit odd-width buffer (7x4, 112 bytes).
    let mut mmio32 = vec![0u8; 7 * 4 * 4];
    let mut shadow32 = vec![0xCCu8; 7 * 4 * 4];
    let fb32 = Framebuffer {
        virt_addr: mmio32.as_mut_ptr() as u64,
        shadow_addr: shadow32.as_mut_ptr() as u64,
        width: 7,
        height: 4,
        stride_pixels: 7,
        bpp: 32,
        format: 0,
        size_bytes: (7 * 4 * 4) as u64,
    };
    assert!(fb32.is_present());
    fb32.flush_rect(1, 1, 5, 2);
    // Rows 0 and 3 untouched; rows 1..3 have pixels flushed cleanly.
    assert!(mmio32[..(7 * 4)].iter().all(|&b| b == 0));
    assert!(mmio32[(3 * 7 * 4)..].iter().all(|&b| b == 0));
    assert!(mmio32[(7 * 4)..(7 * 4 + 6 * 4)].iter().all(|&b| b == 0xCC));

    // DISPLAY_OP_GET_INFO returns ENODEV when fb absent, packed geometry when present.
    let mut svc = FbService::new();
    let mut ops = MockSurfaceOps::new();
    let comp_ctx = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(syscall::DISPLAY_OP_GET_INFO, 41, 0, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::ENODEV
    );

    svc.configure_framebuffer(fb32);
    svc.set_gpu_hw_active(true);
    let info = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx,
        &make_req(syscall::DISPLAY_OP_GET_INFO, 41, 0, 0),
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(info.status, (7i64 << 32) | 4i64);
    assert_eq!(info.len, 32);
    assert_eq!(info._pad, 1u32 << 31);

    // FB_MSG_WRITE clamps req.a against received_bytes - FB_REQ_HEADER_SIZE (no stale byte read).
    let tty_ctx = make_ctx(12, syscall::SVC_TTY_SERVER, 0);
    let mut wr = make_req(syscall::FB_MSG_WRITE, 12, 200, 0);
    wr.data[0..5].copy_from_slice(b"hello");
    wr.data[5..20].fill(b'X');
    let wr_rep = dispatch_request_with(
        &mut svc,
        &mut ops,
        tty_ctx,
        &wr,
        FB_REQ_HEADER_SIZE + 5,
    );
    assert_eq!(wr_rep.status, 0);
    assert_eq!(wr_rep.len, 5);

    // DISPLAY_OP_MOVE_WINDOW ACL and bounds.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            tty_ctx,
            &make_req(syscall::DISPLAY_OP_MOVE_WINDOW, 0, 10, 20),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EPERM
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(syscall::DISPLAY_OP_MOVE_WINDOW, 0, (u32::MAX as u64) + 1, 20),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EINVAL
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(syscall::DISPLAY_OP_MOVE_WINDOW, 0, 10, 20),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        0
    );

    // DISPLAY_OP_SET_BRIGHTNESS -> ENOSYS; unknown opcode -> EINVAL; FB_MSG_STATS accurate.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(syscall::DISPLAY_OP_SET_BRIGHTNESS, 41, 50, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::ENOSYS
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(0xDEAD_BEEF, 41, 0, 0),
            FB_REQ_HEADER_SIZE,
        )
        .status,
        syscall::EINVAL
    );

    let st = dispatch_request_with(
        &mut svc,
        &mut ops,
        comp_ctx,
        &make_req(FB_MSG_STATS, 41, 0, 0),
        FB_REQ_HEADER_SIZE,
    );
    assert_eq!(st.status & 0xFFFF, 1); // system console surface active
    assert_ne!(st.status & (1 << 17), 0); // fb_present
    assert_ne!(st.status & (1 << 18), 0); // gpu_hw_active
    assert_eq!(st.len, 1); // 1 denied request (tty_ctx MOVE_WINDOW)
    assert_eq!(st._pad, 0); // 0 KiB dynamic surface allocation
}
