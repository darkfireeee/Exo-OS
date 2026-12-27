//! The network, from outside of the machine.

use crate::raw::*;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};
use super::run::{FAULT_STRATE1_COLD_KILL, find_pid_matching, mint_fault_cap, snapshot_process_pids};

// ─────────────────────────────────────────────────────────────────────────────
// External Hardware NIC + Strict VT-d End-to-End Verification (`--net-vtd-e2e`)
// ─────────────────────────────────────────────────────────────────────────────

fn run_external_tcp_and_udp_roundtrip(target: &str, phase_seed: u8) -> Result<(usize, usize), String> {
    // 1. Wait up to 25s for DHCP + ARP + TCP handshake to external host (`10.0.2.2:<PORT>`).
    let connect_deadline = Instant::now() + Duration::from_secs(25);
    let mut stream = loop {
        match TcpStream::connect(target) {
            Ok(s) => break s,
            Err(e) => {
                if Instant::now() >= connect_deadline {
                    return Err(format!("TCP connect to {target} timed out: {e}"));
                }
                thread::sleep(Duration::from_millis(300));
            }
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    // 2. Length-prefixed TCP echo across 3 sizes: 64 B, 4 KiB, and 64 KiB (multi-segment sliding window).
    let mut total_tcp_bytes = 0usize;
    for &size in &[64usize, 4096usize, 65536usize] {
        let payload: Vec<u8> = (0..size)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 5) ^ (phase_seed as usize).wrapping_mul(37)) & 0xFF) as u8)
            .collect();
        let header = (size as u32).to_be_bytes();
        stream
            .write_all(&header)
            .map_err(|e| format!("TCP write len header ({size}): {e}"))?;
        stream
            .write_all(&payload)
            .map_err(|e| format!("TCP write payload ({size}): {e}"))?;

        let mut rx_header = [0u8; 4];
        stream
            .read_exact(&mut rx_header)
            .map_err(|e| format!("TCP read len header ({size}): {e}"))?;
        let rx_len = u32::from_be_bytes(rx_header) as usize;
        if rx_len != size {
            return Err(format!("TCP echo length mismatch: sent={size} got={rx_len}"));
        }
        let mut rx_buf = vec![0u8; size];
        stream
            .read_exact(&mut rx_buf)
            .map_err(|e| format!("TCP read payload ({size}): {e}"))?;
        if rx_buf != payload {
            let first_diff = rx_buf
                .iter()
                .zip(payload.iter())
                .position(|(a, b)| a != b)
                .unwrap_or(0);
            return Err(format!(
                "TCP echo byte mismatch at offset {first_diff}/{size}: got={:#04x} exp={:#04x}",
                rx_buf[first_diff], payload[first_diff]
            ));
        }
        total_tcp_bytes += size;
    }
    let _ = stream.shutdown(Shutdown::Both);

    // 3. Real external UDP echo: 16 datagrams (64 B .. 1024 B) verified byte-for-byte.
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("UDP bind: {e}"))?;
    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
    let mut rx_dgram = [0u8; 1500];
    let mut udp_ok = 0usize;
    for seq in 0..16usize {
        let size = (seq + 1) * 64;
        let mut tx = vec![0u8; size];
        tx[0..4].copy_from_slice(b"EXOU");
        tx[4] = phase_seed;
        tx[5] = seq as u8;
        for (i, b) in tx[6..].iter_mut().enumerate() {
            *b = ((i.wrapping_mul(73) ^ (seq * 19) ^ (phase_seed as usize)) & 0xFF) as u8;
        }
        let mut matched = false;
        for _attempt in 0..4 {
            sock.send_to(&tx, target)
                .map_err(|e| format!("UDP send_to seq={seq} size={size}: {e}"))?;
            match sock.recv_from(&mut rx_dgram) {
                Ok((n, _peer)) if n == size && rx_dgram[..n] == tx[..] => {
                    matched = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => continue,
            }
        }
        if !matched {
            return Err(format!("UDP echo failed on seq={seq} size={size} to {target}"));
        }
        udp_ok += 1;
    }

    Ok((total_tcp_bytes, udp_ok))
}

pub fn run_net_vtd_e2e(
    target: &str,
    with_soft_phoenix: bool,
    with_cold_respawn: bool,
    exit_qemu: bool,
) -> ! {
    exo_log_line(&format!(
        "[EXO_NET_E2E] START TARGET={target} SOFT_PHOENIX={} COLD_RESPAWN={}",
        u8::from(with_soft_phoenix),
        u8::from(with_cold_respawn)
    ));
    let mut pass = 0usize;
    let mut fail = 0usize;
    let mut total = 0usize;

    // Phase 1: Baseline real external TCP 64KiB + 16 UDP datagrams under strict TT_TRANSLATED VT-d.
    total += 1;
    let t0 = Instant::now();
    match run_external_tcp_and_udp_roundtrip(target, 1) {
        Ok((tcp_bytes, udp_ok)) => {
            pass += 1;
            exo_log_line(&format!(
                "[EXO_NET_E2E] PHASE=pre PASS DURATION_MS={} TCP_BYTES={tcp_bytes} UDP_DATAGRAMS={udp_ok}",
                t0.elapsed().as_millis()
            ));
        }
        Err(err) => {
            fail += 1;
            exo_log_line(&format!(
                "[EXO_NET_E2E] PHASE=pre FAIL DURATION_MS={} DETAIL=\"{err}\"",
                t0.elapsed().as_millis()
            ));
        }
    }

    // Phase 2 (optional): SOFT_FORCE ExoPhoenix switch -> verify external NIC TCP + UDP survives!
    if with_soft_phoenix && fail == 0 {
        total += 1;
        let t1 = Instant::now();
        let rc = unsafe { syscall3(SYS_PHOENIX_FORCE, 1, 0, 0) };
        if rc != 0 {
            fail += 1;
            exo_log_line(&format!(
                "[EXO_NET_E2E] PHASE=post_soft FAIL DURATION_MS={} DETAIL=\"SYS_PHOENIX_FORCE failed rc={rc}\"",
                t1.elapsed().as_millis()
            ));
        } else {
            match run_external_tcp_and_udp_roundtrip(target, 2) {
                Ok((tcp_bytes, udp_ok)) => {
                    pass += 1;
                    exo_log_line(&format!(
                        "[EXO_NET_E2E] PHASE=post_soft PASS DURATION_MS={} TCP_BYTES={tcp_bytes} UDP_DATAGRAMS={udp_ok}",
                        t1.elapsed().as_millis()
                    ));
                }
                Err(err) => {
                    fail += 1;
                    exo_log_line(&format!(
                        "[EXO_NET_E2E] PHASE=post_soft FAIL DURATION_MS={} DETAIL=\"{err}\"",
                        t1.elapsed().as_millis()
                    ));
                }
            }
        }
    }

    // Phase 3 (optional): COLD_RESPAWN (`F3`) killing network_server -> new PID + new NetBufPool ->
    // NIC driver clean reset & rebind -> verify external NIC TCP 64KiB + 16 UDP datagrams reconverges!
    if with_cold_respawn && fail == 0 {
        total += 1;
        let t2 = Instant::now();
        let procs_before = snapshot_process_pids();
        let old_net = find_pid_matching(&procs_before, &["exo-network", "network_server"]).unwrap_or(0);
        match mint_fault_cap() {
            Err(err) => {
                fail += 1;
                exo_log_line(&format!(
                    "[EXO_NET_E2E] PHASE=post_cold FAIL DURATION_MS={} DETAIL=\"{err}\"",
                    t2.elapsed().as_millis()
                ));
            }
            Ok(token) => {
                let rc = unsafe {
                    syscall4(
                        SYS_EXOPHOENIX_TEST,
                        FAULT_STRATE1_COLD_KILL,
                        token.as_ptr() as u64,
                        0,
                        0,
                    )
                };
                if rc != 0 {
                    fail += 1;
                    exo_log_line(&format!(
                        "[EXO_NET_E2E] PHASE=post_cold FAIL DURATION_MS={} DETAIL=\"COLD_RESPAWN rc={rc}\"",
                        t2.elapsed().as_millis()
                    ));
                } else {
                    // Wait for network_server to respawn with a genuinely NEW PID.
                    let pid_deadline = Instant::now() + Duration::from_secs(20);
                    let mut new_net = 0u32;
                    while Instant::now() < pid_deadline {
                        let procs = snapshot_process_pids();
                        new_net = find_pid_matching(&procs, &["exo-network", "network_server"])
                            .unwrap_or(0);
                        if new_net != 0 && new_net != old_net {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    if new_net == 0 || new_net == old_net {
                        fail += 1;
                        exo_log_line(&format!(
                            "[EXO_NET_E2E] PHASE=post_cold FAIL DURATION_MS={} DETAIL=\"network_server did not respawn (old={old_net}, new={new_net})\"",
                            t2.elapsed().as_millis()
                        ));
                    } else {
                        match run_external_tcp_and_udp_roundtrip(target, 3) {
                            Ok((tcp_bytes, udp_ok)) => {
                                pass += 1;
                                exo_log_line(&format!(
                                    "[EXO_NET_E2E] PHASE=post_cold PASS DURATION_MS={} NET_PID={old_net}->{new_net} TCP_BYTES={tcp_bytes} UDP_DATAGRAMS={udp_ok}",
                                    t2.elapsed().as_millis()
                                ));
                            }
                            Err(err) => {
                                fail += 1;
                                exo_log_line(&format!(
                                    "[EXO_NET_E2E] PHASE=post_cold FAIL DURATION_MS={} NET_PID={old_net}->{new_net} DETAIL=\"{err}\"",
                                    t2.elapsed().as_millis()
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    exo_log_line(&format!(
        "[EXO_NET_E2E] SUMMARY PASS={pass} FAIL={fail} TOTAL={total}"
    ));
    if exit_qemu {
        compliance_exit_qemu(fail == 0 && total > 0);
    }
    std::process::exit(if fail == 0 && total > 0 { 0 } else { 1 });
}
