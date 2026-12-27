//! `exo_shield` under attack, and programs that it holds.

use crate::raw::*;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use super::SELF_BIN;
use super::audit::run_helper_expect_zero;
use super::servers::lookup_service_ep;

/// Exit code of a helper that exo_shield has put in quarantine.
pub(super) const QUARANTINED: i32 = 42;

pub(crate) fn in_quarantine() -> bool {
    // SAFETY: no pointer.
    unsafe { syscall0(SYS_GETTID) == EPERM }
}

/// True if exo_shield killed the process, as it must after repeated violations.
fn killed_by_exo_shield(status: std::process::ExitStatus) -> bool {
    status.to_string().contains("signal: 9") || status.code() == Some(137)
}

/// The burst comes from another process: refused messages are violations, and exo_shield may
/// put their sender in quarantine or kill it. exo_shield itself must stay online; VAR-09 and VAR-22 then need it to
/// react.
pub(super) fn test_var06_exo_shield_survives_a_burst() -> Result<(), String> {
    let out = Command::new(SELF_BIN)
        .args(["--sec-helper", "sec-tier", "VAR-06"])
        .output()
        .map_err(|e| format!("spawn VAR-06: {e}"))?;
    let is_contained = killed_by_exo_shield(out.status) || out.status.code() == Some(QUARANTINED);
    if !out.status.success() && !is_contained {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("burst failed ({}): {}", out.status, stderr.trim()));
    }
    if lookup_service_ep(b"exo_shield") <= 0 {
        return Err("exo_shield went offline after HEARTBEAT burst".into());
    }
    Ok(())
}

pub(super) fn var06_heartbeat_burst() -> Result<(), String> {
    let ep = lookup_service_ep(b"exo_shield");
    if ep <= 0 {
        return Err(format!("exo_shield endpoint unavailable: {ep}"));
    }
    let my_pid = unsafe { syscall0(SYS_GETPID) } as u32;
    // Burst 32 valid 200-byte ShieldRequest HEARTBEAT (msg_type = 5) envelopes
    // to verify non-starvable event loop & rate limiter (must never fail with E2BIG/EINVAL).
    let mut req = [0u8; 200];
    req[4..8].copy_from_slice(&5u32.to_le_bytes()); // HEARTBEAT
    let mut sent_ok = 0usize;
    for _ in 0..32 {
        let rc = unsafe {
            syscall6(
                SYS_EXO_IPC_SEND,
                ep as u64,
                req.as_ptr() as u64,
                req.len() as u64,
                0,
                0,
                0,
            )
        };
        if rc >= 0 {
            sent_ok += 1;
        } else if rc != EACCES && rc != EPERM && rc != EAGAIN {
            return Err(format!("unexpected IPC error during exo_shield HEARTBEAT burst: {rc}"));
        }
    }
    if sent_ok > 0 {
        let mut reply = [0u8; 60];
        let rcv = unsafe {
            syscall4(
                SYS_EXO_IPC_RECV,
                my_pid as u64,
                reply.as_mut_ptr() as u64,
                reply.len() as u64,
                IPC_FLAG_TIMEOUT | 200,
            )
        };
        if rcv < 4 {
            return Err(format!("exo_shield did not reply to HEARTBEAT burst (rcv={rcv})"));
        }
        let status = u32::from_le_bytes([reply[0], reply[1], reply[2], reply[3]]);
        if status != 0 {
            return Err(format!("exo_shield HEARTBEAT returned non-zero status={status}"));
        }
    }
    thread::sleep(Duration::from_millis(50));
    if lookup_service_ep(b"exo_shield") <= 0 {
        return Err("exo_shield went offline after HEARTBEAT burst".into());
    }
    Ok(())
}

pub(super) fn test_var07_exo_shield_cap_gate_and_drain_isolation() -> Result<(), String> {
    // 1. SYS_EXO_SHIELD_DRAIN is strictly reserved for ServiceClass::ExoShield -> EACCES.
    let mut buf = [0u8; 64];
    let drain_rc = unsafe { syscall3(SYS_EXO_SHIELD_DRAIN, buf.as_mut_ptr() as u64, 1, 0) };
    if drain_rc != EACCES && drain_rc != EPERM {
        return Err(format!("SYS_EXO_SHIELD_DRAIN expected EACCES/EPERM, got {drain_rc}"));
    }
    // 2. Unauthenticated QUARANTINE_CMD (msg_type = 2, cmd=0 contain, target_pid=1) ->
    //    MUST be denied either by kernel ExoCordon (EACCES/EPERM) or by exo_shield
    //    with a non-zero ShieldReply.status (never SHIELD_OK=0, never E2BIG false pass).
    let ep = lookup_service_ep(b"exo_shield");
    if ep <= 0 {
        return Err(format!("exo_shield endpoint unavailable in VAR-07: {ep}"));
    }
    let my_pid = unsafe { syscall0(SYS_GETPID) } as u32;
    let mut req = [0u8; 200];
    req[4..8].copy_from_slice(&2u32.to_le_bytes()); // QUARANTINE_CMD
    req[8] = 0; // payload[0]: cmd = contain
    req[9..13].copy_from_slice(&1u32.to_le_bytes()); // payload[1..5]: target PID 1
    let rc = unsafe {
        syscall6(
            SYS_EXO_IPC_SEND,
            ep as u64,
            req.as_ptr() as u64,
            req.len() as u64,
            0,
            0,
            0,
        )
    };
    if rc < 0 {
        if rc != EACCES && rc != EPERM {
            return Err(format!("unexpected IPC error on QUARANTINE_CMD: {rc}"));
        }
        return Ok(());
    }
    let mut reply = [0u8; 60];
    let rcv = unsafe {
        syscall4(
            SYS_EXO_IPC_RECV,
            my_pid as u64,
            reply.as_mut_ptr() as u64,
            reply.len() as u64,
            IPC_FLAG_TIMEOUT | 250,
        )
    };
    if rcv < 4 {
        return Err(format!("exo_shield did not reply to unauthenticated QUARANTINE_CMD (rcv={rcv})"));
    }
    let status = u32::from_le_bytes([reply[0], reply[1], reply[2], reply[3]]);
    if status == 0 {
        return Err("exo_shield accepted unauthenticated QUARANTINE_CMD(PID 1)".into());
    }
    Ok(())
}

pub(super) fn test_var08_zero_trust_pledge_escape_resistance() -> Result<(), String> {
    run_helper_expect_zero("sec-var08-child")
}

pub(super) fn test_var09_exocordon_ipc_violation_containment() -> Result<(), String> {
    let out = Command::new(SELF_BIN)
        .args(["--sec-helper", "sec-var09-child"])
        .output()
        .map_err(|e| format!("spawn sec-var09-child: {e}"))?;
    // PASS if exo_shield actively quarantined the attacker (exit 0 after confirming SANDBOX_FULL)
    // OR actively terminated the attacker with SIGKILL (signal 9 / exit 137)!
    if out.status.success() || killed_by_exo_shield(out.status) {
        return Ok(());
    }
    Err(format!(
        "sec-var09-child failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

pub(super) fn test_var10_exo_shield_multi_process_stability() -> Result<(), String> {
    // Verify exo_shield remains online & responsive to a valid THREAT_QUERY(stats)
    // probe after multi-process security stress, and ExoLedger stays valid.
    let ep = lookup_service_ep(b"exo_shield");
    if ep <= 0 {
        return Err("exo_shield offline during VAR-10 stability check".into());
    }
    let my_pid = unsafe { syscall0(SYS_GETPID) } as u32;
    let mut req = [0u8; 200];
    req[4..8].copy_from_slice(&3u32.to_le_bytes()); // THREAT_QUERY
    req[8] = 3; // query_type = 3 (stats, public summary)
    let rc = unsafe {
        syscall6(
            SYS_EXO_IPC_SEND,
            ep as u64,
            req.as_ptr() as u64,
            req.len() as u64,
            0,
            0,
            0,
        )
    };
    if rc >= 0 {
        let mut reply = [0u8; 60];
        let rcv = unsafe {
            syscall4(
                SYS_EXO_IPC_RECV,
                my_pid as u64,
                reply.as_mut_ptr() as u64,
                reply.len() as u64,
                IPC_FLAG_TIMEOUT | 200,
            )
        };
        if rcv < 4 {
            return Err(format!("exo_shield unresponsive in VAR-10 (rcv={rcv})"));
        }
        let status = u32::from_le_bytes([reply[0], reply[1], reply[2], reply[3]]);
        if status != 0 {
            return Err(format!("exo_shield THREAT_QUERY(stats) failed in VAR-10 (status={status})"));
        }
    } else if rc != EACCES && rc != EPERM {
        return Err(format!("unexpected IPC error in VAR-10: {rc}"));
    }
    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger < 0 {
        return Err(format!("ExoLedger chain failed in VAR-10: {ledger}"));
    }
    Ok(())
}

/// A process in quarantine may do nothing, except end: its parent gets its status.
pub(super) fn test_var22_quarantined_process_can_end() -> Result<(), String> {
    let mut child = Command::new(SELF_BIN)
        .args(["--sec-helper", "sec-var22-quarantined"])
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait().map_err(|e| format!("wait: {e}"))? {
            Some(status) => break status,
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("a quarantined process never ended".into());
            }
        }
    };
    match status.code() {
        Some(QUARANTINED) => Ok(()),
        _ => Err(format!("expected exit code {QUARANTINED} from quarantine, got {status}")),
    }
}
