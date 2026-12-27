//! The spare kernel takes over.

use crate::raw::*;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

// ─────────────────────────────────────────────────────────────────────────────
// S6: Live ExoPhoenix 3-Strata switch under active Strate 2 load + ExoLedger
// ─────────────────────────────────────────────────────────────────────────────

fn invoke_phoenix_force() -> Result<PhoenixTimingRecordWire, String> {
    let mut rec = PhoenixTimingRecordWire::default();
    let rc = unsafe {
        syscall3(
            SYS_PHOENIX_FORCE,
            1, // PHOENIX_REASON_FORCE_SYSCALL
            &mut rec as *mut PhoenixTimingRecordWire as u64,
            core::mem::size_of::<PhoenixTimingRecordWire>() as u64,
        )
    };
    if rc != 0 {
        return Err(format!("SYS_PHOENIX_FORCE (523) failed: rc={rc}"));
    }
    if rec.magic != PHOENIX_METRICS_MAGIC {
        return Err(format!("invalid PhoenixTimingRecord magic: {:#x}", rec.magic));
    }
    if (rec.flags & 1) != 0 {
        return Err(format!("ExoPhoenix cycle {} returned DEGRADED=1", rec.cycle_id));
    }
    Ok(rec)
}

fn spawn_strate2_load(stop: Arc<AtomicBool>) -> Vec<thread::JoinHandle<()>> {
    let mut handles = Vec::new();

    // Load 1: Loopback TCP echo activity (deadlock-free shutdown: client stops first, server drains)
    let s1 = Arc::clone(&stop);
    handles.push(thread::spawn(move || {
        if let Ok(listener) = TcpListener::bind("127.0.0.1:0") {
            let _ = listener.set_nonblocking(true);
            if let Ok(addr) = listener.local_addr() {
                let s_cli = Arc::clone(&s1);
                let cli_done = Arc::new(AtomicBool::new(false));
                let cli_done_w = Arc::clone(&cli_done);
                let cli = thread::spawn(move || {
                    while !s_cli.load(Ordering::Relaxed) {
                        if let Ok(mut stream) =
                            TcpStream::connect_timeout(&addr, Duration::from_millis(200))
                        {
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                            let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                            let _ = stream.write_all(b"STRATE2_LOAD_PING");
                            let _ = stream.shutdown(Shutdown::Write);
                            let mut rb = [0u8; 32];
                            let _ = stream.read(&mut rb);
                        }
                        thread::sleep(Duration::from_millis(40));
                    }
                    cli_done_w.store(true, Ordering::Release);
                });
                let mut drain_deadline: Option<Instant> = None;
                while !cli_done.load(Ordering::Acquire) {
                    if s1.load(Ordering::Relaxed) {
                        let dl = *drain_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                        if Instant::now() >= dl {
                            break;
                        }
                    }
                    if let Ok((mut conn, _)) = listener.accept() {
                        let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = conn.set_write_timeout(Some(Duration::from_millis(200)));
                        let mut rb = [0u8; 64];
                        if let Ok(n) = conn.read(&mut rb) {
                            let _ = conn.write_all(&rb[..n]);
                        }
                    } else {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                let _ = cli.join();
            }
        }
    }));

    // Load 2: Active Wayland client roundtrips on /run/user/wayland-0
    let s2 = Arc::clone(&stop);
    handles.push(thread::spawn(move || {
        while !s2.load(Ordering::Relaxed) {
            let _ = crate::t4_wayland_live_ipc();
            thread::sleep(Duration::from_millis(50));
        }
    }));

    // Load 3 & 4: Concurrent userspace compute/allocation workers
    let counter = Arc::new(AtomicUsize::new(0));
    for _ in 0..2 {
        let sw = Arc::clone(&stop);
        let cw = Arc::clone(&counter);
        handles.push(thread::spawn(move || {
            let mut v = vec![0u8; 4096];
            while !sw.load(Ordering::Relaxed) {
                for (i, b) in v.iter_mut().enumerate() {
                    *b = (*b).wrapping_add((i & 0xFF) as u8);
                }
                cw.fetch_add(1, Ordering::Relaxed);
                thread::sleep(Duration::from_millis(40));
            }
        }));
    }

    handles
}

pub(super) fn test_s6_exophoenix_live_and_ledger() -> Result<(), String> {
    let stop = Arc::new(AtomicBool::new(false));
    let workers = spawn_strate2_load(Arc::clone(&stop));
    thread::sleep(Duration::from_millis(40));

    let r1 = invoke_phoenix_force();
    let r2 = invoke_phoenix_force();

    stop.store(true, Ordering::Relaxed);
    for h in workers {
        let _ = h.join();
    }

    let r1 = r1?;
    let r2 = r2?;
    if r2.cycle_id <= r1.cycle_id {
        return Err(format!("non-monotonic cycle_id: {} -> {}", r1.cycle_id, r2.cycle_id));
    }
    if r2.crypto_epoch_id <= r1.crypto_epoch_id {
        return Err(format!(
            "non-monotonic crypto epoch_id: {} -> {}",
            r1.crypto_epoch_id, r2.crypto_epoch_id
        ));
    }

    // Verify SSR readback via SYS_EXOPHOENIX_TEST(0)
    let mut stored = PhoenixTimingRecordWire::default();
    let ssr_rc = unsafe {
        syscall3(
            SYS_EXOPHOENIX_TEST,
            0,
            &mut stored as *mut PhoenixTimingRecordWire as u64,
            core::mem::size_of::<PhoenixTimingRecordWire>() as u64,
        )
    };
    if ssr_rc <= 0 || stored.cycle_id != r2.cycle_id || stored.crypto_epoch_id != r2.crypto_epoch_id {
        return Err(format!("SSR metrics readback mismatch: rc={ssr_rc}"));
    }

    // Verify ExoLedger BLAKE3 chain integrity post-switch
    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger <= 0 {
        return Err(format!("ExoLedger chain invalid post-switch: {ledger}"));
    }

    // Verify Wayland still alive after switches
    crate::t4_wayland_live_ipc()
        .map_err(|e| format!("post-switch Wayland check failed: {e}"))?;
    Ok(())
}

pub fn run_phoenix_bench(with_strate2_load: bool) -> ! {
    let label = if with_strate2_load { "CAS_B" } else { "CAS_A" };
    let stop = Arc::new(AtomicBool::new(false));
    let workers = if with_strate2_load {
        let w = spawn_strate2_load(Arc::clone(&stop));
        thread::sleep(Duration::from_millis(60));
        w
    } else {
        Vec::new()
    };

    let mut ok = true;
    for i in 0..5 {
        match invoke_phoenix_force() {
            Ok(rec) => {
                println!(
                    "[PHOENIX_BENCH] {} ITER={} CYCLE={} S0_US={} SLA_US={} EPOCH={}",
                    label,
                    i + 1,
                    rec.cycle_id,
                    rec.delta_s0_us,
                    rec.delta_sla_us,
                    rec.crypto_epoch_id
                );
            }
            Err(e) => {
                eprintln!("[PHOENIX_BENCH] {} ITER={} FAIL: {}", label, i + 1, e);
                ok = false;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }

    stop.store(true, Ordering::Relaxed);
    for h in workers {
        let _ = h.join();
    }

    std::process::exit(if ok { 0 } else { 1 });
}
