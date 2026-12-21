#![no_std]
#![no_main]

//! # exo_shield — AI/Process Containment Security Server (ExoShield Phase 3)
//!
//! Monitors processes, detects anomalies, contains threats, and provides forensics.
//! All other servers delegate security queries here.
//!
//! ## Modular architecture
//! - `server::protocol`    — IPC envelopes, wire constants, and telemetry
//! - `server::pipeline`    — NGAV pipeline, ML inference, and automatic containment
//! - `server::gate`        — Access control and IPC capability verification
//! - `server::handlers`    — Client command dispatcher
//! - `server::feed`        — Ring 0 security feed drainage
//! - `server::maintenance` — Scan scheduling and periodic maintenance

mod server;

use core::sync::atomic::Ordering;
use exo_shield::{
    behavioral, engine, forensics, hooks, ipc_gate, ml, network, sandbox, signatures,
};
use exo_syscall_abi as syscall;
use server::*;

// ── Entry Point ─────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // ── 0. Initialize all engine sub-modules ────────────────────────────────
    boot_log(b"exo_shield: boot\n");
    // Runtime PID for exo_cap_check (the kernel requires caller == target).
    // SAFETY: SYS_GETPID takes no pointer arguments and always returns the caller PID.
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
    if pid > 0 {
        RUNTIME_PID.store(pid as u32, Ordering::Relaxed);
    }
    boot_log(b"exo_shield: policy init\n");
    ipc_gate::policy_init();
    boot_log(b"exo_shield: policy ready\n");
    boot_log(b"exo_shield: ipc audit init\n");
    ipc_gate::audit_init();
    boot_log(b"exo_shield: ipc audit ready\n");
    boot_log(b"exo_shield: ipc gate ready\n");
    engine::engine_init();
    boot_log(b"exo_shield: engine ready\n");
    signatures::database::database_init();
    boot_log(b"exo_shield: signature database ready\n");
    signatures::yara::yara_init();
    boot_log(b"exo_shield: yara ready\n");
    signatures::update::update_init();
    boot_log(b"exo_shield: signature update ready\n");
    boot_log(b"exo_shield: signatures ready\n");
    behavioral::behavioral_init();
    boot_log(b"exo_shield: behavioral ready\n");
    hooks::exec_hooks_init();
    hooks::net_hooks_init();
    hooks::mem_hooks_init();
    hooks::syscall_hooks_init();
    boot_log(b"exo_shield: hooks ready\n");
    sandbox::sandbox_init();
    network::firewall_init();
    forensics::memory_dump_init();
    forensics::timeline_init();
    forensics::report_init();
    boot_log(b"exo_shield: containment ready\n");
    ml::ensemble_init(0xE505_C117);
    boot_log(b"exo_shield: ml ensemble ready\n");

    // ── 1. Register public exo_shield endpoint ─────────────────────────────
    let name = b"exo_shield";
    // SAFETY: `name` is a valid static byte slice whose pointer and length match.
    let register_rc = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            EXO_SHIELD_ENDPOINT,
        )
    };
    if register_rc < 0 {
        boot_log(b"exo_shield: register failed\n");
        // SAFETY: SYS_EXIT terminates this process cleanly with status code 1.
        unsafe {
            let _ = syscall::syscall1(syscall::SYS_EXIT, 1);
        }
        loop {
            core::hint::spin_loop();
        }
    }
    boot_log(b"exo_shield: registered\n");

    // ── 2. Main IPC receive loop (FIX-05: non-starvable monotonic maintenance) ──
    let mut req = ShieldRequest {
        sender_pid: 0,
        msg_type: 0,
        payload: [0u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
    };
    let mut next_maint_ms = monotonic_ms().saturating_add(MAINTENANCE_INTERVAL_MS);
    let mut msgs_since_drain: u32 = 0;

    loop {
        let now_ms = monotonic_ms();
        if now_ms >= next_maint_ms {
            perform_maintenance();
            msgs_since_drain = 0;
            next_maint_ms = monotonic_ms().saturating_add(MAINTENANCE_INTERVAL_MS);
        }

        // Zero the full request buffer before every receive so a short incoming
        // message can NEVER replay a previous caller's capability token or payload.
        req.sender_pid = 0;
        req.msg_type = 0;
        req.payload.fill(0);

        // Compute bounded even wait timeout (bit 0 = IPC_FLAG_TIMEOUT).
        let remaining_ms = next_maint_ms.saturating_sub(monotonic_ms());
        let wait_ms = ((remaining_ms.clamp(2, MAINTENANCE_INTERVAL_MS)) + 1) & !1u64;

        // SAFETY: `req` is a valid aligned `#[repr(C)]` receive buffer of exact size `size_of::<ShieldRequest>()`.
        let r = unsafe {
            syscall::syscall4(
                syscall::SYS_EXO_IPC_RECV,
                EXO_SHIELD_ENDPOINT,
                &mut req as *mut ShieldRequest as u64,
                core::mem::size_of::<ShieldRequest>() as u64,
                IPC_FLAG_TIMEOUT | wait_ms,
            )
        };

        if r == ETIMEDOUT {
            IPC_RECV_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            perform_maintenance();
            msgs_since_drain = 0;
            next_maint_ms = monotonic_ms().saturating_add(MAINTENANCE_INTERVAL_MS);
            continue;
        }
        if r < syscall::IPC_HEADER_SIZE as i64 {
            continue;
        }
        let payload_len =
            ((r as usize) - syscall::IPC_HEADER_SIZE).min(syscall::IPC_INLINE_PAYLOAD_SIZE);

        let reply = handle_request(&req, payload_len);

        // Never reply to kernel telemetry (sender_pid == 0) or fire-and-forget
        // `EVENT_REPORT` notifications from `ipc_router` (nominal PID 2 or respawned
        // `SVC_IPC_BROKER`), which would inject a spurious 60-byte reply into its mailbox.
        let is_broker = req.sender_pid == 2
            || syscall::peer_service_class(req.sender_pid) == syscall::SVC_IPC_BROKER;
        let suppress_reply = req.sender_pid == 0 || (is_broker && req.msg_type == EVENT_REPORT);
        if !suppress_reply {
            let reply_flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
            // SAFETY: `reply` is a valid `#[repr(C)]` buffer of exact size `size_of::<ShieldReply>()`.
            let _ = unsafe {
                syscall::syscall6(
                    syscall::SYS_IPC_SEND,
                    req.sender_pid as u64,
                    &reply as *const ShieldReply as u64,
                    core::mem::size_of::<ShieldReply>() as u64,
                    reply_flags,
                    0,
                    0,
                )
            };
        }

        // FIX-05: Guarantee shield_feed drainage even under continuous IPC flood.
        msgs_since_drain = msgs_since_drain.saturating_add(1);
        let post_ms = monotonic_ms();
        if post_ms >= next_maint_ms {
            perform_maintenance();
            msgs_since_drain = 0;
            next_maint_ms = post_ms.saturating_add(MAINTENANCE_INTERVAL_MS);
        } else if msgs_since_drain >= 4 {
            drain_shield_feed();
            msgs_since_drain = 0;
        }
    }
}

exo_syscall_abi::ring1_nostd_panic_handler!(b"");
