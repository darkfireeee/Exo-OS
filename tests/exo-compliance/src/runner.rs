//! The list of the cases, and one process for each.

use super::raw::*;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::process::Command;
use std::thread;
use std::time::Instant;
use super::{SELF_BIN, inet6, main};
use super::inet::{t5_tcp_loopback_1mb_and_epoll, t5_udp_large_dns_hostname};
use super::posix_files::{t3_flock_multiprocess, t3_fs_honest_posix};
use super::runtime::{
    t0_boot_layout, t1_core_runtime, t2_guard_page_sigsegv, t6_dynamic_loader_and_musl,
};
use super::signals::{t2_signals_fpu_mask, t2_threads_tls_sync};
use super::unix::{t4_epoll_event_driven, t4_unix_dgram_scm_rights, t4_wayland_live_ipc};

pub(super) struct CaseSpec {
    tier: &'static str,
    pub(super) name: &'static str,
    expect_sigsegv: bool,
}

const CASES: &[CaseSpec] = &[
    CaseSpec { tier: "T0", name: "t0_boot_layout", expect_sigsegv: false },
    CaseSpec { tier: "T1", name: "t1_core_runtime", expect_sigsegv: false },
    CaseSpec { tier: "T2", name: "t2_threads_tls_sync", expect_sigsegv: false },
    CaseSpec { tier: "T2", name: "t2_signals_fpu_mask", expect_sigsegv: false },
    CaseSpec { tier: "T2", name: "t2_guard_page_sigsegv", expect_sigsegv: true },
    CaseSpec { tier: "T3", name: "t3_fs_honest_posix", expect_sigsegv: false },
    CaseSpec { tier: "T3", name: "t3_flock_multiprocess", expect_sigsegv: false },
    CaseSpec { tier: "T4", name: "t4_unix_dgram_scm_rights", expect_sigsegv: false },
    CaseSpec { tier: "T4", name: "t4_epoll_event_driven", expect_sigsegv: false },
    CaseSpec { tier: "T4", name: "t4_wayland_live_ipc", expect_sigsegv: false },
    CaseSpec { tier: "T5", name: "t5_tcp_loopback_1mb_and_epoll", expect_sigsegv: false },
    CaseSpec { tier: "T5", name: "t5_udp_large_dns_hostname", expect_sigsegv: false },
    CaseSpec { tier: "T5", name: "t5_inet6", expect_sigsegv: false },
    CaseSpec { tier: "T6", name: "t6_dynamic_loader_and_musl", expect_sigsegv: false },
];

pub(super) fn run_supervisor(exit_qemu: bool) {
    let _ = fs::create_dir_all("/tmp");
    exo_log_line("[EXO_TEST] START SUITE=exo-std-compliance");
    let mut pass = 0usize;
    let mut fail = 0usize;

    for spec in CASES {
        let start = Instant::now();
        if spec.expect_sigsegv {
            let output = Command::new(SELF_BIN)
                .arg("--case")
                .arg(spec.name)
                .output();
            let ms = start.elapsed().as_millis();
            match output {
                Ok(out) => {
                    let status_str = out.status.to_string();
                    let ok = status_str.contains("signal: 11") || out.status.code() == Some(139);
                    if ok {
                        pass += 1;
                        exo_log_line(&format!(
                            "[EXO_TEST] CASE={} TIER={} RESULT=PASS DURATION_MS={}",
                            spec.name, spec.tier, ms
                        ));
                    } else {
                        fail += 1;
                        let stderr_s = String::from_utf8_lossy(&out.stderr);
                        let detail = stderr_s.trim().replace('\n', " | ");
                        exo_log_line(&format!(
                            "[EXO_TEST] CASE={} TIER={} RESULT=FAIL DURATION_MS={} STATUS=\"{}\" DETAIL=\"{}\"",
                            spec.name, spec.tier, ms, status_str, detail
                        ));
                    }
                }
                Err(e) => {
                    fail += 1;
                    exo_log_line(&format!(
                        "[EXO_TEST] CASE={} TIER={} RESULT=FAIL DURATION_MS={} DETAIL=\"spawn failed: {}\"",
                        spec.name, spec.tier, ms, e
                    ));
                }
            }
        } else {
            let res = run_case(spec.name);
            let ms = start.elapsed().as_millis();
            match res {
                Ok(()) => {
                    pass += 1;
                    exo_log_line(&format!(
                        "[EXO_TEST] CASE={} TIER={} RESULT=PASS DURATION_MS={}",
                        spec.name, spec.tier, ms
                    ));
                }
                Err(detail) => {
                    fail += 1;
                    let clean = detail.trim().replace('\n', " | ");
                    exo_log_line(&format!(
                        "[EXO_TEST] CASE={} TIER={} RESULT=FAIL DURATION_MS={} DETAIL=\"{}\"",
                        spec.name, spec.tier, ms, clean
                    ));
                }
            }
        }
    }

    exo_log_line(&format!(
        "[EXO_TEST] SUMMARY PASS={} FAIL={} TOTAL={}",
        pass,
        fail,
        CASES.len()
    ));

    if exit_qemu {
        compliance_exit_qemu(fail == 0);
    }
    std::process::exit(if fail == 0 { 0 } else { 1 });
}

pub(super) fn run_helper(args: &[String]) {
    match args.first().map(|s| s.as_str()) {
        Some("echo-pipe") => {
            if let Ok(v) = env::var("EXO_COMP_ENV") {
                let _ = writeln!(io::stderr(), "ENV={v}");
            }
            let mut stdin = io::stdin().lock();
            let mut stdout = io::stdout().lock();
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if stdout.write_all(&buf[..n]).is_err() {
                            std::process::exit(2);
                        }
                    }
                    Err(_) => std::process::exit(3),
                }
            }
            let _ = stdout.flush();
            std::process::exit(0);
        }
        Some("exit42") => std::process::exit(42),
        Some("flock-child") => {
            let path = args.get(1).expect("flock path");
            let file = OpenOptions::new().read(true).write(true).open(path).expect("open lock");
            let fd = file.as_raw_fd() as u64;
            let nb = unsafe { syscall2(SYS_FLOCK, fd, LOCK_EX | LOCK_NB) };
            if nb != EAGAIN {
                eprintln!("expected EAGAIN (-11) on LOCK_EX|LOCK_NB, got {nb}");
                std::process::exit(2);
            }
            println!("BLOCKING");
            let _ = io::stdout().flush();
            let blk = unsafe { syscall2(SYS_FLOCK, fd, LOCK_EX) };
            if blk != 0 {
                eprintln!("blocking flock failed: {blk}");
                std::process::exit(3);
            }
            let _ = unsafe { syscall2(SYS_FLOCK, fd, LOCK_UN) };
            std::process::exit(0);
        }
        _ => std::process::exit(99),
    }
}

pub(super) fn run_case(name: &str) -> Result<(), String> {
    match name {
        "t0_boot_layout" => t0_boot_layout(),
        "t1_core_runtime" => t1_core_runtime(),
        "t2_threads_tls_sync" => t2_threads_tls_sync(),
        "t2_signals_fpu_mask" => t2_signals_fpu_mask(),
        "t2_guard_page_sigsegv" => t2_guard_page_sigsegv(),
        "t3_fs_honest_posix" => t3_fs_honest_posix(),
        "t3_flock_multiprocess" => t3_flock_multiprocess(),
        "t4_unix_dgram_scm_rights" => t4_unix_dgram_scm_rights(),
        "t4_epoll_event_driven" => t4_epoll_event_driven(),
        "t4_wayland_live_ipc" => t4_wayland_live_ipc(),
        "t5_tcp_loopback_1mb_and_epoll" => t5_tcp_loopback_1mb_and_epoll(),
        "t5_udp_large_dns_hostname" => t5_udp_large_dns_hostname(),
        "t5_inet6" => inet6::t5_inet6(),
        "t6_dynamic_loader_and_musl" => t6_dynamic_loader_and_musl(),
        other => Err(format!("unknown case: {other}")),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// T6: Dynamic loader (/lib/ld-exo.so) & musl-exo verification probes
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn run_self_check() -> Result<String, String> {
    use std::cell::Cell;
    thread_local! {
        static OWN_TLS: Cell<u64> = const { Cell::new(0x5049_455F_544C_5331) };
    }
    let code_addr = main as *const () as usize;
    if code_addr < 0x0000_0100_0000_0000 {
        return Err(format!("the program is at {code_addr:#x}, below 0x10000000000"));
    }
    let main_tls = OWN_TLS.with(|c| {
        let v = c.get();
        c.set(v ^ 0xFF);
        v
    });
    if main_tls != 0x5049_455F_544C_5331 {
        return Err(format!("main TLS init mismatch: {main_tls:#x}"));
    }
    let worker_tls = thread::spawn(|| OWN_TLS.with(|c| c.get()))
        .join()
        .map_err(|_| "worker thread panic".to_string())?;
    if worker_tls != 0x5049_455F_544C_5331 {
        return Err(format!("worker TLS init mismatch: {worker_tls:#x}"));
    }
    let bt = std::backtrace::Backtrace::force_capture();
    let bt_text = format!("{bt:#}");
    let bt_frames = bt_text.lines().filter(|l| l.contains("0x")).count();
    if bt.status() != std::backtrace::BacktraceStatus::Captured || bt_frames < 3 {
        return Err(format!(
            "Backtrace capture failed: status={:?} frames={bt_frames} text={bt_text:?}",
            bt.status()
        ));
    }
    Ok(format!("[EXO_SELF] ALL_PASS addr={code_addr:#x} bt_frames={bt_frames}"))
}
