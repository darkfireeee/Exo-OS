//! What the program does when the audit starts it again.

use crate::raw::*;
use std::fs;
use std::thread;
use std::time::{Duration, Instant};
use super::exec::{
    s1_anonymous_exec_denied, s1_unsigned_files_exec_denied, test_s1_wx_exec_and_at_secure,
    test_var21_mprotect_keeps_the_rights_of_the_mapping,
};
use super::files::{test_var28_private_files_stay_private, var28_stranger};
use super::pressure::{TOTAL, free_memory, memory, take_memory};
use super::servers::{
    test_var01_nobody_writes_in_the_name_of_init, test_var02_ephemeral_reply_cap_hijack_denied,
    test_var03_forged_phoenix_wake_entropy_denied, test_var04_ipc_register_endpoint_hijack_denied,
    test_var05_exokairos_cap_ttl_expiration, test_var12_network_server_raw_socket_denied_for_ring3,
    test_var14_fb_server_root_desktop_and_surface1_protected,
    test_var15_input_keystroke_and_tty_pgrp_hijack_denied,
    test_var16_privileged_ring1_control_opcodes_denied,
};
use super::shield::{
    QUARANTINED, in_quarantine, test_var07_exo_shield_cap_gate_and_drain_isolation,
    var06_heartbeat_burst,
};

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
        Some("var51") => crate::lives::after_exec(args.get(1).map_or("", String::as_str)),
        Some("sec-tier") => {
            let tier = args.get(1).map(|s| s.as_str()).unwrap_or("");
            let res = match tier {
                "S1" => test_s1_wx_exec_and_at_secure(),
                "S1-anonymous" => s1_anonymous_exec_denied(),
                "S1-files" => s1_unsigned_files_exec_denied(),
                "VAR-01" => test_var01_nobody_writes_in_the_name_of_init(),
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
                "VAR-51" => crate::lives::run(),
                "VAR-52" => crate::memory_limits::run(),
                "VAR-53" => crate::doors_between::run(),
                "VAR-54" => crate::false_folders::run(),
                "VAR-55" => crate::long_calls::run(),
                "VAR-56" => crate::at_once::run(),
                "VAR-57" => crate::backwards::run(),
                // An hour long: `scripts/qemu/run_versions_check.py`.
                "VAR-58" => crate::spoiler::run(),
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
        // For `scripts/qemu/run_replace_check.py`: a file, then how many turns.
        Some("survivor") => {
            let turns = args.get(2).and_then(|turns| turns.parse().ok()).unwrap_or(1000);
            std::process::exit(crate::survivor::run(args.get(1).map_or("/home/user/survivor.txt", String::as_str), turns));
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
