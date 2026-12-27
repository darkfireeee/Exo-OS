//! The whole qualification, and its helpers.

use crate::raw::*;
use std::collections::BTreeMap;
use std::fs;
use std::thread;
use std::time::{Duration, Instant};
use super::data::{
    test_f4_fpu_sse_avx_integrity, test_f5_exofs_sync_and_mid_epoch_crash,
    test_f6_crypto_nonces_and_t20_001,
};
use super::devices::{
    test_f7_dma_quiescence_and_iommu_fault, test_f8_irq_watchdog_and_masked_since_soak,
    test_f9_exoveil_p0_and_50_cycle_endurance,
};
use super::takeover::{
    test_f1_non_cooperative_and_text_heal, test_f2_smp_freeze_and_corr33,
    test_f3_cold_respawn_and_strate2_reconverge,
};

const SUBCMD_MINT_FAULT_CAP: u64 = 9;
pub(super) const FAULT_KERNEL_A_PANIC: u64 = 10;
pub(super) const FAULT_KERNEL_A_DEADLOCK: u64 = 11;
pub(super) const FAULT_KERNEL_A_TEXT_CORRUPT: u64 = 12;
pub(super) const FAULT_AP_STALL_FREEZE: u64 = 13;
pub(super) const FAULT_STRATE1_COLD_KILL: u64 = 14;
pub(super) const FAULT_EXOFS_CRASH_MID_EPOCH: u64 = 15;
pub(super) const FAULT_IRQ_STORM_AND_MASKED_SINCE: u64 = 16;
pub(super) const FAULT_EXOVEIL_AND_P0_STRESS: u64 = 17;
pub(super) const FAULT_DMA_IOMMU_STRESS: u64 = 18;
pub(super) const FAULT_CRYPTO_AEAD_NONCE_VERIFY: u64 = 19;

pub(super) const CAP_TOKEN_WIRE_SIZE: usize = 80;
pub(super) const EXO_CAP_TYPE_IPC_ENDPOINT: u64 = 2;
pub(super) const EXO_CAP_RIGHT_IPC_SEND: u64 = 1 << 7;
pub(super) const EXO_CAP_RIGHT_IPC_MANAGE: u64 = 1 << 9;

pub fn run_qual_helper(args: &[String]) -> ! {
    match args.first().map(|s| s.as_str()) {
        Some("sleep-victim") => {
            // Disposable victim process for `F7` DMAR fault SIGKILL verification.
            loop {
                thread::sleep(Duration::from_millis(50));
            }
        }
        _ => std::process::exit(99),
    }
}

pub(super) fn mint_fault_cap() -> Result<[u8; CAP_TOKEN_WIRE_SIZE], String> {
    let mut token = [0u8; CAP_TOKEN_WIRE_SIZE];
    let rc = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            SUBCMD_MINT_FAULT_CAP,
            token.as_mut_ptr() as u64,
            token.len() as u64,
            0,
        )
    };
    if rc <= 0 {
        return Err(format!(
            "CAP_PHOENIX_FAULT_INJECT mint failed: rc={rc} (kernel built with --features phoenix-fault-injection?)"
        ));
    }
    Ok(token)
}

pub(super) fn snapshot_process_pids() -> BTreeMap<String, u32> {
    let mut infos = vec![ExoProcessInfoWire::default(); 256];
    let n = unsafe {
        syscall3(
            SYS_EXO_PROCESS_LIST,
            infos.as_mut_ptr() as u64,
            infos.len() as u64,
            core::mem::size_of::<ExoProcessInfoWire>() as u64,
        )
    };
    let mut map = BTreeMap::new();
    if n <= 0 {
        return map;
    }
    for info in &infos[..(n as usize).min(infos.len())] {
        let end = info
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(info.name.len());
        if let Ok(name) = core::str::from_utf8(&info.name[..end]) {
            if !name.is_empty() && info.pid > 0 {
                map.insert(name.to_string(), info.pid);
            }
        }
    }
    map
}

pub(super) fn find_pid_matching(procs: &BTreeMap<String, u32>, prefixes: &[&str]) -> Option<u32> {
    for (k, &pid) in procs {
        for p in prefixes {
            if k.starts_with(p) {
                return Some(pid);
            }
        }
    }
    None
}

pub(super) fn read_leak_snapshot(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<PhoenixLeakSnapshotWire, String> {
    let mut snap = PhoenixLeakSnapshotWire::default();
    let rc = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_EXOVEIL_AND_P0_STRESS,
            token.as_ptr() as u64,
            1,
            &mut snap as *mut PhoenixLeakSnapshotWire as u64,
        )
    };
    if rc != 0 {
        return Err(format!("leak snapshot failed: rc={rc}"));
    }
    Ok(snap)
}

pub fn run_phoenix_qualification(suite: &str, exit_qemu: bool) -> ! {
    let _ = fs::create_dir_all("/tmp");
    exo_log_line(&format!("[EXO_QUAL] START SUITE={suite}"));

    let token = match mint_fault_cap() {
        Ok(t) => t,
        Err(err) => {
            exo_log_line(&format!("[EXO_QUAL] INIT FAIL DETAIL=\"{err}\""));
            exo_log_line("[EXO_QUAL] SUMMARY PASS=0 FAIL=1 TOTAL=1");
            if exit_qemu {
                compliance_exit_qemu(false);
            }
            std::process::exit(1);
        }
    };

    // P5.0 negative check: invoking destructive injector WITHOUT CAP_PHOENIX_FAULT_INJECT MUST return -EPERM.
    let unauth_rc = unsafe { syscall4(SYS_EXOPHOENIX_TEST, FAULT_KERNEL_A_PANIC, 0, 0, 0) };
    if unauth_rc != EPERM {
        exo_log_line(&format!(
            "[EXO_QUAL] P5_CAP_GATE FAIL DETAIL=\"missing CAP_PHOENIX_FAULT_INJECT expected EPERM (-1), got {unauth_rc}\""
        ));
        exo_log_line("[EXO_QUAL] SUMMARY PASS=0 FAIL=1 TOTAL=1");
        if exit_qemu {
            compliance_exit_qemu(false);
        }
        std::process::exit(1);
    }

    if let Ok(snap) = read_leak_snapshot(&token) {
        exo_log_line(&format!(
            "[EXO_QUAL] ENV CPUS={} ACCEL={} VTD_UNITS={} FREE_FRAMES={} ACTIVE_PIDS={} HEARTBEAT={}",
            snap.online_cpus,
            if snap.is_kvm != 0 { "KVM" } else { "TCG" },
            snap.vtd_units,
            snap.free_frames,
            snap.active_pids,
            snap.heartbeat
        ));
    }

    type QualFn = fn(&[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String>;
    let all_tests: &[(&str, &str, QualFn)] = &[
        ("F1", "faults", test_f1_non_cooperative_and_text_heal),
        ("F2", "smp-cold", test_f2_smp_freeze_and_corr33),
        ("F3", "smp-cold", test_f3_cold_respawn_and_strate2_reconverge),
        ("F4", "gi05", test_f4_fpu_sse_avx_integrity),
        ("F5", "gi05", test_f5_exofs_sync_and_mid_epoch_crash),
        ("F6", "gi05", test_f6_crypto_nonces_and_t20_001),
        ("F7", "kvm", test_f7_dma_quiescence_and_iommu_fault),
        ("F8", "gi05", test_f8_irq_watchdog_and_masked_since_soak),
        ("F9", "gi05", test_f9_exoveil_p0_and_50_cycle_endurance),
    ];

    let mut pass = 0usize;
    let mut fail = 0usize;
    let mut total = 0usize;

    for &(id, group, func) in all_tests {
        let include = match suite {
            "all" | "kvm" => true,
            "faults" => group == "faults",
            "smp-cold" => group == "smp-cold",
            "gi05" => group == "gi05" || id == "F7",
            other => other.eq_ignore_ascii_case(id),
        };
        if !include {
            continue;
        }
        total += 1;
        let t0 = Instant::now();
        match func(&token) {
            Ok(info) => {
                pass += 1;
                let clean = info.trim().replace('\n', " | ");
                exo_log_line(&format!(
                    "[EXO_QUAL] {} PASS DURATION_MS={} INFO=\"{}\"",
                    id,
                    t0.elapsed().as_millis(),
                    clean
                ));
            }
            Err(detail) => {
                fail += 1;
                let clean = detail.trim().replace('\n', " | ");
                exo_log_line(&format!(
                    "[EXO_QUAL] {} FAIL DURATION_MS={} DETAIL=\"{}\"",
                    id,
                    t0.elapsed().as_millis(),
                    clean
                ));
            }
        }
    }

    exo_log_line(&format!(
        "[EXO_QUAL] SUMMARY PASS={} FAIL={} TOTAL={}",
        pass, fail, total
    ));

    if exit_qemu {
        compliance_exit_qemu(fail == 0 && total > 0);
    }
    std::process::exit(if fail == 0 && total > 0 { 0 } else { 1 });
}
