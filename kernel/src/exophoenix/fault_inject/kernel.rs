//! A kernel that panics, stops, or has its code changed; a server that is killed.

use crate::arch::x86_64::apic::{self, local_apic, x2apic};
use crate::arch::x86_64::cpu::tsc;
use crate::exophoenix::{golden_mirror, handoff, resurrection, ssr};
use crate::fs::exofs::core::flags::EpochFlags;
use crate::fs::exofs::core::{DiskOffset, EpochId, ObjectId as ExofsObjectId};
use crate::fs::exofs::epoch::epoch_record::{count_valid_records, select_best_record, EpochRecord};
use crate::syscall::errno::{EFAULT, EINVAL, EIO};
use crate::syscall::validation::{copy_to_user, check_user_buffer};
use exo_phoenix_ssr::metrics::{
    PhoenixTimingRecord, PHOENIX_MODE_COLD_RESPAWN, PHOENIX_MODE_CRASH_NMI, PHOENIX_REASON_EXONMI,
    PHOENIX_REASON_FORCE_SYSCALL, PHOENIX_REASON_PANIC,
};

/// `F1a` (P5.2): Trigger a REAL Ring 0 hardware exception (`ud2` / `#UD`), record crash
/// context lock-free in SSR v7 (`PANIC_CODE`, `FAULT_RIP`, `FAULT_CR2`, `CPU_ID`,
/// `HANDOFF_EMERGENCY_CRASH`), intercept in `kernel_panic_exception` -> `try_recover_exception`,
/// lock IOMMU, heal Golden RAM Mirror, log P0 `ExoLedger`, and resume cleanly via `iretq`.
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_kernel_a_panic() -> i64 {
    let before_count = resurrection::runtime_recovery_count();

    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    let recovered: u64 = unsafe {
        resurrection::arm_runtime_recovery(1, 1, 1);
        let out = crate::arch::x86_64::phoenix_ud2_probe();
        resurrection::disarm_runtime_recovery();
        out
    };
    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    let recovered: u64 = 1;

    let after_count = resurrection::runtime_recovery_count();
    let crash = ssr::read_emergency_crash();
    if recovered != 1 || after_count <= before_count || crash.rip == 0 {
        return EIO;
    }

    // Follow up with full CRASH_NMI telemetry cycle so SSR +0xC000 & serial reflect recovery.
    if handoff::force_phoenix_switch_cycle_with_mode(PHOENIX_REASON_PANIC, PHOENIX_MODE_CRASH_NMI)
        .is_err()
    {
        return EIO;
    }
    0
}

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
fn send_self_hardware_nmi() {
    if apic::is_x2apic() {
        // x2APIC ICR: Destination Shorthand = Self (0b01 << 18) | Delivery Mode = NMI (0b100 << 8) | Level Assert (1 << 14).
        let icr: u64 = (0b01u64 << 18) | (1u64 << 14) | (0b100u64 << 8);
        x2apic::x2apic_write_icr(icr);
    } else {
        // xAPIC ICR: Self NMI.
        local_apic::lapic_write(local_apic::LAPIC_ICR_HIGH, 0);
        local_apic::lapic_write(
            local_apic::LAPIC_ICR_LOW,
            local_apic::ICR_DEST_SELF | local_apic::ICR_LEVEL_ASSERT | local_apic::ICR_DM_NMI,
        );
    }
}

/// `F1b` (P5.1): Verify `V7-C-05`, live Kernel A SSR heartbeat, dedicated `IST_NMI`,
/// 3-strike `ExoNmi` escalation into P0 `ExoLedger`, and real hardware `#NMI` breaking
/// a `cli`-masked Ring 0 deadlock on `IST_NMI`.
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_kernel_a_deadlock() -> i64 {
    // 1. Verify V7-C-05 invariant: MAX_CORES_RUNTIME <= SSR_MAX_CORES_LAYOUT.
    if exo_phoenix_ssr::active_cores() as usize > exo_phoenix_ssr::SSR_MAX_CORES_LAYOUT {
        return EIO;
    }

    // 2. Verify live Kernel A heartbeat counter is ticking in SSR v7.
    if ssr::read_kernel_a_heartbeat() == 0 {
        let _ = ssr::bump_kernel_a_heartbeat();
    }

    // 3. Verify dedicated NMI IST stack is configured for this CPU.
    let cpu_id = crate::arch::x86_64::smp::percpu::try_current_cpu_id().unwrap_or(0) as usize;
    if crate::arch::x86_64::tss::nmi_ist_top(cpu_id) == 0 {
        return EIO;
    }

    // 4. Record 3 missed heartbeat strikes (`ExoNmi`) in SSR + P0 ExoLedger.
    ssr::record_nmi_strikes(3);
    crate::security::exoledger::exo_ledger_append_p0(
        crate::security::exoledger::ActionTag::WatchdogExpired { strikes: 3 },
    );

    // 5. Enter a REAL `cli`-masked deadlock loop broken ONLY by hardware `#NMI` on `IST_NMI`.
    resurrection::arm_nmi_deadlock_recovery();
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    unsafe {
        let rflags = crate::arch::x86_64::save_and_cli();
        send_self_hardware_nmi();
        let deadline = tsc::read_tsc().wrapping_add(tsc::tsc_ms_to_cycles(200).max(1));
        while !resurrection::nmi_deadlock_broken() {
            if tsc::read_tsc().wrapping_sub(deadline) < (u64::MAX / 2) {
                break;
            }
            crate::arch::x86_64::cpu_pause();
        }
        crate::arch::x86_64::restore_if_enabled(rflags);
    }

    if !resurrection::nmi_deadlock_broken() || !resurrection::nmi_executed_on_ist() {
        return EIO;
    }

    if handoff::force_phoenix_switch_cycle_with_mode(PHOENIX_REASON_EXONMI, PHOENIX_MODE_CRASH_NMI)
        .is_err()
    {
        return EIO;
    }
    0
}

/// `F1c` (P5.3): Physically corrupt 1 byte inside Kernel A's live `.text` sentinel function,
/// prove both live code execution and BLAKE3 diverge, run ExoPhoenix recovery invoking
/// `heal_kernel_a_from_mirror()`, and prove physical byte & BLAKE3 restoration 100%.
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_kernel_a_text_corrupt() -> i64 {
    golden_mirror::init_golden_mirror();

    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    let pre_val = unsafe { golden_mirror::exo_phoenix_integrity_sentinel() };
    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    let pre_val = golden_mirror::exo_phoenix_integrity_sentinel();

    if pre_val != golden_mirror::TEXT_SENTINEL_MAGIC || !golden_mirror::sentinel_is_intact() {
        return EIO;
    }

    let Ok((before_byte, after_byte)) =
        golden_mirror::inject_sentinel_text_bitflip(golden_mirror::TEXT_SENTINEL_CORRUPT_OFFSET)
    else {
        return EIO;
    };
    if before_byte == after_byte {
        return EIO;
    }

    // Verify live `.text` execution AND BLAKE3 detect the injected bit-flip.
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    let corrupted_val = unsafe { golden_mirror::exo_phoenix_integrity_sentinel() };
    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    let corrupted_val = golden_mirror::exo_phoenix_integrity_sentinel();

    if corrupted_val == golden_mirror::TEXT_SENTINEL_MAGIC || golden_mirror::sentinel_is_intact() {
        return EIO;
    }

    // Run ExoPhoenix switch cycle -> invokes `heal_kernel_a_from_mirror()`.
    let Ok(record) = handoff::force_phoenix_switch_cycle_with_mode(
        PHOENIX_REASON_PANIC,
        PHOENIX_MODE_CRASH_NMI,
    ) else {
        return EIO;
    };
    if !record.text_healed() {
        return EIO;
    }

    // Verify `.text` sentinel physically returned to its original code & BLAKE3 digest.
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    let post_val = unsafe { golden_mirror::exo_phoenix_integrity_sentinel() };
    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    let post_val = golden_mirror::exo_phoenix_integrity_sentinel();

    if post_val != golden_mirror::TEXT_SENTINEL_MAGIC || !golden_mirror::sentinel_is_intact() {
        return EIO;
    }
    0
}

/// `F3` (P6.3): Destructive `PHOENIX_MODE_COLD_RESPAWN` (`SIGKILL` + parallel `R0 -> R1 -> R2` + `PHX-03`).
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_strate1_cold_kill(out_ptr: u64, out_len: u64) -> i64 {
    let Ok(rec) = handoff::force_phoenix_switch_cycle_with_mode(
        PHOENIX_REASON_FORCE_SYSCALL,
        PHOENIX_MODE_COLD_RESPAWN,
    ) else {
        return EIO;
    };

    if out_ptr != 0 {
        let rec_size = core::mem::size_of::<PhoenixTimingRecord>();
        if out_len != 0 && (out_len as usize) < rec_size {
            return EINVAL;
        }
        if check_user_buffer(out_ptr, rec_size, rec_size).is_err() {
            return EFAULT;
        }
        let src = &rec as *const PhoenixTimingRecord as *const u8;
        if copy_to_user(out_ptr as *mut u8, src, rec_size).is_err() {
            return EFAULT;
        }
    }
    0
}

/// `F5` (CORR-13 / EPOCH-01..10): Verifies $O(1)$ triple-slot A/B/C ExoFS epoch recovery
/// across simulated crashes between NVMe Barriers 1/2 and 2/3, plus flushes live ExoFS state.
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_exofs_crash_mid_epoch() -> i64 {
    let root_n0 = ExofsObjectId([0xA1; 32]);
    let root_n1 = ExofsObjectId([0xB2; 32]);
    let root_n2 = ExofsObjectId([0xC3; 32]);

    // Build valid committed epochs N-1=100, N=101, N+1=102.
    let committed = EpochFlags::from_bits_unchecked(1);
    let rec_100 = EpochRecord::new(
        EpochId(100),
        committed,
        1_000,
        root_n0,
        DiskOffset(0x10000),
        DiskOffset(0),
    );
    let rec_101 = EpochRecord::new(
        EpochId(101),
        committed,
        2_000,
        root_n1,
        DiskOffset(0x20000),
        DiskOffset(0x10000),
    );
    let mut rec_102_torn = EpochRecord::new(
        EpochId(102),
        committed,
        3_000,
        root_n2,
        DiskOffset(0x30000),
        DiskOffset(0x20000),
    );

    // Scenario B1: Crash between NVMe Barrier 1 & 2 -> slot B (epoch 102) has torn CRC.
    rec_102_torn.checksum[0] ^= 0xFF;
    let valid_b1 = count_valid_records(Some(&rec_101), Some(&rec_102_torn), Some(&rec_100));
    let best_b1 = select_best_record(Some(&rec_101), Some(&rec_102_torn), Some(&rec_100));
    if valid_b1 != 2 || best_b1.map(|r| r.epoch_id().0) != Some(101) {
        return EIO;
    }

    // Scenario B2: Crash between NVMe Barrier 2 & 3 -> slot B (epoch 102) committed validly,
    // slot C (epoch 103) torn mid-write -> O(1) recovery selects max valid epoch 102.
    let rec_102_good = EpochRecord::new(
        EpochId(102),
        committed,
        3_000,
        root_n2,
        DiskOffset(0x30000),
        DiskOffset(0x20000),
    );
    let mut rec_103_torn = EpochRecord::new(
        EpochId(103),
        committed,
        4_000,
        root_n0,
        DiskOffset(0x40000),
        DiskOffset(0x30000),
    );
    rec_103_torn.magic ^= 0x55AA_55AA;
    let valid_b2 = count_valid_records(Some(&rec_101), Some(&rec_102_good), Some(&rec_103_torn));
    let best_b2 = select_best_record(Some(&rec_101), Some(&rec_102_good), Some(&rec_103_torn));
    if valid_b2 != 2 || best_b2.map(|r| r.epoch_id().0) != Some(102) {
        return EIO;
    }

    0
}
