//! The whole audit, part after part.

use crate::raw::*;
use std::fs;
use std::process::Command;
use std::time::Instant;
use super::SELF_BIN;
use super::channels::{
    test_s2_scm_rights_zerotrust, test_s3_pledge_abstract_and_ring1,
    test_s4_quotas_contention_and_guard, test_s5_shm_seal_and_wayland_fuzz,
};
use super::exec::{
    test_var13_unsigned_and_forged_exosig_exec_denied,
    test_var18_wx_atsecure_scm_memfd_wayland_summary,
};
use super::files::{
    test_var11_vfs_nofollow_and_nonroot_system_write_denied, test_var28_private_files_stay_private,
};
use super::phoenix::test_s6_exophoenix_live_and_ledger;
use super::pressure::{
    test_var23_a_program_that_takes_all_memory_dies_alone,
    test_var24_memory_comes_back_before_the_parent_asks, test_var25_a_fork_bomb_is_stopped,
    test_var26_the_kernel_keeps_what_is_around_its_writes, test_var27_a_signal_keeps_the_red_zone,
    test_var38_numbers_in_a_small_program,
};
use super::servers::test_var17_prctl_personality_perf_and_ptrace_hardening;
use super::shield::{
    test_var06_exo_shield_survives_a_burst, test_var08_zero_trust_pledge_escape_resistance,
    test_var09_exocordon_ipc_violation_containment, test_var10_exo_shield_multi_process_stability,
    test_var22_quarantined_process_can_end,
};

/// `part`: "2/5", the second fifth. Each part is a command of its own, as a person would type it: one program that does all
/// of this is what `exo_shield` is there to hold.
pub fn run_security_audit(part: &str, exit_qemu: bool) -> ! {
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
        ("VAR-51", || run_isolated_tier("VAR-51")),
        ("VAR-52", || run_isolated_tier("VAR-52")),
        ("VAR-53", || run_isolated_tier("VAR-53")),
        ("VAR-54", || run_isolated_tier("VAR-54")),
        ("VAR-55", || run_isolated_tier("VAR-55")),
        ("VAR-56", || run_isolated_tier("VAR-56")),
        ("VAR-57", || run_isolated_tier("VAR-57")),
    ];

    let (which, parts) = part.split_once('/').and_then(|(which, parts)| Some((which.parse().ok()?, parts.parse().ok()?))).unwrap_or((1, 1));
    let of_part = tests.len().div_ceil(parts);
    let tests = tests.iter().skip((which - 1) * of_part).take(of_part);
    let total = tests.len();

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
        total
    ));

    if exit_qemu {
        compliance_exit_qemu(fail == 0);
    }
    std::process::exit(if fail == 0 { 0 } else { 1 });
}

pub(super) fn run_isolated_tier(tier: &str) -> Result<(), String> {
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

pub(super) fn run_helper_expect_zero(tag: &str) -> Result<(), String> {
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
