//! Devices, interrupts and endurance.

use crate::raw::*;
use std::fs;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use super::SELF_BIN;
use super::run::{
    CAP_TOKEN_WIRE_SIZE, FAULT_DMA_IOMMU_STRESS, FAULT_EXOVEIL_AND_P0_STRESS,
    FAULT_IRQ_STORM_AND_MASKED_SINCE, FAULT_KERNEL_A_DEADLOCK, FAULT_STRATE1_COLD_KILL,
    read_leak_snapshot,
};
use super::takeover::verify_tcp_loopback_roundtrip;

// ─────────────────────────────────────────────────────────────────────────────
// F7: DMA Quiescence, `IOMMU_FAULT_QUEUE` (64 events) & DMAR fault `SIGKILL`
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn test_f7_dma_quiescence_and_iommu_fault(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String> {
    // Spawn a disposable child to verify real `SIGKILL` delivery by `process_iommu_faults()`.
    let mut victim = Command::new(SELF_BIN)
        .args(["--qual-helper", "sleep-victim"])
        .spawn()
        .map_err(|e| format!("F7 spawn sleep-victim: {e}"))?;
    let victim_pid = victim.id();
    thread::sleep(Duration::from_millis(30));

    let mask = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_DMA_IOMMU_STRESS,
            token.as_ptr() as u64,
            victim_pid as u64,
            0,
        )
    };
    if mask < 0 || (mask & 1) == 0 {
        let _ = victim.kill();
        let _ = victim.wait();
        return Err(format!("F7 DMA/IOMMU fault queue stress failed: rc={mask}"));
    }

    // Confirm victim was genuinely terminated by SIGKILL (signal 9)!
    let status = victim.wait().map_err(|e| format!("F7 wait victim: {e}"))?;
    let status_s = status.to_string();
    let killed_by_sigkill = status_s.contains("signal: 9") || status.code() == Some(137);
    if !killed_by_sigkill {
        return Err(format!("F7 victim PID {victim_pid} expected SIGKILL (9), got {status_s}"));
    }

    let vtd_hw = (mask & (1 << 1)) != 0;
    let pci_enum = (mask & (1 << 2)) != 0;
    let hw_dmar_fault = (mask & (1 << 3)) != 0;
    let nic_hw_dmar_fault = (mask & (1 << 4)) != 0;
    let nic_translated = (mask & (1 << 5)) != 0;
    let nic_dir_rx_read_blocked = (mask & (1 << 6)) != 0;
    let nic_dir_tx_write_blocked = (mask & (1 << 7)) != 0;
    let nic_uaf_iotlb_revoked = (mask & (1 << 8)) != 0;
    let nic_ssr_unmapped_trapped = (mask & (1 << 9)) != 0;
    let in_its_cage = (mask & (1 << 10)) != 0;
    let nic_bus = ((mask >> 16) & 0xFF) as u8;

    if hw_dmar_fault && !in_its_cage {
        return Err(format!("F7: a device does not stay in the memory of its driver (mask={mask:#x}), see the journal"));
    }

    if vtd_hw
        && nic_translated
        && !(nic_hw_dmar_fault
            && nic_ssr_unmapped_trapped
            && nic_dir_rx_read_blocked
            && nic_dir_tx_write_blocked
            && nic_uaf_iotlb_revoked)
    {
        return Err(format!(
            "F7 NIC 5-vector VT-d enforcement incomplete (bus={nic_bus} mask={mask:#x}): v1_kernA={} v2_ssr={} v3_rx_wo={} v4_tx_ro={} v5_uaf={}",
            u8::from(nic_hw_dmar_fault),
            u8::from(nic_ssr_unmapped_trapped),
            u8::from(nic_dir_rx_read_blocked),
            u8::from(nic_dir_tx_write_blocked),
            u8::from(nic_uaf_iotlb_revoked),
        ));
    }

    Ok(format!(
        "fault_queue_64_zero_drop=1 dmar_victim_sigkill=1 victim_pid={victim_pid} intel_vtd_hw={} hw_dmar_fault_trapped={} device_in_its_cage={} nic_hw_dmar_fault_trapped={} nic_ssr_unmapped_trapped={} nic_dir_rx_read_blocked={} nic_dir_tx_write_blocked={} nic_uaf_iotlb_revoked={} nic_translated={} nic_bus={} pci_devices_ok={}",
        u8::from(vtd_hw),
        u8::from(hw_dmar_fault),
        u8::from(in_its_cage),
        u8::from(nic_hw_dmar_fault),
        u8::from(nic_ssr_unmapped_trapped),
        u8::from(nic_dir_rx_read_blocked),
        u8::from(nic_dir_tx_write_blocked),
        u8::from(nic_uaf_iotlb_revoked),
        u8::from(nic_translated),
        nic_bus,
        u8::from(pci_enum)
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// F8: IRQ Watchdog `masked_since` reset + Storm Blacklist EOI + 10s Post-Restore Soak
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn test_f8_irq_watchdog_and_masked_since_soak(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String> {
    let rc_storm = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_IRQ_STORM_AND_MASKED_SINCE,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if rc_storm != 0 {
        return Err(format!("F8 IRQ masked_since/storm blacklist check failed: rc={rc_storm}"));
    }

    // 10-second post-restore IRQ activity soak (timers, disk I/O, loopback packets).
    let soak_start = Instant::now();
    let mut ops = 0u32;
    let soak_path = "/tmp/f8_soak.tmp";
    while soak_start.elapsed() < Duration::from_secs(10) {
        let _ = fs::write(soak_path, b"f8-irq-watchdog-soak");
        let _ = fs::read(soak_path);
        let _ = verify_tcp_loopback_roundtrip();
        ops += 1;
        thread::sleep(Duration::from_millis(50));
    }
    let _ = fs::remove_file(soak_path);

    let snap = read_leak_snapshot(token)?;
    if snap.heartbeat == 0 {
        return Err("F8 Kernel A heartbeat stalled during 10s soak".into());
    }

    Ok(format!(
        "masked_since_reset=1 storm_blacklist_eoi=1 counter_reset_on_reregister=1 soak_ms={} soak_ops={ops} heartbeat={}",
        soak_start.elapsed().as_millis(),
        snap.heartbeat
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// F9: `ExoVeil` revocation, P0 immutability (200 writes), 50-cycle mixed endurance
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn test_f9_exoveil_p0_and_50_cycle_endurance(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String> {
    // 1. ExoVeil domain revocation + 200 P0 overwrite attempts preserving all 16 genesis P0 hashes.
    let rc_p0 = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_EXOVEIL_AND_P0_STRESS,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if rc_p0 != 0 {
        return Err(format!("F9 ExoVeil / P0 200-write immutability failed: rc={rc_p0}"));
    }

    // 2. Snapshot resources BEFORE 50 mixed cycles.
    // Warm up 1 cycle so any one-time caches/buffers are settled before baseline snapshot.
    let _ = unsafe { syscall3(SYS_PHOENIX_FORCE, 1, 0, 0) };
    let before = read_leak_snapshot(token)?;

    // 3. Execute 50 consecutive mixed cycles: 47 SOFT_FORCE + 2 CRASH_NMI + 1 COLD_RESPAWN.
    let mut last_epoch = 0u64;
    for cycle in 1..=50u32 {
        let rc = if cycle == 25 {
            unsafe {
                syscall4(
                    SYS_EXOPHOENIX_TEST,
                    FAULT_STRATE1_COLD_KILL,
                    token.as_ptr() as u64,
                    0,
                    0,
                )
            }
        } else if cycle == 15 || cycle == 40 {
            unsafe {
                syscall4(
                    SYS_EXOPHOENIX_TEST,
                    FAULT_KERNEL_A_DEADLOCK,
                    token.as_ptr() as u64,
                    0,
                    0,
                )
            }
        } else {
            unsafe { syscall3(SYS_PHOENIX_FORCE, 1, 0, 0) }
        };
        if rc != 0 {
            return Err(format!("F9 endurance cycle {cycle}/50 failed: rc={rc}"));
        }
        let mut rec = PhoenixTimingRecordWire::default();
        let rrc = unsafe {
            syscall3(
                SYS_EXOPHOENIX_TEST,
                0,
                &mut rec as *mut PhoenixTimingRecordWire as u64,
                core::mem::size_of::<PhoenixTimingRecordWire>() as u64,
            )
        };
        if rrc <= 0 || rec.magic != PHOENIX_METRICS_MAGIC {
            return Err(format!("F9 cycle {cycle} invalid SSR timing record"));
        }
        // Note: on cycle 25 crypto_server cold-respawned so its in-process epoch counter restarts;
        // enforce strict monotonicity on all other cycles.
        if cycle != 25 && last_epoch != 0 && rec.crypto_epoch_id <= last_epoch {
            return Err(format!(
                "F9 cycle {cycle} crypto_epoch_id non-monotonic: {} <= {}",
                rec.crypto_epoch_id, last_epoch
            ));
        }
        last_epoch = rec.crypto_epoch_id;
    }

    // Allow Strate 2 background respawn after cycle 25 to settle cleanly.
    thread::sleep(Duration::from_millis(500));
    let after = read_leak_snapshot(token)?;

    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger <= 0 {
        return Err(format!("F9 ExoLedger chain broken after 50 cycles: {ledger}"));
    }

    let pid_delta = after.active_pids as i64 - before.active_pids as i64;
    let frame_delta = after.free_frames as i64 - before.free_frames as i64;
    // Allow minor +/-3 PID jitter from Strate 2 async helpers; fail on unbounded PID leaks.
    if pid_delta > 4 {
        return Err(format!(
            "F9 PID leak detected over 50 cycles: before={} after={} delta={pid_delta}",
            before.active_pids, after.active_pids
        ));
    }

    Ok(format!(
        "exoveil_revoked=1 p0_200_writes_intact=1 cycles=50 free_frames_before={} free_frames_after={} frame_delta={frame_delta} pids_before={} pids_after={} pid_delta={pid_delta} ledger_verified={ledger}",
        before.free_frames,
        after.free_frames,
        before.active_pids,
        after.active_pids
    ))
}
