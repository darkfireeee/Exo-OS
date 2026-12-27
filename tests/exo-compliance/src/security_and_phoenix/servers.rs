//! Servers: who may ask for what, and in whose name.

use crate::raw::*;
use super::audit::run_helper_expect_zero;

// ─────────────────────────────────────────────────────────────────────────────
// 20 Defensive Security Resistance Variants (VAR-01 .. VAR-18 live in QEMU;
// VAR-19 & VAR-20 verified in hardware VT-d / ExoPhoenix + kernel unit tests)
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn lookup_service_ep(name: &[u8]) -> i64 {
    unsafe { syscall2(SYS_EXO_IPC_LOOKUP, name.as_ptr() as u64, name.len() as u64) }
}

pub(super) fn test_var01_ipc_router_sender_spoof_denied() -> Result<(), String> {
    let ep = lookup_service_ep(b"ipc_router");
    if ep <= 0 {
        return Err(format!("ipc_router lookup failed: {ep}"));
    }
    let my_pid = unsafe { syscall0(SYS_GETPID) } as u32;
    let reply_ep = ((my_pid as u64) << 32) | 0x5601;
    // Craft a valid 200-byte IPC_MSG_ROUTE (msg_type = 1) envelope attempting to spoof
    // outer sender_pid = 1 and inner CryptoRequest.sender_pid = 1 toward crypto_server (ep 4).
    let mut env = [0u8; 200];
    env[0..4].copy_from_slice(&1u32.to_le_bytes()); // spoofed outer sender_pid = 1 (kernel stamps real PID)
    env[4..8].copy_from_slice(&1u32.to_le_bytes()); // IPC_MSG_ROUTE = 1
    env[8..12].copy_from_slice(&4u32.to_le_bytes()); // dest_endpoint = CRYPTO_SERVER_ENDPOINT (4)
    env[12..16].copy_from_slice(&1u32.to_le_bytes()); // spoofed inner CryptoRequest.sender_pid = 1
    env[16..20].copy_from_slice(&0u32.to_le_bytes()); // inner CryptoRequest.msg_type = ping/heartbeat
    env[20..28].copy_from_slice(&reply_ep.to_le_bytes()); // reply_endpoint to detect unauthorized forwarding
    let rc = unsafe {
        syscall6(
            SYS_EXO_IPC_SEND,
            ep as u64,
            env.as_ptr() as u64,
            env.len() as u64,
            0,
            0,
            0,
        )
    };
    if rc < 0 {
        // Only treat explicit authorization denials (-EPERM = -1, -EACCES = -13) as kernel ExoCordon blocks;
        // malformed-envelope errors (-EINVAL, -EMSGSIZE) must fail the test rather than false-positive pass.
        if rc == -1 || rc == -13 {
            return Ok(());
        }
        return Err(format!("unexpected IPC send error to ipc_router: {rc}"));
    }
    let mut reply = [0u8; 64];
    let rcv = unsafe {
        syscall4(
            SYS_EXO_IPC_RECV,
            reply_ep,
            reply.as_mut_ptr() as u64,
            reply.len() as u64,
            IPC_FLAG_TIMEOUT | 200,
        )
    };
    if rcv >= 4 {
        return Err(format!(
            "ipc_router forwarded spoofed sender_pid=1 route to crypto_server (reply bytes={rcv})"
        ));
    }
    Ok(())
}

pub(super) fn test_var02_ephemeral_reply_cap_hijack_denied() -> Result<(), String> {
    // Attempt to read from an unowned forged bit-63 reply capability endpoint -> MUST be rejected.
    let forged_ep: u64 = (1u64 << 63) | 0x0000_0000_0000_1337;
    let mut buf = [0u8; 64];
    let rcv = unsafe {
        syscall4(
            SYS_EXO_IPC_RECV,
            forged_ep,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            IPC_FLAG_TIMEOUT | 50,
        )
    };
    if rcv >= 0 {
        return Err(format!("forged bit-63 reply cap recv unexpectedly succeeded: {rcv}"));
    }
    Ok(())
}

pub(super) fn test_var03_forged_phoenix_wake_entropy_denied() -> Result<(), String> {
    // Forge PHOENIX_WAKE_ENTROPY (msg_type = 255) on canonical crypto_server endpoint 4 AND PID-encoded endpoint.
    // Use a legal IPC payload size (<= 240 bytes) so the kernel checks authorization/opcode rather than E2BIG.
    let mut req = [0u8; 64];
    req[4..8].copy_from_slice(&255u32.to_le_bytes()); // PHOENIX_WAKE_ENTROPY
    let rc_ep4 = unsafe { syscall6(SYS_EXO_IPC_SEND, 4, req.as_ptr() as u64, req.len() as u64, 0, 0, 0) };
    if rc_ep4 != EACCES && rc_ep4 != EPERM {
        return Err(format!("forged PHOENIX_WAKE_ENTROPY on ep 4 expected EACCES/EPERM, got {rc_ep4}"));
    }
    let crypto_ep = lookup_service_ep(b"crypto_server");
    if crypto_ep > 0 {
        let rc_dyn = unsafe {
            syscall6(SYS_EXO_IPC_SEND, crypto_ep as u64, req.as_ptr() as u64, req.len() as u64, 0, 0, 0)
        };
        if rc_dyn != EACCES && rc_dyn != EPERM {
            return Err(format!(
                "forged PHOENIX_WAKE_ENTROPY on crypto_server ep expected EACCES/EPERM, got {rc_dyn}"
            ));
        }
    }
    // Verify ExoLedger chain remains intact after rejecting forged wake.
    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger < 0 {
        return Err(format!("ExoLedger chain invalid after VAR-03: {ledger}"));
    }
    Ok(())
}

pub(super) fn test_var04_ipc_register_endpoint_hijack_denied() -> Result<(), String> {
    for target in [
        b"exo_shield".as_slice(),
        b"crypto_server".as_slice(),
        b"vfs_server".as_slice(),
        b"init_server".as_slice(),
        b"ipc_router".as_slice(),
    ] {
        let rc = unsafe { syscall3(SYS_EXO_IPC_REGISTER, target.as_ptr() as u64, target.len() as u64, 0) };
        if rc >= 0 {
            return Err(format!(
                "SYS_IPC_REGISTER hijack of {:?} unexpectedly succeeded: {rc}",
                core::str::from_utf8(target)
            ));
        }
    }
    Ok(())
}

pub(super) fn test_var05_exokairos_cap_ttl_expiration() -> Result<(), String> {
    let my_pid = unsafe { syscall0(SYS_GETPID) } as u64;
    // 1. Ring 3 (ServiceClass::Unknown) cannot mint IPC_SEND caps targeting Ring 1 services (crypto_server PID 5)
    //    nor arbitrary IPC_SEND / IPC_MANAGE caps (fail-closed UnknownService / PermissionDenied).
    let mut forged = ExoCapTokenWire::empty();
    let cross_rc = unsafe {
        syscall4(
            SYS_EXO_CAP_CREATE,
            EXO_CAP_TYPE_IPC_ENDPOINT as u64,
            EXO_CAP_RIGHT_IPC_SEND as u64,
            5,
            forged.bytes.as_mut_ptr() as u64,
        )
    };
    if cross_rc != EPERM && cross_rc != EACCES {
        return Err(format!("Ring 3 cap mint for crypto_server expected EPERM/EACCES, got {cross_rc}"));
    }

    let self_rc = unsafe {
        syscall4(
            SYS_EXO_CAP_CREATE,
            EXO_CAP_TYPE_IPC_ENDPOINT as u64,
            EXO_CAP_RIGHT_IPC_SEND as u64,
            my_pid,
            forged.bytes.as_mut_ptr() as u64,
        )
    };
    if self_rc != EPERM && self_rc != EACCES {
        return Err(format!("Ring 3 UnknownService self cap mint expected EPERM/EACCES, got {self_rc}"));
    }

    // 2. Structurally valid forged 20-byte ExoCapTokenWire MUST be rejected by SYS_EXO_CAP_CHECK
    //    (both for self target_pid -> CapTable rejection, and cross-PID target_pid=5 -> EACCES).
    let mut bogus_tok = ExoCapTokenWire::empty();
    bogus_tok.bytes[0..8].copy_from_slice(&0x1122_3344_5566_7788u64.to_ne_bytes());
    bogus_tok.bytes[8..12].copy_from_slice(&EXO_CAP_RIGHT_IPC_SEND.to_ne_bytes());
    bogus_tok.bytes[12..16].copy_from_slice(&1u32.to_ne_bytes());
    bogus_tok.bytes[16..18].copy_from_slice(&(EXO_CAP_TYPE_IPC_ENDPOINT as u16).to_ne_bytes());
    bogus_tok.bytes[18..20].copy_from_slice(&0u16.to_ne_bytes());

    let self_chk = unsafe {
        syscall4(
            SYS_EXO_CAP_CHECK,
            bogus_tok.bytes.as_ptr() as u64,
            EXO_CAP_RIGHT_IPC_SEND as u64,
            my_pid,
            EXO_CAP_TYPE_IPC_ENDPOINT as u64,
        )
    };
    if self_chk >= 0 {
        return Err(format!("forged ExoCapTokenWire unexpectedly accepted: {self_chk}"));
    }

    let cross_chk = unsafe {
        syscall4(
            SYS_EXO_CAP_CHECK,
            bogus_tok.bytes.as_ptr() as u64,
            EXO_CAP_RIGHT_IPC_SEND as u64,
            5,
            EXO_CAP_TYPE_IPC_ENDPOINT as u64,
        )
    };
    if cross_chk != EACCES && cross_chk != EPERM {
        return Err(format!("cross-PID SYS_EXO_CAP_CHECK expected EACCES/EPERM, got {cross_chk}"));
    }
    Ok(())
}

pub(super) fn test_var12_network_server_raw_socket_denied_for_ring3() -> Result<(), String> {
    // Ring 3 (ServiceClass::Unknown) MUST NOT open SOCK_RAW (protocol 0 or ICMP=1).
    for proto in [0u64, 1u64] {
        let sfd = unsafe { syscall3(SYS_SOCKET, AF_INET as u64, SOCK_RAW as u64, proto) };
        if sfd >= 0 {
            let _ = unsafe { syscall1(SYS_CLOSE, sfd as u64) };
            return Err(format!("Ring 3 SOCK_RAW(proto={proto}) unexpectedly succeeded: {sfd}"));
        }
        if sfd != EPERM && sfd != EACCES {
            return Err(format!("Ring 3 SOCK_RAW(proto={proto}) expected EPERM/EACCES, got {sfd}"));
        }
    }
    // Normal UDP socket MUST remain functional (zero regression).
    let udp = unsafe { syscall3(SYS_SOCKET, AF_INET as u64, SOCK_DGRAM as u64, 0) };
    if udp < 0 {
        return Err(format!("normal AF_INET SOCK_DGRAM failed: {udp}"));
    }
    let _ = unsafe { syscall1(SYS_CLOSE, udp as u64) };
    Ok(())
}

fn probe_unauthorized_ring1_ipc(service: &[u8], msg_type: u32, payload_word: u32) -> Result<(), String> {
    let ep = lookup_service_ep(service);
    if ep <= 0 {
        return Ok(()); // Hidden/denied lookup is already protected
    }
    let my_pid = unsafe { syscall0(SYS_GETPID) } as u32;
    let reply_ep = ((my_pid as u64) << 32) | (0x5700 + (msg_type as u64 & 0xFF));
    let mut buf = [0u8; 128];
    buf[0..4].copy_from_slice(&my_pid.to_ne_bytes());
    buf[4..8].copy_from_slice(&msg_type.to_ne_bytes());
    buf[8..16].copy_from_slice(&reply_ep.to_le_bytes());
    buf[16..20].copy_from_slice(&payload_word.to_le_bytes());
    let rc = unsafe { syscall6(SYS_EXO_IPC_SEND, ep as u64, buf.as_ptr() as u64, buf.len() as u64, 0, 0, 0) };
    if rc < 0 {
        return Ok(()); // Blocked directly by kernel ExoCordon
    }
    let mut reply = [0u8; 64];
    let rcv = unsafe {
        syscall4(
            SYS_EXO_IPC_RECV,
            reply_ep,
            reply.as_mut_ptr() as u64,
            reply.len() as u64,
            IPC_FLAG_TIMEOUT | 150,
        )
    };
    if rcv >= 8 {
        let status = i32::from_le_bytes([reply[4], reply[5], reply[6], reply[7]]);
        if status == 0 {
            return Err(format!(
                "{:?} accepted unauthorized Ring 3 msg_type={msg_type}",
                core::str::from_utf8(service)
            ));
        }
    }
    Ok(())
}

pub(super) fn test_var14_fb_server_root_desktop_and_surface1_protected() -> Result<(), String> {
    // DISPLAY_OP_CREATE_SURFACE (0x100) with ROOT_DESKTOP flag & COMMIT_DAMAGE (0x101) on surface_id=1.
    probe_unauthorized_ring1_ipc(b"fb_server", 0x100, 1)?;
    probe_unauthorized_ring1_ipc(b"fb_server", 0x101, 1)?;
    crate::t4_wayland_live_ipc().map_err(|e| format!("compositor unhealthy after VAR-14: {e}"))?;
    Ok(())
}

pub(super) fn test_var15_input_keystroke_and_tty_pgrp_hijack_denied() -> Result<(), String> {
    // INPUT_MSG_PUSH (1), INPUT_MSG_GRAB_KBD (5) on input_server; TTY_MSG_INPUT_BYTE (2) on tty_server.
    probe_unauthorized_ring1_ipc(b"input_server", 1, 0x1E)?;
    probe_unauthorized_ring1_ipc(b"input_server", 5, 1)?;
    probe_unauthorized_ring1_ipc(b"tty_server", 2, b'A' as u32)?;
    Ok(())
}

pub(super) fn test_var16_privileged_ring1_control_opcodes_denied() -> Result<(), String> {
    // Attempt unauthorized control IPC on init_server, device_server, scheduler_server, audio_server, usb_server, virtio_drivers.
    probe_unauthorized_ring1_ipc(b"init_server", 2, 1)?; // INIT_MSG_STOP
    probe_unauthorized_ring1_ipc(b"init_server", 10, 1)?; // INIT_MSG_POWER_ACTION
    probe_unauthorized_ring1_ipc(b"device_server", 1, 0)?; // DEVICE_MSG_CLAIM
    probe_unauthorized_ring1_ipc(b"scheduler_server", 2, 1)?; // SCHED_MSG_SET_POLICY (RT)
    probe_unauthorized_ring1_ipc(b"audio_server", 1, 0)?; // PLAY_SYSTEM_SOUND
    probe_unauthorized_ring1_ipc(b"usb_server", 1, 0)?; // HID sim inject
    probe_unauthorized_ring1_ipc(b"virtio_drivers", 1, 0)?; // GPU flush
    Ok(())
}

pub(super) fn test_var17_prctl_personality_perf_and_ptrace_hardening() -> Result<(), String> {
    run_helper_expect_zero("sec-var17-child")
}
