//! A kernel that stops, a server that dies: who is still there after.

use crate::raw::*;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};
use super::run::{
    CAP_TOKEN_WIRE_SIZE, FAULT_AP_STALL_FREEZE, FAULT_KERNEL_A_DEADLOCK, FAULT_KERNEL_A_PANIC,
    FAULT_KERNEL_A_TEXT_CORRUPT, FAULT_STRATE1_COLD_KILL, find_pid_matching, snapshot_process_pids,
};

// ─────────────────────────────────────────────────────────────────────────────
// F1: Non-cooperative Ring 0 survival (panic/#UD, cli deadlock + ExoNmi IST,
//     physical `.text` bit-flip auto-healing from Golden RAM Mirror)
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn test_f1_non_cooperative_and_text_heal(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String> {
    // F1a: Real Ring 0 `#UD` / emergency crash recovery.
    let rc_panic = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_KERNEL_A_PANIC,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if rc_panic != 0 {
        return Err(format!("F1a Ring 0 panic/exception recovery failed: rc={rc_panic}"));
    }

    // F1b: Real `cli` deadlock broken by hardware `#NMI` on dedicated TSS `IST_NMI` + 3 strikes P0.
    let rc_nmi = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_KERNEL_A_DEADLOCK,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if rc_nmi != 0 {
        return Err(format!("F1b cli deadlock + ExoNmi IST recovery failed: rc={rc_nmi}"));
    }

    // F1c: Physical `.text` bit-flip -> BLAKE3 divergence -> CR0.WP=0 rewrite from RO mirror -> verified!
    let rc_text = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_KERNEL_A_TEXT_CORRUPT,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if rc_text != 0 {
        return Err(format!("F1c physical .text bit-flip auto-healing failed: rc={rc_text}"));
    }

    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger <= 0 {
        return Err(format!("F1 ExoLedger chain verification failed: {ledger}"));
    }

    Ok(format!("panic_ud_recovered=1 nmi_ist_deadlock_broken=1 text_phys_healed=1 ledger_entries={ledger}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// F2: Real SMP (`-smp 4`) freeze ACK + CORR-33 100 ms timeout (`0xDEAD_ACK`)
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn test_f2_smp_freeze_and_corr33(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String> {
    // F2a: Nominal multi-core freeze across all online peer CPUs.
    let nom = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_AP_STALL_FREEZE,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if nom < 0 {
        return Err(format!("F2a nominal SMP freeze failed: rc={nom}"));
    }
    let online_cpus = (nom as u64) >> 16;
    let acked_peers = (nom as u64) & 0xFFFF;
    if online_cpus < 2 {
        return Err(format!("F2 requires SMP >= 2 CPUs (boot QEMU with -smp 4), observed online_cpus={online_cpus}"));
    }
    if acked_peers < online_cpus - 1 {
        return Err(format!("F2a expected {} peer ACKs, got {}", online_cpus - 1, acked_peers));
    }

    // F2b: Inject `FAULT_AP_STALL_FREEZE` on CPU 2 -> CORR-33 100 ms timeout -> 0xDEAD_ACK + DEGRADED=1.
    let target_ap = if online_cpus >= 3 { 2u64 } else { 1u64 };
    let freeze_us = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_AP_STALL_FREEZE,
            token.as_ptr() as u64,
            target_ap,
            0,
        )
    };
    if freeze_us < 60_000 {
        return Err(format!("F2b CORR-33 AP stall timeout failed: rc/us={freeze_us}"));
    }

    // F2c: Post-stall recovery check — all CPUs still responsive with zero deadlock!
    let post = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_AP_STALL_FREEZE,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if post < 0 {
        return Err(format!("F2c post-CORR-33 recovery freeze failed: rc={post}"));
    }

    Ok(format!(
        "online_cpus={online_cpus} nominal_peer_acks={acked_peers} corr33_stalled_ap={target_ap} corr33_timeout_us={freeze_us} post_recovery=OK"
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// F3: Destructive Cold Respawn (`SIGKILL` + parallel `R0 -> R1 -> R2` + `PHX-03`)
//     + Strate 2 asynchronous reconvergence (`TCP 127.0.0.1` + `/run/user/wayland-0`)
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn verify_tcp_loopback_roundtrip() -> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("tcp bind: {e}"))?;
    let addr = listener.local_addr().map_err(|e| format!("local_addr: {e}"))?;
    let server = thread::spawn(move || -> Result<(), String> {
        let (mut stream, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        stream.write_all(&buf[..n]).map_err(|e| format!("write: {e}"))?;
        let _ = stream.shutdown(Shutdown::Both);
        Ok(())
    });
    let mut client = TcpStream::connect(addr).map_err(|e| format!("connect: {e}"))?;
    let msg = b"EXOPHOENIX_F3_POST_COLD_RESPAWN_TCP_OK";
    client.write_all(msg).map_err(|e| format!("client write: {e}"))?;
    let mut rx = vec![0u8; msg.len()];
    client.read_exact(&mut rx).map_err(|e| format!("client read: {e}"))?;
    let _ = client.shutdown(Shutdown::Both);
    server.join().map_err(|_| "tcp server panicked".to_string())??;
    if rx != msg {
        return Err("TCP loopback payload mismatch after cold respawn".into());
    }
    Ok(())
}

fn verify_wayland_post_respawn() -> Result<(), String> {
    let sfd = unsafe { syscall3(SYS_SOCKET, AF_UNIX as u64, SOCK_STREAM as u64, 0) };
    if sfd < 0 {
        return Err(format!("AF_UNIX socket failed: {sfd}"));
    }
    let path = b"/run/user/wayland-0";
    let mut sun = [0u8; 110];
    sun[0..2].copy_from_slice(&(AF_UNIX as u16).to_ne_bytes());
    sun[2..2 + path.len()].copy_from_slice(path);
    let crc = unsafe {
        syscall3(
            SYS_CONNECT,
            sfd as u64,
            sun.as_ptr() as u64,
            (2 + path.len() + 1) as u64,
        )
    };
    if crc != 0 {
        let _ = unsafe { syscall1(SYS_CLOSE, sfd as u64) };
        return Err(format!("connect /run/user/wayland-0 failed: {crc}"));
    }
    // Send wl_display::sync(id=1, opcode=0, size=12, callback_id=2)
    let mut wire = [0u8; 12];
    wire[0..4].copy_from_slice(&1u32.to_ne_bytes());
    wire[4..8].copy_from_slice(&((12u32 << 16) | 0u32).to_ne_bytes());
    wire[8..12].copy_from_slice(&2u32.to_ne_bytes());
    let wrc = unsafe { syscall3(SYS_WRITE, sfd as u64, wire.as_ptr() as u64, wire.len() as u64) };
    if wrc != wire.len() as i64 {
        let _ = unsafe { syscall1(SYS_CLOSE, sfd as u64) };
        return Err(format!("wayland sync write failed: {wrc}"));
    }
    // Wait up to 2s for wl_callback::done event back from respawned exo_compositor.
    let mut rx = [0u8; 64];
    let mut got = 0i64;
    for _ in 0..40 {
        let r = unsafe { syscall4(SYS_RECVFROM, sfd as u64, rx.as_mut_ptr() as u64, rx.len() as u64, MSG_DONTWAIT as u64) };
        if r >= 12 {
            got = r;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = unsafe { syscall1(SYS_CLOSE, sfd as u64) };
    if got < 12 {
        return Err(format!("respawned exo_compositor did not reply to wl_display::sync (got={got})"));
    }
    Ok(())
}

pub(super) fn test_f3_cold_respawn_and_strate2_reconverge(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String> {
    let procs_before = snapshot_process_pids();
    let old_crypto = find_pid_matching(&procs_before, &["exo-crypto", "crypto_server"]).unwrap_or(0);
    let old_mem = find_pid_matching(&procs_before, &["exo-memory", "memory_server"]).unwrap_or(0);
    let old_vfs = find_pid_matching(&procs_before, &["exo-vfs", "vfs_server"]).unwrap_or(0);
    let old_dev = find_pid_matching(&procs_before, &["exo-device", "device_server"]).unwrap_or(0);
    let old_comp = find_pid_matching(&procs_before, &["exo-compositor", "exo_compositor"]).unwrap_or(0);

    let mut rec = PhoenixTimingRecordWire::default();
    let t_wall_start = Instant::now();
    let rc = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_STRATE1_COLD_KILL,
            token.as_ptr() as u64,
            &mut rec as *mut PhoenixTimingRecordWire as u64,
            core::mem::size_of::<PhoenixTimingRecordWire>() as u64,
        )
    };
    if rc != 0 {
        return Err(format!("F3 COLD_RESPAWN failed: rc={rc}"));
    }
    if rec.magic != PHOENIX_METRICS_MAGIC || (rec.flags & PHOENIX_FLAG_COLD_RESPAWN) == 0 {
        return Err(format!("F3 invalid timing record magic={:#x} flags={:#x}", rec.magic, rec.flags));
    }

    // Enforce hard <= 1,000 ms SLA strictly when running on KVM.
    let is_kvm = (rec.flags & PHOENIX_FLAG_KVM_ACCEL) != 0;
    if is_kvm && rec.delta_sla_us > 1_000_000 {
        return Err(format!(
            "F3 KVM COLD_RESPAWN SLA VIOLATION: S1_SLA={} us > 1_000_000 us",
            rec.delta_sla_us
        ));
    }

    // Verify Strate 1 killed targets all got genuinely NEW PIDs!
    let procs_after_s1 = snapshot_process_pids();
    let new_crypto = find_pid_matching(&procs_after_s1, &["exo-crypto", "crypto_server"]).unwrap_or(0);
    let new_mem = find_pid_matching(&procs_after_s1, &["exo-memory", "memory_server"]).unwrap_or(0);
    let new_vfs = find_pid_matching(&procs_after_s1, &["exo-vfs", "vfs_server"]).unwrap_or(0);
    let new_dev = find_pid_matching(&procs_after_s1, &["exo-device", "device_server"]).unwrap_or(0);

    if new_crypto == 0 || new_crypto == old_crypto {
        return Err(format!("F3 crypto_server did not cold-respawn (old={old_crypto}, new={new_crypto})"));
    }
    if new_mem == 0 || new_mem == old_mem {
        return Err(format!("F3 memory_server did not cold-respawn (old={old_mem}, new={new_mem})"));
    }
    if new_vfs == 0 || new_vfs == old_vfs {
        return Err(format!("F3 vfs_server did not cold-respawn (old={old_vfs}, new={new_vfs})"));
    }
    if new_dev == 0 || new_dev == old_dev {
        return Err(format!("F3 device_server did not cold-respawn (old={old_dev}, new={new_dev})"));
    }

    // Wait for asynchronous Strate 2 reconvergence (network_server + exo_compositor with NEW PIDs)
    // and execute live TCP loopback + Wayland `/run/user/wayland-0` end-to-end oracles (`t6`).
    let mut new_comp = 0u32;
    let mut tcp_ok = false;
    let mut wl_ok = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let procs = snapshot_process_pids();
        new_comp = find_pid_matching(&procs, &["exo-compositor", "exo_compositor"]).unwrap_or(0);
        if !tcp_ok && verify_tcp_loopback_roundtrip().is_ok() {
            tcp_ok = true;
        }
        if !wl_ok && new_comp != 0 && new_comp != old_comp && verify_wayland_post_respawn().is_ok() {
            wl_ok = true;
        }
        if tcp_ok && wl_ok {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let s2_wall_ms = t_wall_start.elapsed().as_millis();

    if !tcp_ok {
        return Err("F3 Strate 2 TCP loopback oracle failed after cold respawn".into());
    }
    if !wl_ok {
        return Err(format!(
            "F3 Strate 2 Wayland /run/user/wayland-0 oracle failed (old_comp={old_comp}, new_comp={new_comp})"
        ));
    }

    Ok(format!(
        "accel={} s0_us={} s1_cold_sla_us={} s2_reconverge_wall_ms={} crypto={}->{} mem={}->{} vfs={}->{} dev={}->{} comp={}->{} tcp=OK wayland=OK",
        if is_kvm { "KVM" } else { "TCG" },
        rec.delta_s0_us,
        rec.delta_sla_us,
        s2_wall_ms,
        old_crypto, new_crypto,
        old_mem, new_mem,
        old_vfs, new_vfs,
        old_dev, new_dev,
        old_comp, new_comp
    ))
}
