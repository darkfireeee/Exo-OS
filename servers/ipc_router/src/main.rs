#![no_std]
#![no_main]

//! # ipc_router — PID 2, Directory & Authenticated Routing Service
//!
//! First Stratum 1 server started by `init_server` (PID 1).
//! Responsibilities:
//! - Collision-safe naming registry (`name -> endpoint`, verified against kernel `SYS_IPC_LOOKUP`
//!   and kernel-attested `peer_service_class`)
//! - Authenticated IPC routing via `security_gate`, `router`, and `load_balancer`
//! - Anti-spoofing sender PID stamping (preserving `sender_pid` via bit-1-safe send flags)
//! - Heartbeat liveness tracking and periodic dead-route / stale-instance sweeps
//! - Runtime unregistration, telemetry (`IPC_MSG_STATS`), and authorized quarantine release.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use exo_ipc_router::exocordon::{self, ServiceId};
use exo_ipc_router::load_balancer;
use exo_ipc_router::registry::{self, Registry};
use exo_ipc_router::router::{self, RoutePolicy};
use exo_ipc_router::security_gate;
use exo_ipc_router::{
    RouterStatsWire, IPC_MSG_HEARTBEAT, IPC_MSG_LOOKUP, IPC_MSG_QUARANTINE_RELEASE,
    IPC_MSG_REGISTER, IPC_MSG_ROUTE, IPC_MSG_STATS, IPC_MSG_UNREGISTER,
};
use exo_syscall_abi as syscall;

const IPC_ROUTER_ENDPOINT: u64 = 2;
const IPC_RECV_TIMEOUT_MS: u64 = 5_000;
const IPC_REPLY_TIMEOUT_MS: u64 = 12;
const IPC_FLAG_TIMEOUT: u64 = syscall::IPC_FLAG_TIMEOUT;
const ETIMEDOUT: i64 = syscall::ETIMEDOUT;
const IPC_HEADER_SIZE: usize = syscall::IPC_HEADER_SIZE;
const IPC_PAYLOAD_SIZE: usize = syscall::IPC_INLINE_PAYLOAD_SIZE;

// --- no_std globals (no heap) ---
static RUNNING: AtomicBool = AtomicBool::new(true);
static IPC_RECV_TIMEOUTS: AtomicU32 = AtomicU32::new(0);
static RUNTIME_PID: AtomicU32 = AtomicU32::new(2);

#[inline]
fn runtime_pid() -> u32 {
    let pid = RUNTIME_PID.load(Ordering::Acquire);
    if pid == 0 {
        2
    } else {
        pid
    }
}

#[inline]
fn is_protected_infrastructure_pid(pid: u32) -> bool {
    pid <= 2 || pid == runtime_pid()
}

fn debug_write(bytes: &[u8]) {
    // SAFETY: `bytes` is a valid slice pointing to readable memory for `bytes.len()` bytes.
    let _ = unsafe {
        syscall::syscall3(
            syscall::SYS_EXO_LOG,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            1,
        )
    };
}

#[inline]
fn read_u32_le(payload: &[u8], offset: usize) -> Option<u32> {
    let bytes = payload.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[inline]
fn read_u64_le(payload: &[u8], offset: usize) -> Option<u64> {
    let bytes = payload.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

/// Validates that `requested` belongs to `sender_pid` (either `sender_pid` directly
/// or an ephemeral channel `(sender_pid << 32) | tag`), blocking reflector attacks.
#[inline]
fn validated_reply_endpoint(sender_pid: u32, requested: u64) -> Option<u64> {
    if sender_pid == 0 || requested == 0 {
        return None;
    }
    let packed_pid = (requested >> 32) as u32;
    if requested == sender_pid as u64 || packed_pid == sender_pid {
        Some(requested)
    } else {
        None
    }
}

/// Sends a reply using `ipc_send_timeout_flags` so bit 1 (`IPC_FLAG_INJECT_SRC_PID`)
/// is always cleared and the kernel never overwrites the first 4 bytes of our reply.
fn send_reply_bytes(reply_endpoint: u64, bytes: &[u8]) -> i64 {
    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `bytes` is a valid readable slice and `flags` encodes a bounded timeout send.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            reply_endpoint,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            flags,
            0,
            0,
        )
    }
}

fn send_status_reply(reply_endpoint: u64, status: i32) {
    let buf = status.to_le_bytes();
    let _ = send_reply_bytes(reply_endpoint, &buf);
}

fn send_lookup_reply(reply_endpoint: u64, status: i32, endpoint: u32) {
    let mut buf = [0u8; 8];
    buf[0..4].copy_from_slice(&status.to_le_bytes());
    buf[4..8].copy_from_slice(&endpoint.to_le_bytes());
    let _ = send_reply_bytes(reply_endpoint, &buf);
}

fn send_stats_reply(reply_endpoint: u64, stats: &RouterStatsWire) {
    let mut buf = [0u8; core::mem::size_of::<RouterStatsWire>()];
    buf[0..8].copy_from_slice(&stats.total_allowed.to_le_bytes());
    buf[8..16].copy_from_slice(&stats.total_denied.to_le_bytes());
    buf[16..24].copy_from_slice(&stats.audit_sent.to_le_bytes());
    buf[24..32].copy_from_slice(&stats.audit_dropped.to_le_bytes());
    buf[32..40].copy_from_slice(&stats.total_routed.to_le_bytes());
    buf[40..48].copy_from_slice(&stats.total_dropped.to_le_bytes());
    buf[48..56].copy_from_slice(&stats.total_bytes.to_le_bytes());
    buf[56..60].copy_from_slice(&stats.soft_quarantine_count.to_le_bytes());
    buf[60..64].copy_from_slice(&stats.registered_services.to_le_bytes());
    buf[64..68].copy_from_slice(&stats.active_routes.to_le_bytes());
    buf[68..72].copy_from_slice(&stats.dead_routes.to_le_bytes());
    buf[72..76].copy_from_slice(&stats.ipc_recv_timeouts.to_le_bytes());
    buf[76..80].copy_from_slice(&stats._reserved.to_le_bytes());
    let _ = send_reply_bytes(reply_endpoint, &buf);
}

fn kernel_ipc_lookup(name: &[u8]) -> Option<u32> {
    if name.is_empty() || name.len() > registry::MAX_NAME_LEN {
        return None;
    }
    // SAFETY: `name` points to readable stack memory for `name.len()` bytes.
    let looked_up = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_LOOKUP,
            name.as_ptr() as u64,
            name.len() as u64,
            0,
        )
    };
    if looked_up > 0 && looked_up <= u32::MAX as i64 {
        Some(looked_up as u32)
    } else {
        None
    }
}

/// Cleans up all router state owned by an exited or unregistered PID.
fn cleanup_pid(registry: &mut Registry, target_pid: u32) {
    if is_protected_infrastructure_pid(target_pid) {
        return;
    }
    let mut owned_eps = [0u32; 16];
    let ep_count = registry.endpoints_of_pid(target_pid, &mut owned_eps);
    let _ = registry.unregister_by_pid(target_pid);
    let _ = exocordon::unregister_pid(target_pid);
    let _ = security_gate::clear_pid_stats(target_pid);
    let _ = load_balancer::unregister_pid_from_all_pools(target_pid);
    // Remove routes for dynamic (non-canonical) endpoints; keep static canonical routes.
    for &ep in &owned_eps[..ep_count] {
        if exocordon::service_id_of_endpoint(ep).is_none() {
            let _ = router::remove_route(ep);
        }
    }
}

fn handle_register(registry: &mut Registry, sender_pid: u32, payload: &[u8]) {
    if is_protected_infrastructure_pid(sender_pid) || payload.len() < 5 {
        return;
    }
    let restrictions = syscall::peer_restrictions(sender_pid);
    if (restrictions
        & (syscall::EXO_RESTRICT_SANDBOX_FULL | syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC))
        != 0
    {
        debug_write(b"ipc_router: register rejected (confined caller)\n");
        return;
    }

    let Some(ep) = read_u32_le(payload, 0) else {
        return;
    };
    let name_len = payload[4] as usize;
    if name_len == 0 || name_len > registry::MAX_NAME_LEN || payload.len() - 5 < name_len {
        return;
    }
    let name = &payload[5..5 + name_len];

    // Single source of truth #1: name must already be registered in the kernel registry
    // with the exact same routable u32 endpoint.
    let Some(kernel_ep) = kernel_ipc_lookup(name) else {
        debug_write(b"ipc_router: register rejected (unknown to kernel)\n");
        return;
    };
    if kernel_ep != ep {
        debug_write(b"ipc_router: register rejected (endpoint mismatch)\n");
        return;
    }

    // Single source of truth #2: resolve canonical service class and require kernel
    // attestation that `sender_pid` actually belongs to that service class.
    let Some(sid) = exocordon::service_id_for_name(name) else {
        debug_write(b"ipc_router: register rejected (unknown service class)\n");
        return;
    };
    let kernel_class = syscall::peer_service_class(sender_pid);
    if ServiceId::from_kernel_class(kernel_class) != Some(sid) {
        debug_write(b"ipc_router: register rejected (kernel class mismatch)\n");
        return;
    }

    // Reap stale dead owner (ExoPhoenix / init_server crash-respawn before explicit unregister).
    if !sid.is_multi_instance() {
        if let Some(old_pid) = exocordon::live_pid_of(sid) {
            if old_pid != sender_pid {
                let old_class = ServiceId::from_kernel_class(syscall::peer_service_class(old_pid));
                if old_class != Some(sid) {
                    cleanup_pid(registry, old_pid);
                } else {
                    debug_write(b"ipc_router: register rejected (live service owner exists)\n");
                    return;
                }
            }
        }
    }
    if let Some(old_owner) = exocordon::endpoint_owner_of(kernel_ep)
        .or_else(|| registry.owner_of_endpoint(kernel_ep))
    {
        if old_owner != sender_pid {
            let old_class = ServiceId::from_kernel_class(syscall::peer_service_class(old_owner));
            if old_class != Some(sid) {
                cleanup_pid(registry, old_owner);
            } else {
                debug_write(b"ipc_router: register rejected (live endpoint owner exists)\n");
                return;
            }
        }
    }

    if !exocordon::register_pid(sender_pid, sid) {
        debug_write(b"ipc_router: register rejected (pid/service hijack denied)\n");
        return;
    }
    if !exocordon::register_endpoint(kernel_ep, sender_pid, sid) {
        let _ = exocordon::unregister_pid(sender_pid);
        debug_write(b"ipc_router: register rejected (endpoint binding failed)\n");
        return;
    }
    if !registry.register_with_owner(name, kernel_ep, sender_pid) {
        let _ = exocordon::unregister_pid(sender_pid);
        debug_write(b"ipc_router: register rejected (registry full or conflict)\n");
        return;
    }
    let _ = router::add_route(kernel_ep, 10, kernel_ep, 1, RoutePolicy::Direct);
    let _ = load_balancer::register_instance_endpoint(kernel_ep, sender_pid, kernel_ep, 100, 10);
}

fn handle_route(sender_pid: u32, payload: &[u8]) {
    // payload[0..4] = dest_endpoint, payload[4..] = inner payload (>= 4 bytes for stamped sender_pid).
    if sender_pid == 0 || payload.len() < 8 {
        return;
    }
    let Some(dest) = read_u32_le(payload, 0) else {
        return;
    };
    let inner = &payload[4..];

    let src_class = exocordon::service_id_of(sender_pid);
    let dst_class = exocordon::service_id_of_endpoint(dest);
    let restrictions = syscall::peer_restrictions(sender_pid);

    let verdict = security_gate::check_route(
        sender_pid,
        src_class,
        dst_class,
        restrictions,
        inner.len(),
    );
    if verdict != security_gate::SecurityVerdict::Allow {
        security_gate::audit_log_violation(sender_pid, dest, verdict, verdict.to_deny_reason());
        return;
    }

    let _ = router::forward_already_authorized(sender_pid, dest, inner);
}

fn handle_heartbeat(registry: &Registry, sender_pid: u32, payload: &[u8]) {
    if sender_pid == 0 {
        return;
    }
    let mut owned_eps = [0u32; 8];
    let ep_count = registry.endpoints_of_pid(sender_pid, &mut owned_eps);
    for &ep in &owned_eps[..ep_count] {
        router::record_heartbeat(ep);
    }
    router::record_heartbeat(sender_pid);
    load_balancer::record_heartbeat(sender_pid);

    let requested_reply = read_u64_le(payload, 0).unwrap_or(sender_pid as u64);
    let Some(reply_endpoint) = validated_reply_endpoint(sender_pid, requested_reply) else {
        return;
    };

    let pid_bytes = runtime_pid().to_le_bytes();
    let _ = send_reply_bytes(reply_endpoint, &pid_bytes);
}

fn handle_lookup(registry: &Registry, sender_pid: u32, payload: &[u8]) {
    if sender_pid == 0 || payload.len() < 9 {
        return;
    }
    let Some(requested_reply) = read_u64_le(payload, 0) else {
        return;
    };
    let Some(reply_endpoint) = validated_reply_endpoint(sender_pid, requested_reply) else {
        return;
    };

    let restrictions = syscall::peer_restrictions(sender_pid);
    if (restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
        send_lookup_reply(reply_endpoint, syscall::EPERM as i32, 0);
        return;
    }

    let name_len = payload[8] as usize;
    if name_len == 0 || name_len > registry::MAX_NAME_LEN || payload.len() - 9 < name_len {
        send_lookup_reply(reply_endpoint, syscall::EINVAL as i32, 0);
        return;
    }
    let name = &payload[9..9 + name_len];

    let no_critical = (restrictions & syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0;
    if no_critical
        && exocordon::service_id_for_name(name)
            .map(|sid| sid.is_critical())
            .unwrap_or(false)
    {
        send_lookup_reply(reply_endpoint, syscall::EPERM as i32, 0);
        return;
    }

    let resolved = registry.resolve(name).or_else(|| kernel_ipc_lookup(name));
    match resolved {
        Some(ep) => {
            if no_critical
                && exocordon::service_id_of_endpoint(ep)
                    .map(|sid| sid.is_critical())
                    .unwrap_or(false)
            {
                send_lookup_reply(reply_endpoint, syscall::EPERM as i32, 0);
            } else {
                send_lookup_reply(reply_endpoint, 0, ep);
            }
        }
        None => send_lookup_reply(reply_endpoint, syscall::ENOENT as i32, 0),
    }
}

fn handle_unregister(registry: &mut Registry, sender_pid: u32, payload: &[u8]) {
    if sender_pid == 0 || payload.len() < 4 {
        return;
    }
    let Some(target_pid) = read_u32_le(payload, 0) else {
        return;
    };
    let reply_endpoint = read_u64_le(payload, 4)
        .and_then(|req| validated_reply_endpoint(sender_pid, req));

    let caller_is_supervisor =
        sender_pid == 1 || syscall::peer_service_class(sender_pid) == syscall::SVC_EXO_SHIELD;
    if !caller_is_supervisor && sender_pid != target_pid {
        if let Some(ep) = reply_endpoint {
            send_status_reply(ep, syscall::EPERM as i32);
        }
        return;
    }
    if is_protected_infrastructure_pid(target_pid) {
        if let Some(ep) = reply_endpoint {
            send_status_reply(ep, syscall::EINVAL as i32);
        }
        return;
    }

    cleanup_pid(registry, target_pid);
    if let Some(ep) = reply_endpoint {
        send_status_reply(ep, 0);
    }
}

fn handle_stats(registry: &Registry, sender_pid: u32, payload: &[u8]) {
    if sender_pid == 0 || payload.len() < 8 {
        return;
    }
    let Some(requested_reply) = read_u64_le(payload, 0) else {
        return;
    };
    let Some(reply_endpoint) = validated_reply_endpoint(sender_pid, requested_reply) else {
        return;
    };

    let restrictions = syscall::peer_restrictions(sender_pid);
    if (restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
        return;
    }
    let allowed_caller = matches!(
        exocordon::service_id_of(sender_pid),
        Some(
            ServiceId::Init
                | ServiceId::ExoShield
                | ServiceId::Exosh
                | ServiceId::ExoCompositor
        )
    );
    if !allowed_caller {
        return;
    }

    let sg = security_gate::security_gate_stats();
    let rt = router::router_stats_summary();
    let wire = RouterStatsWire {
        total_allowed: sg.total_allowed,
        total_denied: sg.total_denied,
        audit_sent: sg.audit_sent,
        audit_dropped: sg.audit_dropped,
        total_routed: rt.total_routed,
        total_dropped: rt.total_dropped,
        total_bytes: rt.total_bytes,
        soft_quarantine_count: sg.soft_quarantine_count,
        registered_services: registry.count() as u32,
        active_routes: rt.active_routes,
        dead_routes: rt.dead_routes,
        ipc_recv_timeouts: IPC_RECV_TIMEOUTS.load(Ordering::Relaxed),
        _reserved: 0,
    };
    send_stats_reply(reply_endpoint, &wire);
}

fn handle_quarantine_release(sender_pid: u32, payload: &[u8]) {
    if sender_pid == 0 || payload.len() < 4 {
        return;
    }
    let Some(target_pid) = read_u32_le(payload, 0) else {
        return;
    };
    let reply_endpoint = read_u64_le(payload, 4)
        .and_then(|req| validated_reply_endpoint(sender_pid, req));

    let authorized =
        sender_pid == 1 || syscall::peer_service_class(sender_pid) == syscall::SVC_EXO_SHIELD;
    if !authorized {
        if let Some(ep) = reply_endpoint {
            send_status_reply(ep, syscall::EPERM as i32);
        }
        return;
    }

    let released = security_gate::quarantine_release(target_pid);
    if let Some(ep) = reply_endpoint {
        let status = if released {
            0
        } else {
            syscall::ENOENT as i32
        };
        send_status_reply(ep, status);
    }
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // ── 1. Register with the kernel as the IPC router ─────────────────────
    let name = b"ipc_router";
    debug_write(b"ipc_router: boot\n");
    // SAFETY: `SYS_GETPID` takes no pointer arguments and cannot fault.
    let our_pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
    if our_pid > 0 {
        RUNTIME_PID.store(our_pid as u32, Ordering::Release);
    }
    // SAFETY: `name` points to a valid static byte slice of length `name.len()`.
    let _ = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            IPC_ROUTER_ENDPOINT,
        )
    };
    debug_write(b"ipc_router: registered\n");

    security_gate::security_gate_init();
    router::router_init();
    load_balancer::load_balancer_init();

    // ── 2. Main loop: receive -> dispatch ─────────────────────────────────
    let mut registry = Registry::new();

    while RUNNING.load(Ordering::Relaxed) {
        let mut msg = syscall::IpcMessage::zeroed();

        // SAFETY: `msg` is a valid stack-allocated 200-byte `IpcMessage` writable by the kernel.
        let r = unsafe {
            syscall::syscall4(
                syscall::SYS_IPC_RECV,
                IPC_ROUTER_ENDPOINT,
                &mut msg as *mut syscall::IpcMessage as u64,
                core::mem::size_of::<syscall::IpcMessage>() as u64,
                IPC_FLAG_TIMEOUT | IPC_RECV_TIMEOUT_MS,
            )
        };

        if r == ETIMEDOUT {
            IPC_RECV_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            let _ = router::check_dead_routes();
            let _ = load_balancer::sweep_stale_instances();
            continue;
        }
        if r < 0 {
            debug_write(b"ipc_router: recv err\n");
            continue;
        }

        let received = r as usize;
        if received < IPC_HEADER_SIZE {
            continue;
        }
        let payload_len = received
            .saturating_sub(IPC_HEADER_SIZE)
            .min(IPC_PAYLOAD_SIZE);
        let payload = &msg.payload[..payload_len];

        match msg.msg_type {
            IPC_MSG_REGISTER => handle_register(&mut registry, msg.sender_pid, payload),
            IPC_MSG_ROUTE => handle_route(msg.sender_pid, payload),
            IPC_MSG_HEARTBEAT => handle_heartbeat(&registry, msg.sender_pid, payload),
            IPC_MSG_LOOKUP => handle_lookup(&registry, msg.sender_pid, payload),
            IPC_MSG_UNREGISTER => handle_unregister(&mut registry, msg.sender_pid, payload),
            IPC_MSG_STATS => handle_stats(&registry, msg.sender_pid, payload),
            IPC_MSG_QUARANTINE_RELEASE => handle_quarantine_release(msg.sender_pid, payload),
            _ => {}
        }
    }

    // SAFETY: `SYS_EXIT` terminates the current process and takes no pointer arguments.
    unsafe {
        let _ = syscall::syscall1(syscall::SYS_EXIT, 1);
    }
    loop {
        core::hint::spin_loop();
    }
}

exo_syscall_abi::ring1_nostd_panic_handler!(b"");
