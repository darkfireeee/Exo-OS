use super::*;
use exo_shield::{engine, ml};
use exo_syscall_abi as syscall;

// ── Kernel Security Feed (TIER 3.1) ─────────────────────────────────────────

/// Mirror of `kernel::security::shield_feed::ShieldEvent` (40 bytes, stable ABI
/// of syscall `SYS_EXO_SHIELD_DRAIN`). The kernel pushes security events
/// (IPC/syscall denials, etc.) here; we drain and inject them into the engine.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KShieldEvent {
    pub pid: u32,
    pub event_type: u8,
    pub severity: u8,
    pub _pad: [u8; 2],
    pub opcode: u32,
    pub _pad2: u32,
    pub arg0: u64,
    pub arg1: u64,
    pub seq: u64,
}

impl KShieldEvent {
    pub const fn zero() -> Self {
        Self {
            pid: 0,
            event_type: 0,
            severity: 0,
            _pad: [0; 2],
            opcode: 0,
            _pad2: 0,
            arg0: 0,
            arg1: 0,
            seq: 0,
        }
    }
}

pub const SHIELD_FEED_BATCH: usize = 64;

/// The process has ended (kernel `shield_feed::event_type::GONE`).
const KERNEL_GONE: u8 = 6;

/// Maps the kernel feed event category to `engine::EventType`
/// (different values — see shield_feed::event_type on the kernel side).
pub fn map_kernel_event_type(et: u8) -> engine::EventType {
    match et {
        0 => engine::EventType::Process,    // kernel PROCESS
        1 => engine::EventType::Syscall,    // kernel SYSCALL
        2 => engine::EventType::Memory,     // kernel MEMORY
        3 => engine::EventType::Network,    // kernel NETWORK
        4 => engine::EventType::Ipc,        // kernel IPC
        5 => engine::EventType::Capability, // kernel CAPABILITY
        7 => engine::EventType::Filesystem, // kernel FILESYSTEM
        other => engine::EventType::Custom(other),
    }
}

/// Drains the kernel→shield security event feed and injects each
/// event into the NGAV pipeline (hooks + engine + auto-containment). This is the
/// live FEED that prevents the NGAV from being blind (TIER 3.1).
pub fn drain_shield_feed() {
    let mut buf = [KShieldEvent::zero(); SHIELD_FEED_BATCH];

    // FIX-05: Drain up to 4 batches per tick so bursts cannot starve the ring.
    for _batch in 0..4 {
        // SAFETY: `buf` is a valid stack-allocated array of `SHIELD_FEED_BATCH` `#[repr(C)]` `KShieldEvent`s.
        let n = unsafe {
            syscall::syscall3(
                syscall::SYS_EXO_SHIELD_DRAIN,
                buf.as_mut_ptr() as u64,
                SHIELD_FEED_BATCH as u64,
                0,
            )
        };
        if n <= 0 {
            return;
        }
        let count = (n as usize).min(SHIELD_FEED_BATCH);
        let tick = current_tick();

        for ev in &buf[..count] {
            if ev.pid == 0 {
                continue;
            }
            if ev.event_type == KERNEL_GONE {
                forget_process(ev.pid);
                continue;
            }
            let event = engine::MonitoredEvent {
                pid: ev.pid,
                event_type: map_kernel_event_type(ev.event_type),
                opcode: ev.opcode,
                arg0: ev.arg0,
                arg1: ev.arg1,
                timestamp: tick,
                severity: engine::ThreatLevel::from_u8(ev.severity),
            };
            // NGAV pipeline: hooks + ML ensemble + engine submission.
            let hook_result = process_security_hooks(&event, &[]);
            let data = behaviour_data_for_event(&event, &hook_result);
            let fv = ml::FeatureExtractor::extract(&data);
            let et_raw = engine_event_to_markov_cat(event.event_type);
            let ml_result = ml::ensemble_classify(event.pid, et_raw, &fv);
            let submit_res = engine::submit_event(&event, tick);

            // FIX-08: Honor escalation to Kill (SYS_KILL) or Quarantine (Zero-Trust).
            if hook_result.kill_recommended {
                apply_kill_containment(event.pid, tick);
            } else if hook_result.level >= engine::ThreatLevel::Critical
                || ml_result.classification == ml::Classification::Malicious
                || submit_res.contained
            {
                apply_containment(event.pid, tick);
            }
        }

        if count < SHIELD_FEED_BATCH {
            break;
        }
    }
}

