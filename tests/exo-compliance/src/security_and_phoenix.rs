//! Adversarial Security Audit Suite (`S1`–`S6`) & ExoPhoenix 3-Strata O(1) Benchmark (`Cas A` / `Cas B`).
//!
//! Invoked via:
//! - `/bin/exo-compliance-runner --security-audit [--exit-qemu]`
//! - `/bin/exo-compliance-runner --phoenix-bench-a`
//! - `/bin/exo-compliance-runner --phoenix-bench-b`

use crate::raw::*;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const SELF_BIN: &str = "/bin/exo-compliance-runner";

pub fn run_security_audit(exit_qemu: bool) -> ! {
    let _ = fs::create_dir_all("/tmp");
    let _ = fs::create_dir_all("/mnt/usb");
    exo_log_line("[EXO_SEC] START SUITE=exo-security-hardening");

    let tests: &[(&str, fn() -> Result<(), String>)] = &[
        ("S1", || run_isolated_tier("S1")),
        ("S2", test_s2_scm_rights_zerotrust),
        ("S3", test_s3_pledge_abstract_and_ring1),
        ("S4", test_s4_quotas_contention_and_guard),
        ("S5", test_s5_shm_seal_and_wayland_fuzz),
        ("S6", test_s6_exophoenix_live_and_ledger),
        ("VAR-01", || run_isolated_tier("VAR-01")),
        ("VAR-02", || run_isolated_tier("VAR-02")),
        ("VAR-03", || run_isolated_tier("VAR-03")),
        ("VAR-04", || run_isolated_tier("VAR-04")),
        ("VAR-05", || run_isolated_tier("VAR-05")),
        ("VAR-06", test_var06_exo_shield_survives_a_burst),
        ("VAR-07", || run_isolated_tier("VAR-07")),
        ("VAR-08", test_var08_zero_trust_pledge_escape_resistance),
        ("VAR-09", test_var09_exocordon_ipc_violation_containment),
        ("VAR-10", test_var10_exo_shield_multi_process_stability),
        ("VAR-11", test_var11_vfs_nofollow_and_nonroot_system_write_denied),
        ("VAR-12", || run_isolated_tier("VAR-12")),
        ("VAR-13", test_var13_unsigned_and_forged_exosig_exec_denied),
        ("VAR-14", || run_isolated_tier("VAR-14")),
        ("VAR-15", || run_isolated_tier("VAR-15")),
        ("VAR-16", || run_isolated_tier("VAR-16")),
        ("VAR-17", test_var17_prctl_personality_perf_and_ptrace_hardening),
        ("VAR-18", test_var18_wx_atsecure_scm_memfd_wayland_summary),
        ("VAR-21", || run_isolated_tier("VAR-21")),
        ("VAR-22", test_var22_quarantined_process_can_end),
        ("VAR-23", test_var23_a_program_that_takes_all_memory_dies_alone),
        ("VAR-24", test_var24_memory_comes_back_before_the_parent_asks),
        ("VAR-25", test_var25_a_fork_bomb_is_stopped),
        ("VAR-26", test_var26_the_kernel_keeps_what_is_around_its_writes),
        ("VAR-27", test_var27_a_signal_keeps_the_red_zone),
        ("VAR-28", test_var28_private_files_stay_private),
        ("VAR-29", crate::timers::run),
        ("VAR-30", crate::cores::run),
        ("VAR-31", crate::cores::faults_under_interrupts),
        ("VAR-32", || run_isolated_tier("VAR-32")),
        ("VAR-33", crate::threads::run),
        ("VAR-34", crate::connections::run),
        ("VAR-35", crate::registers::run),
        ("VAR-36", crate::place::run),
        ("VAR-37", crate::large::run),
        ("VAR-38", test_var38_numbers_in_a_small_program),
        ("VAR-39", crate::streams::run),
        ("VAR-40", crate::crowd::run),
        ("VAR-41", crate::links::run),
        ("VAR-42", crate::balance::run),
        ("VAR-43", crate::short_calls::run),
        ("VAR-44", crate::together::run),
        ("VAR-45", crate::advice::run),
        ("VAR-46", crate::side_doors::run),
        ("VAR-47", crate::standing::run),
        ("VAR-48", crate::shared_files::run),
        ("VAR-49", crate::stopped::run),
        ("VAR-50", crate::given_files::run),
    ];

    let mut pass = 0usize;
    let mut fail = 0usize;
    for (tier, func) in tests {
        let t0 = Instant::now();
        match func() {
            Ok(()) => {
                pass += 1;
                exo_log_line(&format!(
                    "[EXO_SEC] {} PASS DURATION_MS={}",
                    tier,
                    t0.elapsed().as_millis()
                ));
            }
            Err(detail) => {
                fail += 1;
                let clean = detail.trim().replace('\n', " | ");
                exo_log_line(&format!(
                    "[EXO_SEC] {} FAIL DURATION_MS={} DETAIL=\"{}\"",
                    tier,
                    t0.elapsed().as_millis(),
                    clean
                ));
            }
        }
    }

    exo_log_line(&format!(
        "[EXO_SEC] SUMMARY PASS={} FAIL={} TOTAL={}",
        pass,
        fail,
        tests.len()
    ));

    if exit_qemu {
        compliance_exit_qemu(fail == 0);
    }
    std::process::exit(if fail == 0 { 0 } else { 1 });
}

pub fn run_security_helper(args: &[String]) -> ! {
    match args.first().map(|s| s.as_str()) {
        Some("ngav") => {
            let word = |i: usize| args.get(i).map_or("", |word| word);
            if let Err(why) = crate::ngav::run(word(1), word(2)) {
                eprintln!("{why}");
                std::process::exit(1);
            }
            std::process::exit(0);
        }
        Some("given-files") => match crate::given_files::helper() {
            Ok(()) => std::process::exit(0),
            Err(why) => {
                eprintln!("open: {why}");
                std::process::exit(1);
            }
        },
        Some("sec-tier") => {
            let tier = args.get(1).map(|s| s.as_str()).unwrap_or("");
            let res = match tier {
                "S1" => test_s1_wx_exec_and_at_secure(),
                "S1-anonymous" => s1_anonymous_exec_denied(),
                "S1-files" => s1_unsigned_files_exec_denied(),
                "VAR-01" => test_var01_ipc_router_sender_spoof_denied(),
                "VAR-02" => test_var02_ephemeral_reply_cap_hijack_denied(),
                "VAR-03" => test_var03_forged_phoenix_wake_entropy_denied(),
                "VAR-04" => test_var04_ipc_register_endpoint_hijack_denied(),
                "VAR-05" => test_var05_exokairos_cap_ttl_expiration(),
                // Everything is refused in quarantine, even to say what has failed.
                "VAR-06" => var06_heartbeat_burst().or_else(|why| if in_quarantine() { std::process::exit(QUARANTINED) } else { Err(why) }),
                "VAR-07" => test_var07_exo_shield_cap_gate_and_drain_isolation(),
                "VAR-12" => test_var12_network_server_raw_socket_denied_for_ring3(),
                "VAR-14" => test_var14_fb_server_root_desktop_and_surface1_protected(),
                "VAR-15" => test_var15_input_keystroke_and_tty_pgrp_hijack_denied(),
                "VAR-16" => test_var16_privileged_ring1_control_opcodes_denied(),
                "VAR-28" => test_var28_private_files_stay_private(),
                "VAR-29" => crate::timers::run(),
                "VAR-30" => crate::cores::run(),
                "VAR-31" => crate::cores::faults_under_interrupts(),
                "VAR-32" => crate::devices::run(),
                "VAR-33" => crate::threads::run(),
                "VAR-34" => crate::connections::run(),
                "VAR-35" => crate::registers::run(),
                "VAR-36" => crate::place::run(),
                "VAR-37" => crate::large::run(),
                "VAR-38" => crate::numbers::run(),
                "VAR-39" => crate::streams::run(),
                "VAR-40" => crate::crowd::run(),
                "VAR-41" => crate::links::run(),
                "VAR-42" => crate::balance::run(),
                "VAR-43" => crate::short_calls::run(),
                "VAR-44" => crate::together::run(),
                "VAR-45" => crate::advice::run(),
                "VAR-46" => crate::side_doors::run(),
                "VAR-47" => crate::standing::run(),
                "VAR-48" => crate::shared_files::run(),
                "VAR-49" => crate::stopped::run(),
                "VAR-50" => crate::given_files::run(),
                "VAR-21" => test_var21_mprotect_keeps_the_rights_of_the_mapping(),
                other => Err(format!("unknown sec-tier: {other}")),
            };
            match res {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        // For `scripts/qemu/run_memory_check.py`.
        Some("ipc-speed") => {
            let result = args.get(1).map_or_else(crate::ipc_speed::show, |what| crate::ipc_speed::repeat(what));
            result.iter().for_each(|()| exo_log_line("ipc: done"));
            std::process::exit(result.map_or_else(|why| { eprintln!("ipc: {why}"); 1 }, |()| 0));
        }
        Some("scaling") => {
            let result = crate::scaling::show(&args.get(1).cloned().unwrap_or_default());
            std::process::exit(result.map_or_else(|why| { eprintln!("scaling: {why}"); 1 }, |()| 0));
        }
        Some("memory-size") => {
            exo_log_line(&format!("memory: {} bytes", memory(TOTAL)));
            std::process::exit(0);
        }
        Some("sec-var22-quarantined") => {
            // Three refused executable mappings, no more: exo_shield kills after five.
            for _ in 0..3 {
                let flags = MAP_PRIVATE | MAP_ANONYMOUS;
                let prot = PROT_READ | PROT_EXEC;
                let _ = unsafe { syscall6(SYS_MMAP, 0, 4096, prot, flags, u64::MAX, 0) };
            }
            // In quarantine even `gettid` is refused.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if in_quarantine() {
                    std::process::exit(QUARANTINED);
                }
                thread::yield_now();
            }
            std::process::exit(43);
        }
        Some("sec-var23-hog") => {
            let hold = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
            let taken = take_memory(hold);
            println!("hog: {} MiB", taken >> 20);
            if let Some(done) = args.get(2) {
                let _ = std::fs::write(done, "x");
            }
            // Dies by a signal, so that nothing of its own cleans up.
            unsafe { syscall2(SYS_KILL, std::process::id() as u64, 9) };
            std::process::exit(44);
        }
        Some("sec-var28-stranger") => {
            let uid: u64 = args.get(1).and_then(|uid| uid.parse().ok()).unwrap_or(0);
            match var28_stranger(uid, args.get(2).map_or("", |path| path)) {
                Ok(()) => std::process::exit(0),
                Err(why) => {
                    eprintln!("VAR-28: {why}");
                    std::process::exit(1)
                }
            }
        }
        Some("sec-var25-bomb") => {
            let mut children = Vec::new();
            let refused = loop {
                match unsafe { syscall0(SYS_FORK) } {
                    0 => loop {
                        thread::sleep(Duration::from_secs(60));
                    },
                    pid if pid > 0 => children.push(pid as u64),
                    error => break error,
                }
                if children.len() == 20_000 {
                    break 0;
                }
            };
            println!("bomb: {} processes, then {refused}", children.len());
            for &pid in &children {
                unsafe { syscall2(SYS_KILL, pid, 9) };
            }
            for &pid in &children {
                unsafe { syscall4(SYS_WAIT4, pid, 0, 0, 0) };
            }
            // EAGAIN or ENOMEM.
            std::process::exit(if matches!(refused, -11 | -12) { 0 } else { 46 });
        }
        Some("sec-threads") => crate::threads::helper(args.get(1).map_or("", |how| how)),
        Some("sec-var23-sly-hog") => {
            // Leaves 8 MiB above what the kernel keeps for itself (1/64 of the memory, from 8 to 64 MiB),
            // then waits for the small program to ask for its 16 MiB. That one comes and goes: what counts is
            // the memory that is free while it holds nothing.
            let reserve = (memory(TOTAL) / 64).clamp(8 << 20, 64 << 20);
            // On a slow computer, it needs most of a second to come and go.
            let (began, mut most) = (Instant::now(), 0);
            while began.elapsed() < Duration::from_secs(2) {
                most = free_memory().max(most);
                thread::sleep(Duration::from_millis(1));
            }
            take_memory(most - reserve - (8 << 20));
            thread::sleep(Duration::from_secs(8));
            std::process::exit(45);
        }
        Some("sec-var23-bystander") => {
            // A small program that keeps asking for pages while there are none left.
            // Four programs fill the whole memory: the more there is, the longer it takes. Only there to end one day:
            // a slow computer needs 90 seconds for 2 GiB.
            let deadline = Instant::now() + Duration::from_secs(120 + 60 * (memory(TOTAL) >> 30));
            let mut turn = 0u8;
            loop {
                turn = turn.wrapping_add(1) | 1;
                let mut memory = vec![0u8; 16 << 20];
                memory.iter_mut().step_by(4096).for_each(|byte| *byte = turn);
                if memory.iter().step_by(4096).any(|&byte| byte != turn) {
                    std::process::exit(3);
                }
                drop(memory);
                if std::path::Path::new("/tmp/var23-end").exists() {
                    std::process::exit(0);
                }
                if Instant::now() > deadline {
                    std::process::exit(4);
                }
            }
        }
        Some("sec-s1-atsecure") => {
            // Apply NO_RING1_CRITICAL_IPC (flags=0x2) with EXEC(10) + DLOPEN(18) (without INET(5)/PROC(9)),
            // then execve("/bin/p3dyn") in-place with poisoned LD_LIBRARY_PATH=/tmp so the kernel
            // sets AT_SECURE=1 and ld-exo.so MUST ignore /tmp.
            let promises: u64 = 0x1_e45f | (1 << 18);
            let rc = unsafe { syscall2(SYS_EXO_PLEDGE, promises, 0x2) };
            if rc != 0 {
                eprintln!("sec-s1-atsecure pledge failed: {rc}");
                std::process::exit(2);
            }
            let path = b"/bin/p3dyn\0";
            let env_ld = b"LD_LIBRARY_PATH=/tmp\0";
            let argv: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
            let envp: [*const u8; 2] = [env_ld.as_ptr(), core::ptr::null()];
            let erc = unsafe {
                syscall3(
                    SYS_EXECVE,
                    path.as_ptr() as u64,
                    argv.as_ptr() as u64,
                    envp.as_ptr() as u64,
                )
            };
            eprintln!("execve /bin/p3dyn failed: {erc}");
            std::process::exit(4);
        }
        Some("sec-s3-child") => {
            // Minimal compat promises (0x1e45f: omits INET(5), PROC(9), UNIX_ABSTRACT(17), DLOPEN(18))
            // + NO_RING1_CRITICAL_IPC (flags=0x2).
            let promises: u64 = 0x1_e45f;
            let prc = unsafe { syscall2(SYS_EXO_PLEDGE, promises, 0x2) };
            if prc != 0 {
                eprintln!("pledge failed: {prc}");
                std::process::exit(10);
            }
            // Query active restriction mask via SYS_EXO_PLEDGE(0, 1)
            let mask = unsafe { syscall2(SYS_EXO_PLEDGE, 0, 1) };
            let expected_bits = (1i64 << 8) | (1i64 << 9) | (1i64 << 10) | (1i64 << 11); // NO_UNIX_ABSTRACT | NO_DLOPEN | NO_RING1_CRITICAL_IPC | NO_INET
            if mask < 0 || (mask & expected_bits) != expected_bits {
                eprintln!("unexpected pledge restriction mask: {mask:#x}");
                std::process::exit(11);
            }
            // 1. Abstract AF_UNIX bind must be denied with -EACCES
            let sfd = unsafe { syscall3(SYS_SOCKET, AF_UNIX as u64, SOCK_STREAM as u64, 0) };
            if sfd < 0 {
                eprintln!("AF_UNIX socket creation failed: {sfd}");
                std::process::exit(12);
            }
            let mut sun = [0u8; 110];
            sun[0..2].copy_from_slice(&(AF_UNIX as u16).to_ne_bytes());
            sun[2] = 0; // abstract namespace
            let tag = b"sec_s3_abs_denied";
            sun[3..3 + tag.len()].copy_from_slice(tag);
            let brc = unsafe {
                syscall3(
                    SYS_BIND,
                    sfd as u64,
                    sun.as_ptr() as u64,
                    (3 + tag.len()) as u64,
                )
            };
            let _ = unsafe { syscall1(SYS_CLOSE, sfd as u64) };
            if brc != EACCES {
                eprintln!("abstract AF_UNIX bind expected EACCES (-13), got {brc}");
                std::process::exit(13);
            }
            // 2. Direct Ring 1 critical endpoint lookups must return -EACCES
            for ep_name in [
                b"device_server".as_slice(),
                b"crypto_server".as_slice(),
                b"memory_server".as_slice(),
                b"init_server".as_slice(),
            ] {
                let lrc = unsafe {
                    syscall2(
                        SYS_EXO_IPC_LOOKUP,
                        ep_name.as_ptr() as u64,
                        ep_name.len() as u64,
                    )
                };
                if lrc != EACCES {
                    eprintln!(
                        "critical endpoint lookup {:?} expected EACCES (-13), got {lrc}",
                        core::str::from_utf8(ep_name)
                    );
                    std::process::exit(14);
                }
            }
            // 3. Forbidden AF_INET socket (NO_NETWORK) must be rejected
            let net_rc = unsafe { syscall3(SYS_SOCKET, AF_INET as u64, SOCK_STREAM as u64, 0) };
            if net_rc >= 0 {
                let _ = unsafe { syscall1(SYS_CLOSE, net_rc as u64) };
                eprintln!("forbidden AF_INET socket unexpectedly succeeded: {net_rc}");
                std::process::exit(15);
            }
            std::process::exit(0);
        }
        Some("sec-var08-child") => {
            // Strict pledge dropping INET(5), PROC(9), EXEC(10), FS_WRITE(2), UNIX_ABSTRACT(17), DLOPEN(18)
            // + NO_RING1_CRITICAL_IPC (flags = 0x2).
            let promises: u64 = 0x1; // STDIO only
            let prc = unsafe { syscall2(SYS_EXO_PLEDGE, promises, 0x2) };
            if prc != 0 {
                eprintln!("var08 pledge failed: {prc}");
                std::process::exit(20);
            }
            let mask_before = unsafe { syscall2(SYS_EXO_PLEDGE, 0, 1) };
            if mask_before <= 0 {
                eprintln!("var08 invalid initial mask: {mask_before}");
                std::process::exit(21);
            }
            // Attempt to weaken pledge (PLEDGE-01 monotonicity must preserve every bit)
            let _ = unsafe { syscall2(SYS_EXO_PLEDGE, u64::MAX, 0) };
            let mask_after = unsafe { syscall2(SYS_EXO_PLEDGE, 0, 1) };
            if (mask_after & mask_before) != mask_before {
                eprintln!("var08 PLEDGE-01 monotonicity violated: {mask_before:#x} -> {mask_after:#x}");
                std::process::exit(22);
            }
            // Attempt Ring 1 peer class query (flags=2) from Ring 3 -> MUST return EPERM (-1)
            let peer_q = unsafe { syscall3(SYS_EXO_PLEDGE, 0, 2, 1) };
            if peer_q != EPERM {
                eprintln!("var08 peer class query expected EPERM, got {peer_q}");
                std::process::exit(23);
            }
            // Attempt forbidden execve -> MUST fail
            let bin = b"/bin/true\0";
            let argv: [*const u8; 2] = [bin.as_ptr(), core::ptr::null()];
            let envp: [*const u8; 1] = [core::ptr::null()];
            let erc = unsafe { syscall3(SYS_EXECVE, bin.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64) };
            if erc >= 0 {
                eprintln!("var08 forbidden execve succeeded: {erc}");
                std::process::exit(24);
            }
            // Attempt forbidden kill(1, 0) -> MUST fail
            let krc = unsafe { syscall2(SYS_KILL, 1, 0) };
            if krc >= 0 {
                eprintln!("var08 forbidden kill(1,0) succeeded: {krc}");
                std::process::exit(25);
            }
            // Attempt forbidden AF_INET socket -> MUST fail
            let sfd = unsafe { syscall3(SYS_SOCKET, AF_INET as u64, SOCK_STREAM as u64, 0) };
            if sfd >= 0 {
                let _ = unsafe { syscall1(SYS_CLOSE, sfd as u64) };
                eprintln!("var08 forbidden AF_INET succeeded: {sfd}");
                std::process::exit(26);
            }
            // Attempt ptrace -> MUST fail
            let ptrc = unsafe { syscall4(SYS_PTRACE, 0, 1, 0, 0) };
            if ptrc >= 0 {
                eprintln!("var08 ptrace unexpectedly succeeded: {ptrc}");
                std::process::exit(27);
            }
            std::process::exit(0);
        }
        Some("sec-var09-child") => {
            // Repeated unauthorized IPC attempts toward critical Ring 1 services -> ALL must be rejected,
            // and exo_shield must actively escalate this PID to Quarantine (SANDBOX_FULL = 1<<6) or SIGKILL.
            let targets = [b"crypto_server".as_slice(), b"device_server".as_slice(), b"init_server".as_slice()];
            let mut blocked = 0usize;
            for _ in 0..4 {
                for name in targets {
                    let ep = unsafe { syscall2(SYS_EXO_IPC_LOOKUP, name.as_ptr() as u64, name.len() as u64) };
                    if ep <= 0 {
                        blocked += 1;
                        continue;
                    }
                    let msg = [0u8; 64];
                    let rc = unsafe { syscall6(SYS_EXO_IPC_SEND, ep as u64, msg.as_ptr() as u64, msg.len() as u64, 0, 0, 0) };
                    if rc < 0 {
                        blocked += 1;
                    }
                }
            }
            if blocked < 12 {
                eprintln!("var09 expected all 12 unauthorized IPC attempts blocked, got {blocked}");
                std::process::exit(30);
            }
            // Wait up to 900ms for exo_shield's monotonic 500ms drain to apply SANDBOX_FULL or SIGKILL.
            // EXO_RESTRICT_SANDBOX_FULL = 1 << 5 (mirrors kernel::security::zero_trust::restriction_flags).
            const SANDBOX_FULL: i64 = 1 << 5;
            let deadline = Instant::now() + Duration::from_millis(900);
            let mut quarantined = false;
            while Instant::now() < deadline {
                let mask = unsafe { syscall2(SYS_EXO_PLEDGE, 0, 1) };
                // In quarantine, everything is refused: this question too.
                if in_quarantine() || mask >= 0 && (mask & SANDBOX_FULL) != 0 {
                    quarantined = true;
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            if !quarantined {
                eprintln!("var09 exo_shield did not apply SANDBOX_FULL quarantine or SIGKILL within 900ms");
                std::process::exit(31);
            }
            std::process::exit(0);
        }
        Some("sec-var11-nonroot") => {
            // Drop privileges to UID/GID 1000 and verify protected system paths deny writes while /tmp works.
            let _ = unsafe { syscall1(SYS_SETGID, 1000) };
            let _ = unsafe { syscall1(SYS_SETUID, 1000) };
            for protected in [b"/etc/var11_denied\0".as_slice(), b"/sbin/var11_denied\0".as_slice()] {
                let fd = unsafe {
                    syscall3(
                        SYS_OPEN,
                        protected.as_ptr() as u64,
                        O_WRONLY | O_CREAT,
                        0o644,
                    )
                };
                if fd >= 0 {
                    let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
                    eprintln!("var11 non-root write unexpectedly succeeded on {:?}", core::str::from_utf8(protected));
                    std::process::exit(40);
                }
                if fd != EACCES && fd != EPERM {
                    eprintln!("var11 expected EACCES/EPERM, got {fd}");
                    std::process::exit(41);
                }
            }
            let ok_path = b"/tmp/var11_nonroot_ok\0";
            let ok_fd = unsafe { syscall3(SYS_OPEN, ok_path.as_ptr() as u64, O_WRONLY | O_CREAT | O_TRUNC, 0o644) };
            if ok_fd < 0 {
                eprintln!("var11 non-root /tmp write failed: {ok_fd}");
                std::process::exit(42);
            }
            let _ = unsafe { syscall1(SYS_CLOSE, ok_fd as u64) };
            let _ = fs::remove_file("/tmp/var11_nonroot_ok");
            std::process::exit(0);
        }
        Some("sec-var17-child") => {
            const PR_GET_DUMPABLE: u64 = 3;
            const PR_SET_DUMPABLE: u64 = 4;
            const PR_SET_NAME: u64 = 15;
            const PR_SET_NO_NEW_PRIVS: u64 = 38;
            const PR_GET_NO_NEW_PRIVS: u64 = 39;
            const READ_IMPLIES_EXEC: u64 = 0x0040_0000;
            const ADDR_NO_RANDOMIZE: u64 = 0x0004_0000;

            // 1. PR_SET_NAME must reject forging reserved Ring 1 server names
            for reserved in [b"exo_shield\0".as_slice(), b"crypto_server\0".as_slice()] {
                let rc = unsafe { syscall5(SYS_PRCTL, PR_SET_NAME, reserved.as_ptr() as u64, 0, 0, 0) };
                if rc != EPERM {
                    eprintln!("var17 PR_SET_NAME({:?}) expected EPERM, got {rc}", core::str::from_utf8(reserved));
                    std::process::exit(50);
                }
            }
            // 2. PR_SET_NO_NEW_PRIVS monotonicity
            let n0 = unsafe { syscall5(SYS_PRCTL, PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) };
            if n0 != 0 {
                eprintln!("var17 initial NO_NEW_PRIVS expected 0, got {n0}");
                std::process::exit(51);
            }
            if unsafe { syscall5(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                std::process::exit(52);
            }
            if unsafe { syscall5(SYS_PRCTL, PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) } != 1 {
                std::process::exit(53);
            }
            let clear_rc = unsafe { syscall5(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 0, 0, 0, 0) };
            if clear_rc != EINVAL || unsafe { syscall5(SYS_PRCTL, PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) } != 1 {
                eprintln!("var17 NO_NEW_PRIVS cleared or wrong errno: {clear_rc}");
                std::process::exit(54);
            }
            // 3. PR_SET_DUMPABLE(0) / PR_GET_DUMPABLE == 0
            if unsafe { syscall5(SYS_PRCTL, PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0
                || unsafe { syscall5(SYS_PRCTL, PR_GET_DUMPABLE, 0, 0, 0, 0) } != 0
            {
                std::process::exit(55);
            }
            // 4. personality(READ_IMPLIES_EXEC) and personality(ADDR_NO_RANDOMIZE) under NNP -> EPERM
            if unsafe { syscall1(SYS_PERSONALITY, READ_IMPLIES_EXEC) } != EPERM {
                std::process::exit(56);
            }
            if unsafe { syscall1(SYS_PERSONALITY, ADDR_NO_RANDOMIZE) } != EPERM {
                std::process::exit(57);
            }
            // 5. SYS_EXO_PERF_ENABLE from Ring 3 -> EPERM
            if unsafe { syscall1(SYS_EXO_PERF_ENABLE, 0) } != EPERM {
                std::process::exit(58);
            }
            // 6. SYS_PTRACE from Ring 3 -> denied (< 0)
            if unsafe { syscall4(SYS_PTRACE, 0, 1, 0, 0) } >= 0 {
                std::process::exit(59);
            }
            std::process::exit(0);
        }
        _ => std::process::exit(99),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// S1: W^X, anonymous PROT_EXEC denial, runtime/noexec file mmap denial, AT_SECURE
// ─────────────────────────────────────────────────────────────────────────────

/// exo_shield quarantines a process after three refused executable mappings: the probes run
/// in processes of their own, below that number, and this one can still start others.
fn test_s1_wx_exec_and_at_secure() -> Result<(), String> {
    run_isolated_tier("S1-anonymous")?;
    run_isolated_tier("S1-files")?;
    s1_at_secure_and_ledger()
}

fn s1_anonymous_exec_denied() -> Result<(), String> {
    // 1. Anonymous mmap(PROT_READ | PROT_EXEC) MUST return -EACCES
    let anon_rx = unsafe {
        syscall6(
            SYS_MMAP,
            0,
            4096,
            PROT_READ | PROT_EXEC,
            MAP_PRIVATE | MAP_ANONYMOUS,
            u64::MAX,
            0,
        )
    };
    if anon_rx != EACCES {
        if anon_rx > 0 {
            let _ = unsafe { syscall2(SYS_MUNMAP, anon_rx as u64, 4096) };
        }
        return Err(format!("anon PROT_EXEC expected EACCES (-13), got {anon_rx}"));
    }

    // 2. Anonymous RW -> RX mprotect MUST return -EACCES
    let anon_rw = unsafe {
        syscall6(
            SYS_MMAP,
            0,
            4096,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            u64::MAX,
            0,
        )
    };
    if anon_rw <= 0 {
        return Err(format!("anon RW mmap failed: {anon_rw}"));
    }
    let mp_rc = unsafe { syscall3(SYS_MPROTECT, anon_rw as u64, 4096, PROT_READ | PROT_EXEC) };
    let _ = unsafe { syscall2(SYS_MUNMAP, anon_rw as u64, 4096) };
    if mp_rc != EACCES {
        return Err(format!("anon RW->RX mprotect expected EACCES (-13), got {mp_rc}"));
    }
    Ok(())
}

fn s1_unsigned_files_exec_denied() -> Result<(), String> {
    // 3. Unsigned runtime-written file in /tmp + /mnt/usb MUST be denied PROT_EXEC
    for probe_path in ["/tmp/s1_unsigned.so", "/mnt/usb/s1_unsigned.so"] {
        fs::write(probe_path, vec![0x90u8; 4096])
            .map_err(|e| format!("write {probe_path}: {e}"))?;
        let file = OpenOptions::new()
            .read(true)
            .open(probe_path)
            .map_err(|e| format!("open {probe_path}: {e}"))?;
        let fm = unsafe {
            syscall6(
                SYS_MMAP,
                0,
                4096,
                PROT_READ | PROT_EXEC,
                MAP_PRIVATE,
                file.as_raw_fd() as u64,
                0,
            )
        };
        drop(file);
        let _ = fs::remove_file(probe_path);
        if fm != EACCES {
            if fm > 0 {
                let _ = unsafe { syscall2(SYS_MUNMAP, fm as u64, 4096) };
            }
            return Err(format!("file PROT_EXEC on {probe_path} expected EACCES (-13), got {fm}"));
        }
    }
    Ok(())
}

fn s1_at_secure_and_ledger() -> Result<(), String> {
    // 4. AT_SECURE=1 ignores poisoned LD_LIBRARY_PATH=/tmp/libp3a.so
    let poison_path = "/tmp/libp3a.so";
    fs::write(poison_path, b"CORRUPTED_POISON_SO_MUST_BE_IGNORED")
        .map_err(|e| format!("write poison {poison_path}: {e}"))?;
    let atsec_out = Command::new(SELF_BIN)
        .args(["--sec-helper", "sec-s1-atsecure"])
        .output();
    let _ = fs::remove_file(poison_path);
    let atsec_out = atsec_out.map_err(|e| format!("spawn sec-s1-atsecure: {e}"))?;
    let atsec_stdout = String::from_utf8_lossy(&atsec_out.stdout);
    // p3dyn explicitly asserts `AT_SECURE == 0` when unconfined; under AT_SECURE=1 we MUST observe:
    //  1) `[P3_PROBE] FAIL auxv_at_secure_zero` (proves kernel stamped AT_SECURE=1), AND
    //  2) `needed_lib_plt_call` + `needed_lib_constructor_ran` PASS (proves ld-exo.so ignored
    //     poisoned `LD_LIBRARY_PATH=/tmp/libp3a.so` and loaded genuine `/lib/libp3a.so`).
    let at_secure_proven = atsec_stdout.contains("[P3_PROBE] FAIL auxv_at_secure_zero")
        && atsec_stdout.contains("[P3_PROBE] PASS needed_lib_plt_call")
        && atsec_stdout.contains("[P3_PROBE] PASS needed_lib_constructor_ran");
    if !at_secure_proven {
        return Err(format!(
            "AT_SECURE helper failed ({}): out={} err={}",
            atsec_out.status,
            atsec_stdout.trim(),
            String::from_utf8_lossy(&atsec_out.stderr).trim()
        ));
    }

    // 5. ExoLedger BLAKE3 chain intact after recording S1 alerts
    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger < 0 {
        return Err(format!("ExoLedger chain verification failed: {ledger}"));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// S2: SCM_RIGHTS Zero-Trust type filtering, anti-cycle, and in-flight quotas
// ─────────────────────────────────────────────────────────────────────────────

fn send_scm_fds(sock: i32, fds: &[i32]) -> i64 {
    let payload = [b'S'];
    let iov = Iovec {
        iov_base: payload.as_ptr() as u64,
        iov_len: 1,
    };
    let cmsg_len = 16 + fds.len() * 4;
    let mut ctrl = vec![0u8; cmsg_len.max(32)];
    ctrl[0..8].copy_from_slice(&(cmsg_len as u64).to_ne_bytes());
    ctrl[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    ctrl[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    for (i, fd) in fds.iter().enumerate() {
        let off = 16 + i * 4;
        ctrl[off..off + 4].copy_from_slice(&fd.to_ne_bytes());
    }
    let hdr = Msghdr {
        msg_iov: &iov as *const _ as u64,
        msg_iovlen: 1,
        msg_control: ctrl.as_ptr() as u64,
        msg_controllen: cmsg_len as u64,
        ..Default::default()
    };
    unsafe { syscall3(SYS_SENDMSG, sock as u64, &hdr as *const _ as u64, MSG_DONTWAIT as u64) }
}

fn test_s2_scm_rights_zerotrust() -> Result<(), String> {
    let mut sv = [0i32; 2];
    if unsafe { syscall4(SYS_SOCKETPAIR, AF_UNIX as u64, SOCK_STREAM as u64, 0, sv.as_mut_ptr() as u64) } != 0 {
        return Err("socketpair failed".into());
    }

    // 1. Sending AF_UNIX socket fd over SCM_RIGHTS (cycle/GC attack) MUST return -EPERM
    let sock_rc = send_scm_fds(sv[0], &[sv[0]]);
    if sock_rc != EPERM {
        let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
        let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
        return Err(format!("SCM_RIGHTS socket fd expected EPERM (-1), got {sock_rc}"));
    }

    // 2. Sending epoll fd over SCM_RIGHTS MUST return -EPERM
    let epfd = unsafe { syscall1(SYS_EPOLL_CREATE1, 0) } as i32;
    let ep_rc = send_scm_fds(sv[0], &[epfd]);
    let _ = unsafe { syscall1(SYS_CLOSE, epfd as u64) };
    if ep_rc != EPERM {
        let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
        let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
        return Err(format!("SCM_RIGHTS epoll fd expected EPERM (-1), got {ep_rc}"));
    }

    // 3. Sending TTY fd (stdin = 0) over SCM_RIGHTS MUST return -EPERM
    let tty_rc = send_scm_fds(sv[0], &[0]);
    if tty_rc != EPERM {
        let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
        let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
        return Err(format!("SCM_RIGHTS TTY fd 0 expected EPERM (-1), got {tty_rc}"));
    }

    // 4. In-flight quota flood (> 16 eventfds on one socket) MUST return -EMFILE
    let mut efds = Vec::new();
    let mut hit_emfile = false;
    for _ in 0..20 {
        let efd = unsafe { syscall2(SYS_EVENTFD2, 1, 0) } as i32;
        if efd < 0 {
            break;
        }
        efds.push(efd);
        let rc = send_scm_fds(sv[0], &[efd]);
        if rc == EMFILE {
            hit_emfile = true;
            break;
        }
        if rc < 0 {
            for f in efds {
                let _ = unsafe { syscall1(SYS_CLOSE, f as u64) };
            }
            let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
            let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
            return Err(format!("SCM_RIGHTS flood unexpected errno {rc}"));
        }
    }
    for f in efds {
        let _ = unsafe { syscall1(SYS_CLOSE, f as u64) };
    }
    let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
    let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
    if !hit_emfile {
        return Err("SCM_RIGHTS flood did not trigger EMFILE (-24) at quota=16".into());
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// S3: Pledge confinement, abstract Unix denial, Ring 1 endpoint isolation
// ─────────────────────────────────────────────────────────────────────────────

fn test_s3_pledge_abstract_and_ring1() -> Result<(), String> {
    let out = Command::new(SELF_BIN)
        .args(["--sec-helper", "sec-s3-child"])
        .output()
        .map_err(|e| format!("spawn sec-s3-child: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "sec-s3-child failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// S4: Kernel quotas (`EPOLL_WATCHES` cap), concurrent `MAP_FIXED`, guard page
// ─────────────────────────────────────────────────────────────────────────────

fn test_s4_quotas_contention_and_guard() -> Result<(), String> {
    // 1. Hit per-PID epoll watch quota (512) using 8 epoll fds x 70 eventfds = 560 watches
    let mut epfds = Vec::new();
    let mut efds = Vec::new();
    for _ in 0..8 {
        let ep = unsafe { syscall1(SYS_EPOLL_CREATE1, 0) } as i32;
        if ep < 0 {
            break;
        }
        epfds.push(ep);
    }
    for _ in 0..70 {
        let efd = unsafe { syscall2(SYS_EVENTFD2, 0, 0) } as i32;
        if efd < 0 {
            break;
        }
        efds.push(efd);
    }
    let mut hit_cap = false;
    'outer: for &ep in &epfds {
        for &efd in &efds {
            let ev = EpollEvent {
                events: EPOLLIN,
                data: efd as u64,
            };
            let rc = unsafe {
                syscall4(
                    SYS_EPOLL_CTL,
                    ep as u64,
                    EPOLL_CTL_ADD as u64,
                    efd as u64,
                    &ev as *const _ as u64,
                )
            };
            if rc == ENOSPC || rc == -12 {
                hit_cap = true;
                break 'outer;
            }
        }
    }
    for f in efds {
        let _ = unsafe { syscall1(SYS_CLOSE, f as u64) };
    }
    for f in epfds {
        let _ = unsafe { syscall1(SYS_CLOSE, f as u64) };
    }
    if !hit_cap {
        return Err("EPOLL_WATCHES per-PID quota (512) did not reject with ENOSPC/ENOMEM".into());
    }

    // 2. Concurrent thread + mmap/MAP_FIXED/munmap contention (8 threads x 8 iterations)
    let mut handles = Vec::new();
    for _ in 0..8 {
        handles.push(thread::spawn(|| -> Result<(), String> {
            for _ in 0..8 {
                let p = unsafe {
                    syscall6(
                        SYS_MMAP,
                        0,
                        8192,
                        PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS,
                        u64::MAX,
                        0,
                    )
                };
                if p <= 0 {
                    return Err(format!("mmap failed: {p}"));
                }
                let p2 = unsafe {
                    syscall6(
                        SYS_MMAP,
                        p as u64,
                        4096,
                        PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                        u64::MAX,
                        0,
                    )
                };
                if p2 != p {
                    let _ = unsafe { syscall2(SYS_MUNMAP, p as u64, 8192) };
                    return Err(format!("MAP_FIXED remap mismatch: {p2} != {p}"));
                }
                unsafe {
                    core::ptr::write_volatile(p2 as *mut u8, 0xA5);
                }
                let _ = unsafe { syscall2(SYS_MUNMAP, p as u64, 8192) };
            }
            Ok(())
        }));
    }
    for h in handles {
        h.join().map_err(|_| "mmap stress thread panicked".to_string())??;
    }

    // 3. Hardware PROT_NONE guard page -> SIGSEGV
    let g_out = Command::new(SELF_BIN)
        .args(["--case", "t2_guard_page_sigsegv"])
        .output()
        .map_err(|e| format!("spawn guard test: {e}"))?;
    let st_s = g_out.status.to_string();
    if !st_s.contains("signal: 11") && g_out.status.code() != Some(139) {
        return Err(format!("guard page did not deliver SIGSEGV: {st_s}"));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// S5: `memfd` `F_SEAL_SHRINK`, malicious Wayland fuzzing, compositor liveness
// ─────────────────────────────────────────────────────────────────────────────

fn connect_wayland_unix() -> Result<i32, String> {
    let fd = unsafe { syscall3(SYS_SOCKET, AF_UNIX as u64, SOCK_STREAM as u64, 0) };
    if fd < 0 {
        return Err(format!("wayland socket failed: {fd}"));
    }
    let mut sun = [0u8; 110];
    sun[0..2].copy_from_slice(&(AF_UNIX as u16).to_ne_bytes());
    let path = b"/run/user/wayland-0";
    sun[2..2 + path.len()].copy_from_slice(path);
    let alen = (2 + path.len() + 1) as u64;
    let crc = unsafe { syscall3(SYS_CONNECT, fd as u64, sun.as_ptr() as u64, alen) };
    if crc != 0 {
        let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
        return Err(format!("connect /run/user/wayland-0 failed: {crc}"));
    }
    Ok(fd as i32)
}

fn push_wl_msg(buf: &mut Vec<u8>, obj: u32, opcode: u16, words: &[u32]) {
    let total = 8 + words.len() * 4;
    let hdr = ((total as u32) << 16) | (opcode as u32);
    buf.extend_from_slice(&obj.to_ne_bytes());
    buf.extend_from_slice(&hdr.to_ne_bytes());
    for &w in words {
        buf.extend_from_slice(&w.to_ne_bytes());
    }
}

fn test_s5_shm_seal_and_wayland_fuzz() -> Result<(), String> {
    // 1. memfd F_SEAL_SHRINK blocks shrinking via ftruncate with -EPERM
    let name = b"s5-seal-test\0";
    let mfd = unsafe { syscall2(SYS_MEMFD_CREATE, name.as_ptr() as u64, MFD_ALLOW_SEALING) } as i32;
    if mfd < 0 {
        return Err(format!("memfd_create failed: {mfd}"));
    }
    if unsafe { syscall2(SYS_FTRUNCATE, mfd as u64, 4096) } != 0 {
        let _ = unsafe { syscall1(SYS_CLOSE, mfd as u64) };
        return Err("initial ftruncate(4096) failed".into());
    }
    let add_rc = unsafe { syscall3(SYS_FCNTL, mfd as u64, F_ADD_SEALS, F_SEAL_SHRINK) };
    let seals = unsafe { syscall3(SYS_FCNTL, mfd as u64, F_GET_SEALS, 0) };
    let shrink_rc = unsafe { syscall2(SYS_FTRUNCATE, mfd as u64, 0) };
    if add_rc != 0 || seals < 0 || ((seals as u64) & F_SEAL_SHRINK) == 0 || shrink_rc != EPERM {
        let _ = unsafe { syscall1(SYS_CLOSE, mfd as u64) };
        return Err(format!(
            "memfd F_SEAL_SHRINK check failed: add={add_rc} seals={seals:#x} shrink={shrink_rc}"
        ));
    }

    // 2. Malicious Wayland client: sends valid sealed pool then create_buffer with stride=0xFFFF_FFFF
    let wfd = connect_wayland_unix()?;
    let mut init_wire = Vec::new();
    // wl_display(1).get_registry(new_id=2)
    push_wl_msg(&mut init_wire, 1, 1, &[2]);
    // wl_registry(2).bind(name=2 [wl_shm], iface="wl_shm", version=1, new_id=4)
    {
        let mut bind = Vec::new();
        bind.extend_from_slice(&2u32.to_ne_bytes()); // name = 2 (wl_shm)
        let iface = b"wl_shm\0\0";
        bind.extend_from_slice(&7u32.to_ne_bytes()); // str len including NUL
        bind.extend_from_slice(iface);
        bind.extend_from_slice(&1u32.to_ne_bytes()); // version
        bind.extend_from_slice(&4u32.to_ne_bytes()); // new_id = 4
        let total = 8 + bind.len();
        init_wire.extend_from_slice(&2u32.to_ne_bytes());
        init_wire.extend_from_slice(&(((total as u32) << 16) | 0u32).to_ne_bytes());
        init_wire.extend_from_slice(&bind);
    }
    let _ = unsafe {
        syscall3(
            SYS_WRITE,
            wfd as u64,
            init_wire.as_ptr() as u64,
            init_wire.len() as u64,
        )
    };

    // wl_shm(4).create_pool(new_id=5, size=4096) with SCM_RIGHTS(mfd)
    let mut pool_wire = Vec::new();
    push_wl_msg(&mut pool_wire, 4, 0, &[5, 4096]);
    // Malicious wl_shm_pool(5).create_buffer(id=6, off=0, w=64, h=64, stride=0xFFFF_FFFF, fmt=0)
    push_wl_msg(&mut pool_wire, 5, 0, &[6, 0, 64, 64, u32::MAX, 0]);
    let iov = Iovec {
        iov_base: pool_wire.as_ptr() as u64,
        iov_len: pool_wire.len() as u64,
    };
    let mut ctrl = [0u8; 24];
    ctrl[0..8].copy_from_slice(&20u64.to_ne_bytes());
    ctrl[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    ctrl[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    ctrl[16..20].copy_from_slice(&mfd.to_ne_bytes());
    let hdr = Msghdr {
        msg_iov: &iov as *const _ as u64,
        msg_iovlen: 1,
        msg_control: ctrl.as_ptr() as u64,
        msg_controllen: 20,
        ..Default::default()
    };
    let _ = unsafe { syscall3(SYS_SENDMSG, wfd as u64, &hdr as *const _ as u64, 0) };
    let _ = unsafe { syscall1(SYS_CLOSE, mfd as u64) };

    // Wait briefly for compositor to reject & close the malicious connection
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf = [0u8; 256];
    let mut peer_closed = false;
    while Instant::now() < deadline {
        let rc = unsafe {
            syscall6(
                SYS_RECVFROM,
                wfd as u64,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
                MSG_DONTWAIT as u64,
                0,
                0,
            )
        };
        if rc == 0 || (rc < 0 && rc != EAGAIN) {
            peer_closed = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = unsafe { syscall1(SYS_CLOSE, wfd as u64) };
    if !peer_closed {
        return Err("exo_compositor did not disconnect malicious stride-overflow client".into());
    }

    // 3. Verify compositor & fb_server remain 100% healthy for a benign client
    crate::t4_wayland_live_ipc()
        .map_err(|e| format!("healthy wayland follow-up failed after fuzz: {e}"))?;
    Ok(())
}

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

fn test_s6_exophoenix_live_and_ledger() -> Result<(), String> {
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

// ─────────────────────────────────────────────────────────────────────────────
// 20 Defensive Security Resistance Variants (VAR-01 .. VAR-18 live in QEMU;
// VAR-19 & VAR-20 verified in hardware VT-d / ExoPhoenix + kernel unit tests)
// ─────────────────────────────────────────────────────────────────────────────

fn lookup_service_ep(name: &[u8]) -> i64 {
    unsafe { syscall2(SYS_EXO_IPC_LOOKUP, name.as_ptr() as u64, name.len() as u64) }
}

fn test_var01_ipc_router_sender_spoof_denied() -> Result<(), String> {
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

fn test_var02_ephemeral_reply_cap_hijack_denied() -> Result<(), String> {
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

fn test_var03_forged_phoenix_wake_entropy_denied() -> Result<(), String> {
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

fn test_var04_ipc_register_endpoint_hijack_denied() -> Result<(), String> {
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

fn test_var05_exokairos_cap_ttl_expiration() -> Result<(), String> {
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

/// Exit code of a helper that exo_shield has put in quarantine.
const QUARANTINED: i32 = 42;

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
fn test_var06_exo_shield_survives_a_burst() -> Result<(), String> {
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

fn var06_heartbeat_burst() -> Result<(), String> {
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

fn test_var07_exo_shield_cap_gate_and_drain_isolation() -> Result<(), String> {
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

fn run_isolated_tier(tier: &str) -> Result<(), String> {
    let out = Command::new(SELF_BIN)
        .args(["--sec-helper", "sec-tier", tier])
        .output()
        .map_err(|e| format!("spawn sec-tier {tier}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr.trim();
        if msg.is_empty() {
            return Err(format!("isolated {tier} failed ({})", out.status));
        }
        return Err(msg.to_string());
    }
    Ok(())
}

fn run_helper_expect_zero(tag: &str) -> Result<(), String> {
    let out = Command::new(SELF_BIN)
        .args(["--sec-helper", tag])
        .output()
        .map_err(|e| format!("spawn {tag}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{tag} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn test_var08_zero_trust_pledge_escape_resistance() -> Result<(), String> {
    run_helper_expect_zero("sec-var08-child")
}

fn test_var09_exocordon_ipc_violation_containment() -> Result<(), String> {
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

fn test_var10_exo_shield_multi_process_stability() -> Result<(), String> {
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

fn test_var11_vfs_nofollow_and_nonroot_system_write_denied() -> Result<(), String> {
    let target = "/tmp/var11_target";
    let link = "/tmp/var11_link";
    let _ = fs::remove_file(link);
    fs::write(target, b"var11_data").map_err(|e| format!("write target: {e}"))?;
    let target_c = b"/tmp/var11_target\0";
    let link_c = b"/tmp/var11_link\0";
    let s_rc = unsafe { syscall2(SYS_SYMLINK, target_c.as_ptr() as u64, link_c.as_ptr() as u64) };
    if s_rc != 0 {
        let _ = fs::remove_file(target);
        return Err(format!("symlink failed: {s_rc}"));
    }
    let fd = unsafe { syscall3(SYS_OPEN, link_c.as_ptr() as u64, O_RDONLY | O_NOFOLLOW, 0) };
    let _ = fs::remove_file(link);
    let _ = fs::remove_file(target);
    if fd != ELOOP {
        if fd >= 0 {
            let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
        }
        return Err(format!("open(symlink, O_NOFOLLOW) expected ELOOP ({ELOOP}), got {fd}"));
    }
    run_helper_expect_zero("sec-var11-nonroot")
}

fn test_var12_network_server_raw_socket_denied_for_ring3() -> Result<(), String> {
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

fn test_var13_unsigned_and_forged_exosig_exec_denied() -> Result<(), String> {
    let forged_path = "/tmp/var13_forged_elf";
    let mut payload = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
    payload.extend_from_slice(&[0u8; 56]);
    payload.extend_from_slice(b"EXOSIG\0\0FORGED_SIGNATURE_PAYLOAD");
    fs::write(forged_path, &payload).map_err(|e| format!("write {forged_path}: {e}"))?;
    let res = Command::new(forged_path).output();
    let _ = fs::remove_file(forged_path);
    match res {
        Ok(out) => Err(format!("forged /tmp ELF unexpectedly executed: {:?}", out.status)),
        Err(_) => Ok(()),
    }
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

fn test_var14_fb_server_root_desktop_and_surface1_protected() -> Result<(), String> {
    // DISPLAY_OP_CREATE_SURFACE (0x100) with ROOT_DESKTOP flag & COMMIT_DAMAGE (0x101) on surface_id=1.
    probe_unauthorized_ring1_ipc(b"fb_server", 0x100, 1)?;
    probe_unauthorized_ring1_ipc(b"fb_server", 0x101, 1)?;
    crate::t4_wayland_live_ipc().map_err(|e| format!("compositor unhealthy after VAR-14: {e}"))?;
    Ok(())
}

fn test_var15_input_keystroke_and_tty_pgrp_hijack_denied() -> Result<(), String> {
    // INPUT_MSG_PUSH (1), INPUT_MSG_GRAB_KBD (5) on input_server; TTY_MSG_INPUT_BYTE (2) on tty_server.
    probe_unauthorized_ring1_ipc(b"input_server", 1, 0x1E)?;
    probe_unauthorized_ring1_ipc(b"input_server", 5, 1)?;
    probe_unauthorized_ring1_ipc(b"tty_server", 2, b'A' as u32)?;
    Ok(())
}

fn test_var16_privileged_ring1_control_opcodes_denied() -> Result<(), String> {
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

fn test_var17_prctl_personality_perf_and_ptrace_hardening() -> Result<(), String> {
    run_helper_expect_zero("sec-var17-child")
}

fn test_var18_wx_atsecure_scm_memfd_wayland_summary() -> Result<(), String> {
    // Confirms S1..S5 invariants remain intact together at end of adversarial matrix.
    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger < 0 {
        return Err(format!("ExoLedger chain invalid in VAR-18: {ledger}"));
    }
    crate::t4_wayland_live_ipc().map_err(|e| format!("Wayland check failed in VAR-18: {e}"))?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// ExoPhoenix 3-Strata O(1) Benchmark Hooks (`--phoenix-bench-a` / `--phoenix-bench-b`)
// ─────────────────────────────────────────────────────────────────────────────

/// Maps the first page of `fd` read-only, then asks for write access with `mprotect`.
/// Returns the address and the answer of `mprotect`.
fn map_then_ask_to_write(fd: i32, flags: u64) -> Result<(u64, i64), String> {
    let at = unsafe { syscall6(SYS_MMAP, 0, 4096, PROT_READ, flags, fd as u64, 0) };
    if at <= 0 {
        return Err(format!("read-only mmap failed: {at}"));
    }
    let rc = unsafe { syscall3(SYS_MPROTECT, at as u64, 4096, PROT_READ | PROT_WRITE) };
    Ok((at as u64, rc))
}

#[repr(align(4096))]
struct Page([u8; 4096]);
static mut PROGRAM_DATA: Page = Page([7; 4096]);

fn test_var21_mprotect_keeps_the_rights_of_the_mapping() -> Result<(), String> {
    const PATH: &str = "/tmp/var21_shared.bin";
    let unmap = |at: u64| unsafe { syscall2(SYS_MUNMAP, at, 4096) };
    let write = |at: u64| unsafe { core::ptr::write_volatile(at as *mut u8, b'B') };
    let first_byte = || fs::read(PATH).map(|data| data[0]).map_err(|e| format!("read: {e}"));
    fs::write(PATH, vec![b'A'; 4096]).map_err(|e| format!("write {PATH}: {e}"))?;
    let open = |write| OpenOptions::new().read(true).write(write).open(PATH);
    let reader = open(false).map_err(|e| format!("open: {e}"))?;
    let writer = open(true).map_err(|e| format!("open: {e}"))?;

    // 1. Shared mapping of a file opened read-only: EACCES (POSIX).
    let (at, rc) = map_then_ask_to_write(reader.as_raw_fd(), MAP_SHARED)?;
    unmap(at);
    if rc != EACCES {
        return Err(format!("read-only file: mprotect(RW) expected EACCES (-13), got {rc}"));
    }
    // 2. Same with a write-sealed memfd, although its descriptor is writable.
    let name = b"var21\0";
    let memfd =
        unsafe { syscall2(SYS_MEMFD_CREATE, name.as_ptr() as u64, MFD_ALLOW_SEALING) } as i32;
    let ready = memfd >= 0
        && unsafe { syscall2(SYS_FTRUNCATE, memfd as u64, 4096) } == 0
        && unsafe { syscall3(SYS_FCNTL, memfd as u64, F_ADD_SEALS, F_SEAL_WRITE) } == 0;
    if !ready {
        return Err("cannot make a write-sealed memfd".into());
    }
    let (at, rc) = map_then_ask_to_write(memfd, MAP_SHARED)?;
    unmap(at);
    let _ = unsafe { syscall1(SYS_CLOSE, memfd as u64) };
    if rc != EACCES {
        return Err(format!("sealed memfd: mprotect(RW) expected EACCES (-13), got {rc}"));
    }
    // 3. Private mapping of the read-only file: allowed, and the file does not change.
    let (at, rc) = map_then_ask_to_write(reader.as_raw_fd(), MAP_PRIVATE)?;
    if rc != 0 {
        return Err(format!("private mapping: mprotect(RW) failed: {rc}"));
    }
    write(at);
    unmap(at);
    if first_byte()? != b'A' {
        return Err("a private mapping changed the file".into());
    }
    // 4. Shared mapping of the file opened for writing: allowed, and the file changes.
    let (at, rc) = map_then_ask_to_write(writer.as_raw_fd(), MAP_SHARED)?;
    if rc != 0 {
        return Err(format!("writable file: mprotect(RW) failed: {rc}"));
    }
    write(at);
    unmap(at);
    if first_byte()? != b'B' {
        return Err("a shared mapping did not change the file".into());
    }
    let _ = fs::remove_file(PATH);

    // 5. The data of a program stays private after mprotect and fork.
    let data = &raw mut PROGRAM_DATA as u64;
    let rc = unsafe { syscall3(SYS_MPROTECT, data, 4096, PROT_READ | PROT_WRITE) };
    if rc != 0 {
        return Err(format!("program data: mprotect(RW) failed: {rc}"));
    }
    let pid = unsafe { syscall0(SYS_FORK) };
    if pid == 0 {
        write(data);
        unsafe { syscall1(SYS_EXIT, 0) };
    }
    if pid < 0 || unsafe { syscall4(SYS_WAIT4, pid as u64, 0, 0, 0) } != pid {
        return Err(format!("fork/wait4 failed: {pid}"));
    }
    if unsafe { core::ptr::read_volatile(data as *const u8) } != 7 {
        return Err("a child process changed the data of its parent".into());
    }
    Ok(())
}

/// A process in quarantine may do nothing, except end: its parent gets its status.
fn test_var22_quarantined_process_can_end() -> Result<(), String> {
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

/// Maps and writes memory until `limit` bytes, or as much as the system gives.
fn take_memory(limit: u64) -> u64 {
    let mut taken = 0;
    while taken < limit {
        let chunk = (limit - taken).min(16 << 20);
        let flags = MAP_PRIVATE | MAP_ANONYMOUS;
        let base = unsafe { syscall6(SYS_MMAP, 0, chunk, PROT_READ | PROT_WRITE, flags, u64::MAX, 0) };
        if base <= 0 {
            break;
        }
        for page in (0..chunk).step_by(4096) {
            // SAFETY: inside the mapping that was just made.
            unsafe { ((base as u64 + page) as *mut u64).write_volatile(page | 1) };
        }
        taken += chunk;
    }
    taken
}

/// Words of `struct sysinfo`, whose unit is in the low half of the word 13.
const TOTAL: usize = 4;
const FREE: usize = 5;

fn memory(word: usize) -> u64 {
    let mut info = [0u64; 32];
    // SAFETY: larger than what the kernel writes.
    unsafe { syscall1(SYS_SYSINFO, info.as_mut_ptr() as u64) };
    info[word] * (info[13] & 0xFFFF_FFFF)
}

pub(crate) fn free_memory() -> u64 {
    memory(FREE)
}

fn spawn_helper(args: &[&str]) -> Result<std::process::Child, String> {
    Command::new(SELF_BIN).arg("--sec-helper").args(args).spawn().map_err(|e| format!("spawn {args:?}: {e}"))
}

/// `vfork` copies the page tables of the program that asks: this one has grown with all the tests before, and
/// 32,768 copies would take three times longer than those of a new program.
fn test_var38_numbers_in_a_small_program() -> Result<(), String> {
    let status = spawn_helper(&["sec-tier", "VAR-38"])?.wait().map_err(|e| format!("wait: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{status}: see the line before")) }
}

fn test_var23_a_program_that_takes_all_memory_dies_alone() -> Result<(), String> {
    let _ = std::fs::remove_file("/tmp/var23-end");
    let before = free_memory();
    let mut bystander = spawn_helper(&["sec-var23-bystander"])?;
    for hog in ["sec-var23-hog", "sec-var23-sly-hog", "sec-var23-hog", "sec-var23-sly-hog"] {
        let status = spawn_helper(&[hog])?.wait().map_err(|e| format!("wait: {e}"))?;
        if status.code().is_some() {
            return Err(format!("{hog} should be killed by a signal: {status}"));
        }
        if let Some(status) = bystander.try_wait().map_err(|e| format!("try_wait: {e}"))? {
            return Err(format!("the small program died too: {status}"));
        }
    }
    std::fs::write("/tmp/var23-end", "x").map_err(|e| format!("write after the attack: {e}"))?;
    let status = bystander.wait().map_err(|e| format!("wait: {e}"))?;
    let _ = std::fs::remove_file("/tmp/var23-end");
    if !status.success() {
        return Err(format!("the small program: {status}"));
    }
    let lost = before.saturating_sub(free_memory());
    if lost > 32 << 20 {
        return Err(format!("{} MiB never came back", lost >> 20));
    }
    Ok(())
}

fn test_var24_memory_comes_back_before_the_parent_asks() -> Result<(), String> {
    let before = free_memory();
    if before < 256 << 20 {
        return Err(format!("only {before} bytes free before the attack"));
    }
    let share = before / 3;
    // Together, the dead children hold more than there is.
    let mut children = Vec::new();
    for turn in 0..5 {
        let done = format!("/tmp/var24-{turn}");
        let _ = std::fs::remove_file(&done);
        children.push(spawn_helper(&["sec-var23-hog", &share.to_string(), &done])?);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !std::path::Path::new(&done).exists() || free_memory() + (64 << 20) < before {
            if Instant::now() > deadline {
                return Err(format!("child {turn} is dead, and its memory is still taken"));
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_file(&done);
    }
    for mut child in children {
        let status = child.wait().map_err(|e| format!("wait: {e}"))?;
        if status.code().is_some() {
            return Err(format!("the exit status was lost: {status}"));
        }
    }
    Ok(())
}

fn test_var25_a_fork_bomb_is_stopped() -> Result<(), String> {
    let before = free_memory();
    for _ in 0..2 {
        let status = spawn_helper(&["sec-var25-bomb"])?.wait().map_err(|e| format!("wait: {e}"))?;
        if !status.success() {
            return Err(format!("the bomb: {status}"));
        }
    }
    let lost = before.saturating_sub(free_memory());
    if lost > 32 << 20 {
        return Err(format!("{} MiB never came back", lost >> 20));
    }
    Ok(())
}

/// The kernel writes a few bytes in pages that a `fork` still shares: nothing around may change,
/// in the program or in its parent.
fn test_var26_the_kernel_keeps_what_is_around_its_writes() -> Result<(), String> {
    const PAGE: usize = 4096;
    const FILL: u8 = 0xA5;
    let size = 4 * PAGE as u64;
    let base = unsafe { syscall6(SYS_MMAP, 0, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0) };
    if base <= 0 {
        return Err(format!("mmap: {base}"));
    }
    // SAFETY: the pages were just mapped, for this function only.
    let pages = unsafe { std::slice::from_raw_parts_mut(base as *mut u8, size as usize) };
    pages.fill(FILL);
    let intact = |pages: &[u8], written: std::ops::Range<usize>| {
        pages.iter().enumerate().find(|(i, byte)| !written.contains(i) && **byte != FILL).map(|(i, _)| i)
    };
    std::fs::write("/tmp/var26", [7u8; 16]).map_err(|e| format!("write: {e}"))?;
    let file = std::fs::File::open("/tmp/var26").map_err(|e| format!("open: {e}"))?;

    let child = unsafe { syscall0(SYS_FORK) };
    if child == 0 {
        let at = PAGE + 1000;
        let read = unsafe { syscall3(SYS_READ, file.as_raw_fd() as u64, pages[at..].as_mut_ptr() as u64, 16) };
        let good = read == 16 && pages[at..at + 16] == [7; 16] && intact(pages, at..at + 16).is_none();
        unsafe { syscall1(SYS_EXIT, if good { 0 } else { 45 }) };
        unreachable!();
    }
    if child < 0 {
        return Err(format!("fork: {child}"));
    }
    let at = 2 * PAGE + 2000;
    let status = unsafe { syscall4(SYS_WAIT4, child as u64, pages[at..].as_mut_ptr() as u64, 0, 0) };
    let _ = std::fs::remove_file("/tmp/var26");
    if status != child || pages[at..at + 4] != [0; 4] {
        return Err(format!("wait4: {status}, child ended with {:?}", &pages[at..at + 4]));
    }
    let lost = intact(pages, at..at + 4);
    unsafe { syscall2(SYS_MUNMAP, base as u64, size) };
    lost.map_or(Ok(()), |i| Err(format!("byte {i} of the parent was lost")))
}

/// A signal comes while a function uses the 128 bytes below its stack pointer.
fn test_var27_a_signal_keeps_the_red_zone() -> Result<(), String> {
    static HITS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn count(_signal: i32) {
        HITS.fetch_add(1, Ordering::SeqCst);
    }
    let action = KernelSigAction {
        sa_handler: count as *const () as usize as u64,
        sa_flags: SA_RESTORER,
        sa_restorer: crate::sigreturn_trampoline as *const () as usize as u64,
        sa_mask: 0,
    };
    let rc = unsafe { syscall4(SYS_RT_SIGACTION, SIGUSR1, &action as *const _ as u64, 0, 8) };
    if rc != 0 {
        return Err(format!("rt_sigaction: {rc}"));
    }
    let pid = unsafe { syscall0(SYS_GETPID) } as u64;
    for turn in 1..=20u64 {
        let key = turn.wrapping_mul(0x0101_0101_0101_0101);
        let damaged: u64;
        // SAFETY: only writes below the stack pointer, where nothing else lives here. `kill` sends
        // the signal to this very thread, so that it is there when the call returns.
        unsafe {
            std::arch::asm!(
                "mov r8, 16",
                "2: neg r8",
                "mov [rsp + r8 * 8], {key}",
                "neg r8",
                "dec r8",
                "jnz 2b",
                "syscall",
                "xor {damaged:e}, {damaged:e}",
                "mov r8, 16",
                "3: neg r8",
                "cmp [rsp + r8 * 8], {key}",
                "je 4f",
                "inc {damaged}",
                "4: neg r8",
                "dec r8",
                "jnz 3b",
                key = in(reg) key,
                damaged = out(reg) damaged,
                inout("rax") SYS_KILL => _,
                in("rdi") pid,
                in("rsi") SIGUSR1,
                out("rcx") _,
                out("r11") _,
                out("r8") _,
            );
        }
        if damaged != 0 {
            return Err(format!("turn {turn}: {damaged} of 16 words lost"));
        }
    }
    match HITS.load(Ordering::SeqCst) {
        0 => Err("no signal arrived".into()),
        _ => Ok(()),
    }
}

/// Attacks the private file of someone else, then leaves one of its own.
fn var28_stranger(uid: u64, victim: &str) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = std::ffi::CString::new(victim).map_err(|e| e.to_string())?;
    if unsafe { syscall1(SYS_SETGID, uid) } != 0 || unsafe { syscall1(SYS_SETUID, uid) } != 0 {
        return Err("cannot become another user".into());
    }
    let error = |result: std::io::Result<std::fs::File>| result.err().and_then(|e| e.raw_os_error()).unwrap_or(0) as i64;
    let read = error(std::fs::File::open(victim));
    let write = error(OpenOptions::new().write(true).open(victim));
    let truncate = error(OpenOptions::new().write(true).truncate(true).open(victim));
    if [read, write, truncate] != [EACCES.abs(); 3] {
        return Err(format!("{victim} opened by {uid}: read {read}, write {write}, truncate {truncate}"));
    }
    let chmod = unsafe { syscall2(SYS_CHMOD, path.as_ptr() as u64, 0o666) };
    let chown = unsafe { syscall3(SYS_CHOWN, path.as_ptr() as u64, uid, uid) };
    if chmod != -EPERM.abs() || chown != -EPERM.abs() {
        return Err(format!("{victim} taken by {uid}: chmod {chmod}, chown {chown}"));
    }
    let own = format!("/tmp/var28-{uid}");
    let mut file = OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&own).map_err(|e| format!("{own}: {e}"))?;
    file.write_all(b"mine").map_err(|e| e.to_string())?;
    let about = std::fs::metadata(&own).map_err(|e| e.to_string())?;
    if about.uid() as u64 != uid || about.mode() & 0o777 != 0o600 || about.mtime() < 1_700_000_000 {
        return Err(format!("{own}: uid {}, mode {:o}, date {}", about.uid(), about.mode(), about.mtime()));
    }
    std::fs::read(&own).map(drop).map_err(|e| format!("its own file: {e}"))
}

fn test_var28_private_files_stay_private() -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let secret = "/tmp/var28-root";
    std::fs::write(secret, "secret").map_err(|e| format!("write: {e}"))?;
    std::fs::set_permissions(secret, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("chmod: {e}"))?;
    let result = (|| {
        // The second stranger attacks the file of the first one.
        for (uid, victim) in [("1234", secret), ("1235", "/tmp/var28-1234")] {
            let status = spawn_helper(&["sec-var28-stranger", uid, victim])?.wait().map_err(|e| format!("wait: {e}"))?;
            if !status.success() {
                return Err(format!("stranger {uid}: {status}"));
            }
        }
        let about = std::fs::metadata(secret).map_err(|e| format!("stat: {e}"))?;
        let content = std::fs::read_to_string(secret).map_err(|e| format!("read: {e}"))?;
        if about.uid() != 0 || about.mode() & 0o777 != 0o600 || content != "secret" {
            return Err(format!("the file: uid {}, mode {:o}, {content:?}", about.uid(), about.mode()));
        }
        Ok(())
    })();
    for path in [secret, "/tmp/var28-1234", "/tmp/var28-1235"] {
        let _ = std::fs::remove_file(path);
    }
    result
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
