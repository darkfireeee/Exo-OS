//! The switch itself, from the freeze to the first program that runs again.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::x86_64::cpu::tsc;
use crate::exophoenix::{golden_mirror, ssr, PhoenixState, PHOENIX_STATE};
use exo_phoenix_ssr::metrics::{
    PhoenixTimingRecord, PHOENIX_FLAG_COLD_DISK_FALLBACK, PHOENIX_FLAG_COLD_RESPAWN,
    PHOENIX_FLAG_CRASH_NMI, PHOENIX_FLAG_KVM_ACCEL, PHOENIX_FLAG_TEXT_HEALED,
    PHOENIX_METRICS_MAGIC, PHOENIX_MODE_COLD_RESPAWN, PHOENIX_MODE_CRASH_NMI,
    PHOENIX_MODE_SOFT_FORCE,
};
#[cfg(not(test))]
use exo_phoenix_ssr::metrics::PHOENIX_FLAG_DEGRADED_FREEZE_TIMEOUT;
use super::{PHOENIX_CYCLE_COUNTER, PHOENIX_FALLBACK_EPOCH};
#[cfg(test)]
use super::IOMMU_DRAIN_CONFIRMED;
use super::devices::{
    reset_irq_watchdogs_after_restore, stage_hard_revoke_iommu,
    stage_soft_revoke_iommu,
};
#[cfg(not(test))]
use super::flags::has_other_mapped_cores;
use super::flags::{
    HANDOFF_B_ACTIVE, HANDOFF_FREEZE_ACK_ALL, HANDOFF_FREEZE_REQ, HANDOFF_NORMAL, current_slot,
    set_handoff_flag_release,
};
#[cfg(not(test))]
use super::freeze::post_switch_smp_coherency;
use super::freeze::{
    reset_freeze_acks_for_targets, send_freeze_ipi_broadcast_except_self,
    wait_freeze_ack_and_drain_timeout_corr33,
};
use super::keys::{
    PHOENIX_FORCE_CRYPTO_TIMEOUT_NS, RAW_NOWAIT, phoenix_wake_entropy, phoenix_wake_reply_endpoint,
    renew_keys,
};
#[cfg(not(test))]
use super::telemetry::emit_phoenix_sla_telemetry;

const INIT_SERVER_ENDPOINT_ID: u64 = 1;
const INIT_MSG_RELAUNCH_STRATE2: u32 = 8;
#[cfg(not(test))]
const INIT_MSG_COLD_RESPAWN_PHOENIX: u32 = 9;
#[cfg(not(test))]
const COLD_RESPAWN_TIMEOUT_NS: u64 = 15_000_000_000; // 15 s safety ceiling for TCG debug/release

fn verify_strate1_waves_o1() -> u32 {
    // Closed Strate 1 wave membership (Spec §4 / P2):
    // Wave R0: crypto_server, memory_server
    // Wave R1: vfs_server, device_server, fb_server
    // Wave R2: init_server
    // O(1) endpoint lookup over the fixed 6-entry closed list — strictly independent
    // of the number of Strate 2 servers or user processes.
    const STRATE1_WAVE_ENDPOINTS: &[&[u8]] = &[
        b"crypto_server",
        b"memory_server",
        b"vfs_server",
        b"device_server",
        b"fb_server",
        b"init_server",
    ];
    let mut online = 0u32;
    for &name in STRATE1_WAVE_ENDPOINTS {
        if crate::ipc::endpoint::lookup_endpoint(name).is_some() {
            online += 1;
        }
    }
    online
}

fn notify_init_relaunch_strate2_async() {
    let Some(init_ep) = crate::ipc::core::types::EndpointId::new(INIT_SERVER_ENDPOINT_ID) else {
        return;
    };
    let mut msg = [0u8; 64];
    // InitRequest layout: sender_pid (u32 = 0), msg_type (u32 = INIT_MSG_RELAUNCH_STRATE2 = 8)
    msg[4..8].copy_from_slice(&INIT_MSG_RELAUNCH_STRATE2.to_le_bytes());
    let _ = crate::ipc::channel::raw::send_raw(init_ep, &msg, RAW_NOWAIT);
}

#[cfg(not(test))]
fn request_init_cold_respawn_phoenix() -> Result<u32, &'static str> {
    let init_ep = crate::ipc::core::types::EndpointId::new(INIT_SERVER_ENDPOINT_ID)
        .ok_or("cold_respawn_invalid_init_ep")?;

    // Unregister endpoints of the servers that `init_server` is about to SIGKILL so readiness
    // polling CANNOT be fooled by stale pre-kill endpoint entries (`F3`).
    const KILLED_ENDPOINTS: &[&[u8]] = &[
        b"crypto_server",
        b"memory_server",
        b"vfs_server",
        b"device_server",
        b"network_server",
        b"scheduler_server",
        b"exo_compositor",
    ];
    for &ep_name in KILLED_ENDPOINTS {
        crate::syscall::table::ipc::force_release_named_endpoint(ep_name);
    }

    let entropy = phoenix_wake_entropy();
    let reply_ep = phoenix_wake_reply_endpoint(entropy ^ 0xC01D_5EA1, tsc::read_tsc())
        .ok_or("cold_respawn_reply_ep")?;
    if !crate::ipc::channel::raw::mailbox_open(reply_ep) {
        return Err("cold_respawn_reply_open_failed");
    }
    // FIX-02: authorize `init_server` (PID 1) to send its single-use ACK to this bit-63 reply endpoint.
    let _ = crate::ipc::rpc::raw::register_ephemeral_reply_cap(reply_ep.get(), 0, 1);

    // InitRequest layout: sender_pid(u32=0), msg_type(u32=9), payload[0..8]=reply_ep(u64).
    let mut msg = [0u8; 64];
    msg[4..8].copy_from_slice(&INIT_MSG_COLD_RESPAWN_PHOENIX.to_le_bytes());
    msg[8..16].copy_from_slice(&reply_ep.get().to_le_bytes());

    if crate::ipc::channel::raw::send_raw(init_ep, &msg, RAW_NOWAIT).is_err() {
        crate::ipc::rpc::raw::unregister_ephemeral_reply_cap(reply_ep.get());
        crate::ipc::channel::raw::mailbox_close(reply_ep);
        return Err("cold_respawn_send_failed");
    }

    let deadline =
        crate::scheduler::timer::clock::monotonic_ns().saturating_add(COLD_RESPAWN_TIMEOUT_NS);
    let mut reply = [0u8; 64];
    let result = loop {
        match crate::ipc::channel::raw::recv_raw(reply_ep, &mut reply, RAW_NOWAIT) {
            Ok(n) if n >= 32 => {
                let status = i64::from_le_bytes([
                    reply[0], reply[1], reply[2], reply[3], reply[4], reply[5], reply[6], reply[7],
                ]);
                let respawned = u32::from_le_bytes([reply[8], reply[9], reply[10], reply[11]]);
                let phx03_ok = u32::from_le_bytes([reply[28], reply[29], reply[30], reply[31]]);
                if status == 0 && respawned >= 4 && phx03_ok == 1 {
                    break Ok(respawned);
                }
                break Err("cold_respawn_wave_failed");
            }
            Ok(_) => break Err("cold_respawn_short_reply"),
            Err(crate::ipc::core::types::IpcError::WouldBlock)
            | Err(crate::ipc::core::types::IpcError::QueueEmpty) => {
                if crate::scheduler::timer::clock::monotonic_ns() >= deadline {
                    break Err("cold_respawn_timeout");
                }
                unsafe {
                    let _ = crate::scheduler::core::switch::cooperative_reschedule();
                }
            }
            Err(_) => break Err("cold_respawn_recv_failed"),
        }
    };

    crate::ipc::rpc::raw::unregister_ephemeral_reply_cap(reply_ep.get());
    crate::ipc::channel::raw::mailbox_close(reply_ep);
    result
}

#[cfg(all(target_arch = "x86_64", not(test)))]
pub(super) struct Strate0IrqGuard {
    rflags: u64,
}

#[cfg(all(target_arch = "x86_64", not(test)))]
impl Strate0IrqGuard {
    #[inline]
    fn enter() -> Self {
        Self {
            rflags: crate::arch::x86_64::save_and_cli(),
        }
    }
}

#[cfg(all(target_arch = "x86_64", not(test)))]
impl Drop for Strate0IrqGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: restores previous CPL0 IF state upon leaving Strate 0 window (`t3`).
        unsafe {
            crate::arch::x86_64::restore_if_enabled(self.rflags);
        }
    }
}

/// The thread that makes a switch, as long as others may be stopped by it. 0: none.
static WHO: AtomicU64 = AtomicU64::new(0);

/// Whatever ends a switch, a fault included, everybody goes on ([`end_what_was_cut`]).
struct Underway;

impl Underway {
    fn begin() -> Self {
        // SAFETY: Ring 0, in a system call: only a number here.
        WHO.store(unsafe { crate::arch::x86_64::smp::percpu::read_current_tcb() }, Ordering::Release);
        Self
    }
}

impl Drop for Underway {
    fn drop(&mut self) {
        let who = WHO.load(Ordering::Acquire);
        end_what_was_cut(who);
    }
}

/// Ends the switch that `thread` was making, if there is one: the others were stopped, and the devices and the memory of the
/// kernel were cut off. For whoever gives up what this thread was doing after a fault, and for a switch that fails.
pub fn end_what_was_cut(thread: u64) {
    if thread == 0 || WHO.compare_exchange(thread, 0, Ordering::AcqRel, Ordering::Relaxed).is_err() {
        return;
    }
    let state = PHOENIX_STATE.load(Ordering::Acquire);
    if state != PhoenixState::Normal as u8 {
        give_back_the_machine();
        #[cfg(not(test))]
        set_handoff_flag_release(HANDOFF_NORMAL);
        PHOENIX_STATE.store(PhoenixState::Normal as u8, Ordering::Release);
    }
}

/// The others run again, with the memory of the kernel and the devices as before.
fn give_back_the_machine() {
    #[cfg(not(test))]
    {
        set_handoff_flag_release(HANDOFF_B_ACTIVE);
        post_switch_smp_coherency(current_slot());
    }
    reset_irq_watchdogs_after_restore();
    // SAFETY: Ring 0: only gives back what the kernel uses all the time.
    unsafe {
        crate::security::exoveil::pks_restore_for_normal_ops();
    }
}

/// Executes an O(1) 3-Strata ExoPhoenix switch cycle in `PHOENIX_MODE_SOFT_FORCE` mode.
pub fn force_phoenix_switch_cycle(trigger_reason: u32) -> Result<PhoenixTimingRecord, &'static str> {
    force_phoenix_switch_cycle_with_mode(trigger_reason, PHOENIX_MODE_SOFT_FORCE)
}

/// Executes a full 3-Strata ExoPhoenix switch cycle supporting `SOFT_FORCE`, `COLD_RESPAWN`,
/// and `CRASH_NMI` modes (`P5`–`P8`), with serialized TSC milestones `t0..t6`, real SMP freeze
/// (`CORR-33` 100 ms), physical Golden RAM Mirror `.text` healing (`P5.3`), `ExoVeil` revocation,
/// KPTI + SMP TLB shootdown (`P6.2`), `ktime` base reset, `T20-001` Ring 0 capability-authenticated
/// `crypto_server` CSPRNG reseed, destructive `COLD_RESPAWN` (`R0 -> R1 -> R2` + `PHX-03`),
/// SSR v7 `+0xC000` persistence, `ExoLedger` audit, and deterministic P6.4 telemetry.
pub fn force_phoenix_switch_cycle_with_mode(
    trigger_reason: u32,
    mode: u32,
) -> Result<PhoenixTimingRecord, &'static str> {
    let cycle_id = PHOENIX_CYCLE_COUNTER.fetch_add(1, Ordering::AcqRel) + 1;
    let tsc_khz = crate::arch::x86_64::time::ktime::current_tsc_khz().max(1_000);

    let mut record = PhoenixTimingRecord::zeroed();
    record.magic = PHOENIX_METRICS_MAGIC;
    record.cycle_id = cycle_id;
    record.trigger_reason = trigger_reason;
    record.tsc_khz = tsc_khz;
    if mode == PHOENIX_MODE_COLD_RESPAWN {
        record.flags |= PHOENIX_FLAG_COLD_RESPAWN;
    } else if mode == PHOENIX_MODE_CRASH_NMI {
        record.flags |= PHOENIX_FLAG_CRASH_NMI;
    }
    if crate::arch::x86_64::virt::detect::hypervisor_type()
        == crate::arch::x86_64::virt::detect::HypervisorType::Kvm
    {
        record.flags |= PHOENIX_FLAG_KVM_ACCEL;
    }

    // Ensure the read-only Golden RAM Mirror is provisioned BEFORE masking interrupts so the
    // Strate 0 critical window (`t0..t3`) performs zero heap allocations and zero disk I/O.
    golden_mirror::init_golden_mirror();

    #[cfg(not(test))]
    {
        if ssr::validate_layout_v7().is_err() {
            let _ = ssr::initialize_layout_v7();
        }
    }

    // Strate 0 atomic critical window (`t0..t3`): mask timer preemption so untrusted Strate 2
    // threads cannot preempt Ring 0 IOMMU lock + Golden RAM Mirror BLAKE3 verification/healing.
    #[cfg(all(target_arch = "x86_64", not(test)))]
    let strate0_irq_guard = Strate0IrqGuard::enter();

    let underway = Underway::begin();
    // t0: Serialized switch start (`lfence; rdtsc`)
    record.t0_freeze_req = tsc::read_tsc_begin();
    PHOENIX_STATE.store(PhoenixState::IsolationSoft as u8, Ordering::Release);

    crate::security::exoledger::exo_ledger_append_p0(
        crate::security::exoledger::ActionTag::HandoffTriggered {
            reason: trigger_reason,
        },
    );

    #[cfg(not(test))]
    let self_slot = current_slot();
    #[cfg(not(test))]
    {
        // First the answers, then the request: a CPU may answer before the interrupt reaches it.
        reset_freeze_acks_for_targets(self_slot);
        set_handoff_flag_release(HANDOFF_FREEZE_REQ);
        if has_other_mapped_cores(self_slot) {
            send_freeze_ipi_broadcast_except_self();
            stage_soft_revoke_iommu();
            if !wait_freeze_ack_and_drain_timeout_corr33(self_slot) {
                // Whoever does not even hear an NMI does not run at all: stopped with its virtual machine, or broken.
                record.flags |= PHOENIX_FLAG_DEGRADED_FREEZE_TIMEOUT;
            }
        } else {
            stage_soft_revoke_iommu();
            set_handoff_flag_release(HANDOFF_FREEZE_ACK_ALL);
        }
    }
    #[cfg(test)]
    {
        IOMMU_DRAIN_CONFIRMED.store(true, Ordering::Release);
    }

    // t1: All peer cores frozen (or CORR-33 100 ms degraded timeout) + soft IOMMU drain complete
    record.t1_freeze_ack_all = tsc::read_tsc_end().0;

    // Hard IOMMU revoke + ExoVeil ephemeral domain revocation + Golden RAM Mirror verify/physical heal
    #[cfg(not(test))]
    stage_hard_revoke_iommu(true);
    unsafe {
        crate::security::exoveil::exoveil_revoke_all_on_handoff();
    }
    PHOENIX_STATE.store(PhoenixState::IsolationHard as u8, Ordering::Release);

    let heal_report = golden_mirror::heal_kernel_a_from_mirror()?;
    if heal_report.used_cold_disk_fallback {
        record.flags |= PHOENIX_FLAG_COLD_DISK_FALLBACK;
    }
    if heal_report.corruption_detected && heal_report.verified_after_heal {
        record.flags |= PHOENIX_FLAG_TEXT_HEALED;
    }

    // t2: Hard IOMMU + ExoForge RAM Mirror verification/physical `.text` healing complete
    record.t2_iommu_and_forge = tsc::read_tsc_end().0;

    // Kernel B active handoff + SMP KPTI/TLB coherency + monotonic time-base & IRQ watchdog reset
    give_back_the_machine();
    PHOENIX_STATE.store(PhoenixState::Restore as u8, Ordering::Release);

    // t3: Kernel B / restored Ring 0 operational (`delta_s0_us` ends here)
    record.t3_kernel_b_active = tsc::read_tsc_end().0;

    // Restore IRQs immediately after `t3` so Wave R0/R1/R2 IPC & respawn can run cleanly.
    #[cfg(all(target_arch = "x86_64", not(test)))]
    drop(strate0_irq_guard);

    // Destructive Cold Respawn (`F3` / P6.3): SIGKILL + parallel R0->R1->R2 + PHX-03 via init_server.
    #[cfg(not(test))]
    if mode == PHOENIX_MODE_COLD_RESPAWN {
        request_init_cold_respawn_phoenix()?;
    }

    // Wave R0 critical crypto reseed (`PHOENIX_WAKE_ENTROPY` + T20-001 CapToken) -> monotonic `epoch_id`
    let epoch_id = if crate::ipc::endpoint::lookup_endpoint(b"crypto_server").is_some() {
        match renew_keys(PHOENIX_FORCE_CRYPTO_TIMEOUT_NS) {
            Ok(ep) => ep,
            Err(_) => {
                // Record degraded fallback explicitly in ExoLedger so a missed crypto_server
                // reseed ACK is never silently hidden behind a monotonic fallback epoch.
                crate::security::exoledger::exo_ledger_append(
                    crate::security::exoledger::ActionTag::Custom {
                        tag: 0x0504_0001,
                        data: cycle_id as u64,
                    },
                );
                PHOENIX_FALLBACK_EPOCH.fetch_add(1, Ordering::AcqRel) + 1
            }
        }
    } else {
        PHOENIX_FALLBACK_EPOCH.fetch_add(1, Ordering::AcqRel) + 1
    };
    record.crypto_epoch_id = epoch_id;

    // t4: `crypto_server` CSPRNG reseeded
    record.t4_crypto_reseeded = tsc::read_tsc_end().0;

    // Closed O(1) Strate 1 wave verification (R0 -> R1 -> R2; zero Strate 2 dependency)
    let strate1_online = verify_strate1_waves_o1();

    // t5: Strate 1 ready — END OF 1 s SLA (`delta_sla_us`)
    record.t5_strate1_ready = tsc::read_tsc_end().0;

    // Trigger asynchronous Strate 2 reconvergence outside the SLA critical path
    if mode != PHOENIX_MODE_COLD_RESPAWN {
        notify_init_relaunch_strate2_async();
    }

    // Release normal handoff state
    #[cfg(not(test))]
    set_handoff_flag_release(HANDOFF_NORMAL);
    PHOENIX_STATE.store(PhoenixState::Normal as u8, Ordering::Release);
    drop(underway);

    // t6: Strate 2 async reconvergence signaled
    record.t6_strate2_ready = tsc::read_tsc_end().0;

    // Compute 128-bit overflow-free microsecond deltas, persist in SSR +0xC000, audit in ExoLedger
    record.compute_deltas();
    ssr::write_timing_record(&record);
    crate::security::exoledger::exo_ledger_append(crate::security::exoledger::ActionTag::Custom {
        tag: 0x5048_5853,
        data: ((cycle_id as u64) << 32) | (record.delta_sla_us & 0xFFFF_FFFF),
    });

    #[cfg(not(test))]
    emit_phoenix_sla_telemetry(&record, strate1_online);
    #[cfg(test)]
    let _ = strate1_online;

    Ok(record)
}
