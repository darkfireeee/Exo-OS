#![no_std]
#![no_main]

//! # ipc_router — PID 2, Directory Service
//!
//! First Ring 1 server to start (after init PID 1).
//! Responsibilities:
//!   - Naming registry: name → IPC endpoint
//!   - Message routing between servers
//!   - Security gate: capability check before forwarding
//!   - Heartbeat: detects crashed servers, notifies init
//!
//! ## IPC Protocol (virtual SPSC ring via kernel shared memory)
//! Each server opens an endpoint via SYS_IPC_REGISTER(name, cap).
//! Clients send via SYS_IPC_SEND(dest_name, msg_ptr, len).
//! ipc_router forwards the message to the registered endpoint.
//!
//! ## Syscall numbers used
//! - SYS_IPC_REGISTER  = 304 (registers this endpoint)
//! - SYS_IPC_RECV      = 301 (receives a message)
//! - SYS_IPC_SEND      = 300 (sends a message)
//! - SYS_GETPID        = 39  (retrieves our PID)

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use exo_ipc_router::registry::Registry;
use exo_ipc_router::security_gate;
use exo_syscall_abi as syscall;

const IPC_MSG_REGISTER: u32 = 0;
const IPC_MSG_ROUTE: u32 = 1;
const IPC_MSG_HEARTBEAT: u32 = 2;
const IPC_RECV_TIMEOUT_MS: u64 = 5_000;
const IPC_FLAG_TIMEOUT: u64 = syscall::IPC_FLAG_TIMEOUT;
const ETIMEDOUT: i64 = syscall::ETIMEDOUT;
const IPC_HEADER_SIZE: usize = syscall::IPC_HEADER_SIZE;
const IPC_PAYLOAD_SIZE: usize = syscall::IPC_INLINE_PAYLOAD_SIZE;

// --- no_std globals (no heap) ---
static RUNNING: AtomicBool = AtomicBool::new(true);
static IPC_RECV_TIMEOUTS: AtomicU32 = AtomicU32::new(0);

fn debug_write(bytes: &[u8]) {
    let _ = unsafe {
        syscall::syscall3(
            syscall::SYS_EXO_LOG,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            1,
        )
    };
}

#[inline(always)]
fn payload_byte(msg: &syscall::IpcMessage, idx: usize) -> u8 {
    debug_assert!(idx < IPC_PAYLOAD_SIZE);
    unsafe { msg.payload.as_ptr().wrapping_add(idx).read() }
}

#[inline(always)]
fn payload_ptr(msg: &syscall::IpcMessage, idx: usize) -> *const u8 {
    debug_assert!(idx <= IPC_PAYLOAD_SIZE);
    msg.payload.as_ptr().wrapping_add(idx)
}

fn read_payload_u32(msg: &syscall::IpcMessage, offset: usize, payload_len: usize) -> Option<u32> {
    if offset > payload_len || payload_len - offset < 4 || payload_len > IPC_PAYLOAD_SIZE {
        return None;
    }
    let b0 = payload_byte(msg, offset) as u32;
    let b1 = payload_byte(msg, offset + 1) as u32;
    let b2 = payload_byte(msg, offset + 2) as u32;
    let b3 = payload_byte(msg, offset + 3) as u32;
    Some(b0 | (b1 << 8) | (b2 << 16) | (b3 << 24))
}

fn read_payload_u64(msg: &syscall::IpcMessage, offset: usize, payload_len: usize) -> Option<u64> {
    if offset > payload_len || payload_len - offset < 8 || payload_len > IPC_PAYLOAD_SIZE {
        return None;
    }
    let lo = read_payload_u32(msg, offset, payload_len)? as u64;
    let hi = read_payload_u32(msg, offset + 4, payload_len)? as u64;
    Some(lo | (hi << 32))
}

fn hash_payload(
    msg: &syscall::IpcMessage,
    start: usize,
    len: usize,
    payload_len: usize,
) -> Option<u64> {
    // FIX-FNV64: returns u64 with FNV-64a (consistent with Registry::hash_name).
    if start > payload_len || len > payload_len - start || payload_len > IPC_PAYLOAD_SIZE {
        return None;
    }
    const FNV64_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV64_PRIME:  u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV64_OFFSET;
    let mut i = 0usize;
    while i < len {
        h ^= payload_byte(msg, start + i) as u64;
        h = h.wrapping_mul(FNV64_PRIME);
        i += 1;
    }
    Some(h)
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // ── 1. Register with the kernel as the IPC router ─────────────────────
    // SYS_IPC_REGISTER(b"ipc_router", endpoint_id=2)
    let name = b"ipc_router";
    debug_write(b"ipc_router: boot\n");
    let _ = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            2u64, // endpoint_id = PID 2 by convention
        )
    };
    debug_write(b"ipc_router: registered\n");

    // FIX-ROUTER-02: initialize the security gate and routing table
    // (modules now compiled — static Ring 1 routes + zeroed counters).
    exo_ipc_router::security_gate::security_gate_init();
    exo_ipc_router::router::router_init();

    // ── 2. Main loop: receive → dispatch ──────────────────────────────────
    let mut registry = Registry::new();

    while RUNNING.load(Ordering::Relaxed) {
        let mut msg = syscall::IpcMessage::zeroed();

        // Wait for the next message (blocking).
        let r = unsafe {
            syscall::syscall4(
                syscall::SYS_IPC_RECV,
                2,
                &mut msg as *mut syscall::IpcMessage as u64,
                core::mem::size_of::<syscall::IpcMessage>() as u64,
                IPC_FLAG_TIMEOUT | IPC_RECV_TIMEOUT_MS,
            )
        };

        if r == ETIMEDOUT {
            IPC_RECV_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if r < 0 {
            debug_write(b"ipc_router: recv err\n");
            continue;
        } // EINTR or transient error

        let received = r as usize;
        if received < IPC_HEADER_SIZE {
            continue;
        }
        let payload_len = received
            .saturating_sub(IPC_HEADER_SIZE)
            .min(IPC_PAYLOAD_SIZE);

        match msg.msg_type {
            IPC_MSG_REGISTER => {
                // payload[0..4] = endpoint_id (LE), payload[4..] = name
                if payload_len >= 5 {
                    let Some(ep) = read_payload_u32(&msg, 0, payload_len) else {
                        continue;
                    };
                    let max_name_len = payload_len - 5;
                    let name_len = (payload_byte(&msg, 4) as usize).min(max_name_len);
                    if name_len != 0 {
                        if let Some(name_hash) = hash_payload(&msg, 5, name_len, payload_len) {
                            // FIX-REGISTRY-SYNC (exoos_ipc_incoherences.md §5):
                            // the kernel registry (SYS_IPC_LOOKUP) is the single
                            // source of truth. A local registration is only accepted
                            // if the name is already known to the kernel (registered
                            // via SYS_IPC_CREATE), and it is the kernel endpoint
                            // that is stored — not the one provided by the client.
                            // Eliminates desynchronization between both registries
                            // and endpoint hijacking via spoofed registration.
                            let mut name_buf = [0u8; 128];
                            let n = name_len.min(name_buf.len());
                            let mut i = 0usize;
                            while i < n {
                                name_buf[i] = payload_byte(&msg, 5 + i);
                                i += 1;
                            }
                            let looked_up = unsafe {
                                syscall::syscall3(
                                    syscall::SYS_IPC_LOOKUP,
                                    name_buf.as_ptr() as u64,
                                    n as u64,
                                    0,
                                )
                            };
                            // Endpoints > u32::MAX (ephemeral pid<<32|tag) are not
                            // routable by the local table (u32 slots): ignored.
                            if looked_up > 0 && looked_up <= u32::MAX as i64 {
                                let kernel_ep = looked_up as u32;
                                if kernel_ep != ep {
                                    debug_write(b"ipc_router: register rejected (endpoint mismatch)\n");
                                    continue;
                                }
                                let Some(sid) =
                                    exo_ipc_router::exocordon::service_id_for_name(&name_buf[..n])
                                else {
                                    debug_write(b"ipc_router: register rejected (unknown service class)\n");
                                    continue;
                                };
                                if !exo_ipc_router::exocordon::register_pid(msg.sender_pid, sid) {
                                    debug_write(b"ipc_router: register rejected (pid/service hijack denied)\n");
                                    continue;
                                }
                                let _ = registry.register_hash(name_hash, kernel_ep);
                                let _ = exo_ipc_router::router::add_route(
                                    kernel_ep,
                                    10,
                                    kernel_ep,
                                    1,
                                    exo_ipc_router::router::RoutePolicy::Direct,
                                );
                            } else {
                                debug_write(b"ipc_router: register rejected (unknown to kernel)\n");
                            }
                        }
                    }
                }
            }
            IPC_MSG_ROUTE => {
                // payload[0..4] = dest_endpoint, payload[4..] = data
                // FIX-01: reject any unauthenticated caller (sender_pid == 0)
                // and unconditionally overwrite inner[0..4] with msg.sender_pid.
                if payload_len >= 4 && msg.sender_pid != 0 {
                    let Some(dest) = read_payload_u32(&msg, 0, payload_len) else {
                        continue;
                    };
                    let route_payload_len = payload_len - 4;
                    // Check via security_gate (IPC-04 + ExoCordon + violation auditing).
                    let sg_verdict = security_gate::check_message(
                        msg.sender_pid,
                        dest,
                        msg.msg_type,
                        route_payload_len,
                    );
                    if sg_verdict != security_gate::SecurityVerdict::Allow {
                        // FIX-AUDIT-IPC (exoos_ipc_incoherences.md §7): notify
                        // exo_shield of the violation (non-blocking EVENT_REPORT).
                        // check_message() has already recorded it locally.
                        let reason = match sg_verdict {
                            security_gate::SecurityVerdict::DenyPayloadTooLarge => {
                                security_gate::DenyReason::PayloadTooLarge
                            }
                            security_gate::SecurityVerdict::DenyQuotaExhausted => {
                                security_gate::DenyReason::QuotaExhausted
                            }
                            security_gate::SecurityVerdict::DenyUnknownService => {
                                security_gate::DenyReason::UnknownService
                            }
                            _ => security_gate::DenyReason::UnauthorizedPath,
                        };
                        security_gate::audit_log_violation(
                            msg.sender_pid,
                            dest,
                            sg_verdict,
                            reason,
                        );
                        continue;
                    }
                    let mut fwd_buf = [0u8; IPC_PAYLOAD_SIZE];
                    let inner_slice = unsafe {
                        core::slice::from_raw_parts(payload_ptr(&msg, 4), route_payload_len)
                    };
                    let Some(fwd_len) = exo_ipc_router::router::stamp_routed_payload(
                        msg.sender_pid,
                        inner_slice,
                        &mut fwd_buf,
                    ) else {
                        continue;
                    };
                    // Resolve the configured next-hop (fall back to dest for direct routes).
                    let target_ep = exo_ipc_router::router::resolve_route(dest)
                        .map(|(hop, _)| hop)
                        .unwrap_or(dest);
                    // Forward via SYS_IPC_SEND to the destination endpoint with a safety timeout.
                    let _ = unsafe {
                        syscall::syscall6(
                            syscall::SYS_IPC_SEND,
                            target_ep as u64,
                            fwd_buf.as_ptr() as u64,
                            fwd_len as u64,
                            syscall::IPC_FLAG_TIMEOUT | 10,
                            0,
                            0,
                        )
                    };
                }
            }
            IPC_MSG_HEARTBEAT => {
                // Reply with our own PID to confirm the router is alive.
                // FIX-01: validate that reply_endpoint actually belongs to msg.sender_pid
                // (prevents using ipc_router as a reflector toward a third-party endpoint).
                if msg.sender_pid == 0 {
                    continue;
                }
                let our_pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
                let pid_bytes = (our_pid as u32).to_le_bytes();
                let requested_reply =
                    read_payload_u64(&msg, 0, payload_len).unwrap_or(msg.sender_pid as u64);
                let reply_packed_pid = (requested_reply >> 32) as u32;
                let reply_endpoint = if requested_reply == msg.sender_pid as u64
                    || reply_packed_pid == msg.sender_pid
                {
                    requested_reply
                } else {
                    continue;
                };
                let _ = unsafe {
                    syscall::syscall6(
                        syscall::SYS_IPC_SEND,
                        reply_endpoint,
                        pid_bytes.as_ptr() as u64,
                        4,
                        syscall::IPC_FLAG_TIMEOUT | 10,
                        0,
                        0,
                    )
                };
            }
            _ => {} // unknown message — ignore
        }
    }

    // Should never be reached — safety infinite loop.
    unsafe {
        let _ = syscall::syscall1(syscall::SYS_EXIT, 1);
    }
    loop {
        core::hint::spin_loop();
    }
}

exo_syscall_abi::ring1_panic_exit_handler!(b"");
