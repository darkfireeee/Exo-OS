use super::*;
use core::sync::atomic::Ordering;
use exo_shield::{behavioral, engine, forensics, hooks, ipc_gate, ml, network, sandbox};
use exo_syscall_abi as syscall;

/// Returns `true` for infrastructure PIDs that must never be quarantined or killed:
/// kernel (`0`), `init_server` (`1`), `ipc_router` (nominal PID `2` or respawned
/// `SVC_IPC_BROKER`), and `exo_shield` itself.
#[inline]
pub fn is_protected_pid(pid: u32) -> bool {
    let self_pid = runtime_pid();
    pid <= 2
        || (self_pid != 0 && pid == self_pid)
        || syscall::peer_service_class(pid) == syscall::SVC_IPC_BROKER
}

#[derive(Clone, Copy)]
pub struct HookPipelineResult {
    pub blocked: bool,
    pub kill_recommended: bool,
    pub level: engine::ThreatLevel,
    pub category: engine::ThreatCategory,
    pub timeline_type: forensics::TimelineEventType,
    pub detail1: u32,
    pub detail2: u32,
    pub alert_desc: &'static [u8],
}

impl HookPipelineResult {
    pub const fn pass() -> Self {
        Self {
            blocked: false,
            kill_recommended: false,
            level: engine::ThreatLevel::Low,
            category: engine::ThreatCategory::None,
            timeline_type: forensics::TimelineEventType::ThreatDetected,
            detail1: 0,
            detail2: 0,
            alert_desc: b"",
        }
    }

    pub fn raise(
        &mut self,
        level: engine::ThreatLevel,
        category: engine::ThreatCategory,
        timeline_type: forensics::TimelineEventType,
        detail1: u32,
        detail2: u32,
        desc: &'static [u8],
    ) {
        if level >= self.level {
            self.level = level;
            self.category = category;
            self.timeline_type = timeline_type;
            self.detail1 = detail1;
            self.detail2 = detail2;
            self.alert_desc = desc;
        }
    }
}

pub fn trim_payload_tail(payload: &[u8], offset: usize) -> &[u8] {
    if offset >= payload.len() {
        return &[];
    }
    let tail = &payload[offset..];
    let mut len = tail.len();
    while len > 0 && tail[len - 1] == 0 {
        len -= 1;
    }
    &tail[..len]
}

pub fn u64_to_i32_saturating(value: u64) -> i32 {
    if value > i32::MAX as u64 {
        i32::MAX
    } else {
        value as i32
    }
}

pub fn threat_level_from_hook(threat: u8) -> engine::ThreatLevel {
    match threat {
        3 => engine::ThreatLevel::Critical,
        2 => engine::ThreatLevel::High,
        1 => engine::ThreatLevel::Medium,
        _ => engine::ThreatLevel::Low,
    }
}

pub fn decode_network_tuple(event: &engine::MonitoredEvent) -> (u32, u32, u16, u16, u8, u32) {
    let src_ip = (event.arg0 >> 32) as u32;
    let dst_ip = event.arg0 as u32;
    let src_port = (event.arg1 >> 48) as u16;
    let dst_port = (event.arg1 >> 32) as u16;
    let protocol = ((event.opcode & 0xFF) as u8).max(1);
    let byte_count = event.arg1 as u32;
    (src_ip, dst_ip, src_port, dst_port, protocol, byte_count)
}

pub fn behaviour_data_for_event(
    event: &engine::MonitoredEvent,
    hook_result: &HookPipelineResult,
) -> ml::features::ProcessBehaviourData {
    let mut data = ml::features::ProcessBehaviourData::zero();
    let severity = event.severity.as_u8() as i32;
    let profile = behavioral::profiler::get_profile(event.pid);
    let risk = engine::get_risk_profile(event.pid);

    if let Some(ref p) = profile {
        let mut diverse = 0i32;
        for &freq in p.syscall_frequency.iter() {
            if freq > 0 {
                diverse += 1;
            }
        }
        data.syscall_rate = u64_to_i32_saturating(p.total_syscalls.min(99));
        data.syscall_diversity = diverse.min(99);

        let mut net_conns = 0u64;
        let mut net_bytes = 0u64;
        for ne in p.network_activity.iter() {
            if ne.active {
                net_conns = net_conns.saturating_add(ne.connection_count as u64);
                net_bytes = net_bytes.saturating_add(ne.bytes_sent);
            }
        }
        data.net_connect_rate = u64_to_i32_saturating(net_conns.min(99));
        data.net_bytes_sent = u64_to_i32_saturating((net_bytes / 1024).min(99));

        let mut ipc_msgs = 0u64;
        for node in p.ipc_nodes.iter() {
            if node.valid {
                ipc_msgs = ipc_msgs.saturating_add(node.msg_sent as u64);
            }
        }
        data.ipc_msg_rate = u64_to_i32_saturating(ipc_msgs.min(99));
        data.mem_usage = (p.memory_region_count as i32).saturating_mul(10).min(99);
        data.anomaly_running_avg = (p.suspicion_score() / 2).min(99) as i32;
    }

    if let Some(ref rp) = risk {
        data.denied_syscall_count = (rp.anomaly_count.min(99)) as i32;
        data.anomaly_running_avg = data
            .anomaly_running_avg
            .max((rp.peak_score / 10).min(99) as i32);
    }

    match event.event_type {
        engine::EventType::Syscall => {
            data.syscall_rate = data.syscall_rate.max(1);
            if hooks::detect_dangerous_syscall(event.opcode).is_some() {
                data.priv_escalation_attempts = data
                    .priv_escalation_attempts
                    .saturating_add((severity + 1) * 15)
                    .min(99);
            }
        }
        engine::EventType::Network => {
            let (src_ip, _dst_ip, _src_port, dst_port, _proto, byte_count) =
                decode_network_tuple(event);
            data.net_connect_rate = data.net_connect_rate.max(1);
            data.net_bytes_sent = data
                .net_bytes_sent
                .max(u64_to_i32_saturating((byte_count as u64 / 1024).min(99)));
            if let Some(scan_count) = hooks::detect_port_scan(src_ip) {
                data.port_scan_score = (scan_count.min(99)) as i32;
            }
            if dst_port == 53 {
                data.dns_query_rate = data.dns_query_rate.saturating_add(10).min(99);
            }
        }
        engine::EventType::Memory => {
            data.mem_usage = data
                .mem_usage
                .max(u64_to_i32_saturating((event.arg0 / 4096).max(1).min(99)));
            if hook_result.timeline_type == forensics::TimelineEventType::BufferOverflow
                || hook_result.timeline_type == forensics::TimelineEventType::UseAfterFree
            {
                data.suspicious_path_access = data.suspicious_path_access.saturating_add(50).min(99);
            }
        }
        engine::EventType::Process => {
            data.exec_rate = data.exec_rate.saturating_add(1 + severity * 5).min(99);
            if hook_result.timeline_type == forensics::TimelineEventType::ExecChainAnomaly {
                data.child_fork_rate = data.child_fork_rate.saturating_add(30).min(99);
            }
        }
        engine::EventType::Ipc | engine::EventType::Capability => {
            data.ipc_msg_rate = data.ipc_msg_rate.saturating_add(1 + severity).min(99);
            data.priv_escalation_attempts =
                data.priv_escalation_attempts.saturating_add(severity * 15).min(99);
        }
        _ => {
            data.anomaly_running_avg =
                data.anomaly_running_avg.saturating_add(severity * 10).min(99);
        }
    }

    if hook_result.blocked {
        data.denied_syscall_count = data.denied_syscall_count.saturating_add(10).min(99);
    }
    data.anomaly_running_avg = data
        .anomaly_running_avg
        .saturating_add((hook_result.level.as_u8() as i32) * 20)
        .min(100);
    data
}

/// Maps an engine::EventType to the behavioral Markov category (0..8).
/// Mapping: behavioral::sequence::EventType (Syscall=0, MemAccess=1, …)
pub fn engine_event_to_markov_cat(et: engine::EventType) -> u8 {
    match et {
        engine::EventType::Syscall    => 0, // behavioral::Syscall
        engine::EventType::Memory     => 1, // behavioral::MemAccess
        engine::EventType::Network    => 2, // behavioral::NetConnect
        engine::EventType::Ipc        => 3, // behavioral::IpcCall
        engine::EventType::Capability => 5, // behavioral::PrivChange
        engine::EventType::Process    => 6, // behavioral::ProcessCreate
        _                             => 8, // behavioral::Custom
    }
}

/// Classifies an event via the persistent ML ensemble (MLP+IF+Markov).
/// Replaces the previous version that recreated a blank model on every call.
pub fn classify_event_ml(
    event: &engine::MonitoredEvent,
    hook_result: &HookPipelineResult,
) -> ml::Classification {
    let data = behaviour_data_for_event(event, hook_result);
    let fv = ml::FeatureExtractor::extract(&data);
    let et_raw = engine_event_to_markov_cat(event.event_type);
    ml::ensemble_classify(event.pid, et_raw, &fv).classification
}

/// Orders to the kernel (`sys_exo_shield_drain`).
const CONTAIN: u32 = 1;
const RELEASE: u32 = 2;
const FOLLOW: u32 = 3;

#[cfg(target_os = "none")]
fn notify_kernel_containment(cmd: u32, pid: u32) -> bool {
    if is_protected_pid(pid) {
        return false;
    }
    let arg = ((cmd as u64) << 32) | (pid as u64);
    // SAFETY: SYS_EXO_SHIELD_DRAIN with buffer=0, cap=0 dispatches a scalar containment command.
    let rc = unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, 0, 0, arg) };
    rc >= 0
}

#[cfg(not(target_os = "none"))]
fn notify_kernel_containment(_cmd: u32, _pid: u32) -> bool {
    false
}

pub fn apply_containment(pid: u32, tick: u64) -> bool {
    if is_protected_pid(pid) {
        return false;
    }
    let engine_ok = engine::mark_process_contained(pid, tick);
    let sandbox_ok = sandbox::quarantine_pid(pid);
    let firewall_ok = network::block_pid(pid);
    let kernel_ok = notify_kernel_containment(CONTAIN, pid);
    if engine_ok || sandbox_ok || firewall_ok || kernel_ok {
        forensics::record_timeline_event(
            forensics::TimelineEventType::ThreatDetected,
            pid,
            0,
            engine::ContainmentAction::Quarantine as u32,
            0,
        );
    }
    engine_ok || sandbox_ok || firewall_ok || kernel_ok
}

/// FIX-08: Executes `ContainmentAction::Kill` — applies containment AND terminates
/// the offending unprivileged process with `SYS_KILL(pid, SIGKILL)`.
/// Protects kernel (`0`), init (`1`), ipc_router (`2`), and exo_shield itself.
pub fn apply_kill_containment(pid: u32, tick: u64) -> bool {
    if is_protected_pid(pid) {
        return false;
    }
    let contained = apply_containment(pid, tick);
    #[cfg(target_os = "none")]
    let killed = {
        const SIGKILL: u64 = 9;
        // SAFETY: `pid` is verified non-protected (> 2 and != self); SYS_KILL takes scalar arguments.
        let rc = unsafe { syscall::syscall2(syscall::SYS_KILL, pid as u64, SIGKILL) };
        rc >= 0
    };
    #[cfg(not(target_os = "none"))]
    let killed = true;

    if killed {
        CONTAINMENT_KILLS.fetch_add(1, Ordering::Relaxed);
        forensics::record_timeline_event(
            forensics::TimelineEventType::ThreatDetected,
            pid,
            0,
            engine::ContainmentAction::Kill as u32,
            9,
        );
    }
    contained || killed
}

/// Forgets everything about a process that has ended: its number will be given to another one, that has done nothing.
/// What counts events in a short window is left alone.
pub fn forget_process(pid: u32) {
    if is_protected_pid(pid) {
        return;
    }
    engine::reset_violation_escalation(pid);
    engine::forget_process(pid);
    network::unblock_pid(pid);
    behavioral::heuristic::remove_process_score(pid);
    behavioral::profiler::remove_profile(pid);
    ml::markov_clear_pid(pid);
    if sandbox::release_quarantine(pid) {
        // The kernel has forgotten as well, unless an event seen too late has confined the new process.
        notify_kernel_containment(RELEASE, pid);
    }
}

/// Asks the kernel to tell when this process ends, for one that it has not reported itself.
pub fn follow_process(pid: u32) {
    notify_kernel_containment(FOLLOW, pid);
}

pub fn release_containment(pid: u32) -> bool {
    engine::reset_violation_escalation(pid);
    let engine_ok = engine::release_process(pid);
    let sandbox_ok = sandbox::release_quarantine(pid);
    let firewall_ok = network::unblock_pid(pid);
    let kernel_ok = notify_kernel_containment(RELEASE, pid);
    if engine_ok || sandbox_ok || firewall_ok || kernel_ok {
        forensics::record_timeline_event(
            forensics::TimelineEventType::PolicyChange,
            pid,
            0,
            engine::ContainmentAction::None as u32,
            0,
        );
    }
    engine_ok || sandbox_ok || firewall_ok || kernel_ok
}

pub fn process_security_hooks(event: &engine::MonitoredEvent, payload: &[u8]) -> HookPipelineResult {
    let mut result = HookPipelineResult::pass();

    // FIX-24: Feed live behavioral process profiler on every security event.
    if event.pid > 0 {
        match event.event_type {
            engine::EventType::Syscall => {
                behavioral::profiler::record_syscall(event.pid, event.opcode as u64);
            }
            engine::EventType::Memory => {
                // Wire convention: arg0 = size, arg1 = addr (matches lines 380-381).
                let size = event.arg0;
                let addr = event.arg1;
                behavioral::profiler::record_memory_access(
                    event.pid,
                    addr,
                    size,
                    (event.opcode & 0x3) as u8,
                    ((event.opcode >> 8) & 0x7) as u8,
                );
            }
            engine::EventType::Network => {
                let (_src_ip, dst_ip, src_port, dst_port, protocol, byte_count) =
                    decode_network_tuple(event);
                behavioral::profiler::record_network_activity(
                    event.pid,
                    dst_ip.to_be_bytes(),
                    dst_port,
                    src_port,
                    protocol,
                    byte_count as u64,
                    0,
                );
            }
            engine::EventType::Ipc => {
                behavioral::profiler::record_ipc_call(
                    event.pid,
                    event.arg0 as u32,
                    (event.opcode & 0xFF) as u8,
                    event.arg1,
                );
            }
            _ => {}
        }
    }

    match event.event_type {
        engine::EventType::Process => {
            let ppid = event.arg0 as u32;
            let uid = event.arg1 as u32;
            let flags = ((event.arg1 >> 32) & 0xFF) as u8;
            // Cap path slice strictly before the capability token tail [172..192].
            let path_payload = &payload[..payload.len().min(ipc_gate::EXO_SHIELD_CAP_TOKEN_OFFSET)];
            let path = trim_payload_tail(path_payload, 29);
            let action = hooks::pre_exec_validate(event.pid, ppid, path, uid, flags);
            hooks::post_exec_monitor(event.pid, ppid, path, uid, flags, action);
            forensics::record_timeline_event(
                forensics::TimelineEventType::Exec,
                event.pid,
                ppid,
                event.opcode,
                action as u32,
            );
            match action {
                hooks::ExecAction::Kill => {
                    result.blocked = true;
                    result.kill_recommended = true;
                    result.raise(
                        engine::ThreatLevel::Critical,
                        engine::ThreatCategory::PolicyViol,
                        forensics::TimelineEventType::ExecChainAnomaly,
                        event.opcode,
                        action as u32,
                        b"exec_kill_policy",
                    );
                }
                hooks::ExecAction::Deny => {
                    result.blocked = true;
                    result.raise(
                        engine::ThreatLevel::High,
                        engine::ThreatCategory::PolicyViol,
                        forensics::TimelineEventType::ExecChainAnomaly,
                        event.opcode,
                        action as u32,
                        b"exec_denied_policy",
                    );
                }
                hooks::ExecAction::Monitor => {
                    result.raise(
                        engine::ThreatLevel::Medium,
                        engine::ThreatCategory::Anomaly,
                        forensics::TimelineEventType::ExecChainAnomaly,
                        event.opcode,
                        action as u32,
                        b"exec_monitor_policy",
                    );
                }
                hooks::ExecAction::Allow => {}
            }
        }
        engine::EventType::Network => {
            let (src_ip, dst_ip, src_port, dst_port, protocol, byte_count) =
                decode_network_tuple(event);
            let pid_blocked = network::is_pid_blocked(event.pid);
            let hook_blocked =
                hooks::pre_connect_check(event.pid, src_ip, dst_ip, src_port, dst_port, protocol);
            if !pid_blocked && !hook_blocked {
                hooks::post_connect_monitor(
                    event.pid, src_ip, dst_ip, src_port, dst_port, protocol, byte_count,
                );
            }
            forensics::record_timeline_event(
                forensics::TimelineEventType::NetConnect,
                event.pid,
                0,
                dst_port as u32,
                byte_count,
            );
            if pid_blocked || hook_blocked {
                result.blocked = true;
                result.raise(
                    engine::ThreatLevel::High,
                    engine::ThreatCategory::PolicyViol,
                    forensics::TimelineEventType::SandboxViolation,
                    dst_port as u32,
                    byte_count,
                    b"net_blocked_policy",
                );
            }
            if let Some(count) = hooks::detect_port_scan(src_ip) {
                result.raise(
                    engine::ThreatLevel::High,
                    engine::ThreatCategory::Intrusion,
                    forensics::TimelineEventType::PortScan,
                    src_ip,
                    count,
                    b"port_scan_detected",
                );
            }
            if let Some(total) = hooks::detect_exfiltration(event.pid) {
                result.raise(
                    engine::ThreatLevel::Critical,
                    engine::ThreatCategory::DataExfil,
                    forensics::TimelineEventType::Exfiltration,
                    total as u32,
                    (total >> 32) as u32,
                    b"exfiltration_detected",
                );
            }
        }
        engine::EventType::Memory => {
            let size = event.arg0;
            let addr = event.arg1;
            let flags = (event.opcode & 0xFF) as u8;
            if hooks::pre_alloc_check(event.pid, size, flags) {
                result.blocked = true;
                result.raise(
                    engine::ThreatLevel::High,
                    engine::ThreatCategory::ResourceAbuse,
                    forensics::TimelineEventType::MemAnomaly,
                    size as u32,
                    (size >> 32) as u32,
                    b"memory_rate_blocked",
                );
            } else {
                hooks::post_alloc_monitor(event.pid, addr, size, flags);
            }
            if matches!(hooks::detect_buffer_overflow(event.pid, addr), Some(true)) {
                result.raise(
                    engine::ThreatLevel::High,
                    engine::ThreatCategory::Intrusion,
                    forensics::TimelineEventType::BufferOverflow,
                    addr as u32,
                    (addr >> 32) as u32,
                    b"buffer_overflow",
                );
            }
            if hooks::detect_use_after_free(event.pid, addr).is_some() {
                result.raise(
                    engine::ThreatLevel::High,
                    engine::ThreatCategory::Intrusion,
                    forensics::TimelineEventType::UseAfterFree,
                    addr as u32,
                    (addr >> 32) as u32,
                    b"use_after_free",
                );
            }
            // FIX-05/FIX-08: Repeated High/Critical kernel memory violations (e.g. W^X / mmap PROT_EXEC)
            // escalate to Quarantine / Kill.
            if event.severity >= engine::ThreatLevel::High {
                let (burst, action) = engine::record_violation_escalation(event.pid, event.severity);
                match action {
                    engine::ContainmentAction::Kill => {
                        result.blocked = true;
                        result.kill_recommended = true;
                        result.raise(
                            engine::ThreatLevel::Critical,
                            engine::ThreatCategory::PolicyViol,
                            forensics::TimelineEventType::MemAnomaly,
                            event.opcode,
                            burst,
                            b"memory_violation_kill",
                        );
                    }
                    engine::ContainmentAction::Quarantine => {
                        result.blocked = true;
                        result.raise(
                            engine::ThreatLevel::Critical,
                            engine::ThreatCategory::PolicyViol,
                            forensics::TimelineEventType::MemAnomaly,
                            event.opcode,
                            burst,
                            b"memory_violation_quarantine",
                        );
                    }
                    _ => {
                        result.raise(
                            engine::ThreatLevel::High,
                            engine::ThreatCategory::PolicyViol,
                            forensics::TimelineEventType::MemAnomaly,
                            event.opcode,
                            burst,
                            b"memory_violation",
                        );
                    }
                }
            }
        }
        engine::EventType::Syscall => {
            let args = [event.arg0, event.arg1, 0];
            let syscall_nr = event.opcode;
            let sandbox_denied = match u16::try_from(syscall_nr) {
                Ok(nr) if (nr as usize) < sandbox::syscall_filter::MAX_SYSCALLS => {
                    !sandbox::quarantine_allows_syscall(event.pid, nr)
                }
                _ => sandbox::is_pid_quarantined(event.pid),
            };
            if sandbox_denied || hooks::pre_syscall_check(event.pid, syscall_nr, args) {
                result.blocked = true;
                result.raise(
                    engine::ThreatLevel::High,
                    engine::ThreatCategory::PolicyViol,
                    forensics::TimelineEventType::SyscallAnomaly,
                    syscall_nr,
                    0,
                    b"syscall_blocked_policy",
                );
            }
            hooks::post_syscall_monitor(event.pid, syscall_nr, args, 0);
            if let Some(desc) = hooks::detect_dangerous_syscall(syscall_nr) {
                let level = threat_level_from_hook((desc & 0xFF) as u8);
                result.raise(
                    level,
                    engine::ThreatCategory::PrivilegeEsc,
                    forensics::TimelineEventType::SyscallAnomaly,
                    syscall_nr,
                    desc,
                    b"dangerous_syscall",
                );
            }
            if let Some((pattern, threat)) = hooks::analyze_syscall_sequence(event.pid) {
                result.raise(
                    threat_level_from_hook(threat),
                    engine::ThreatCategory::Intrusion,
                    forensics::TimelineEventType::SyscallAnomaly,
                    syscall_nr,
                    pattern as u32,
                    b"syscall_sequence_match",
                );
            }
        }
        engine::EventType::Ipc => {
            forensics::record_timeline_event(
                forensics::TimelineEventType::IpcViolation,
                event.pid,
                event.arg0 as u32,
                event.opcode,
                event.severity.as_u8() as u32,
            );
            // FIX-08: Escalate repeated IPC violations (e.g. ExoCordon denials)
            // from High -> Quarantine -> Kill instead of passively logging.
            if event.severity >= engine::ThreatLevel::Medium {
                let (burst, action) = engine::record_violation_escalation(event.pid, event.severity);
                match action {
                    engine::ContainmentAction::Kill => {
                        result.blocked = true;
                        result.kill_recommended = true;
                        result.raise(
                            engine::ThreatLevel::Critical,
                            engine::ThreatCategory::SandboxEscape,
                            forensics::TimelineEventType::IpcViolation,
                            event.opcode,
                            burst,
                            b"ipc_violation_kill",
                        );
                    }
                    engine::ContainmentAction::Quarantine => {
                        result.blocked = true;
                        result.raise(
                            engine::ThreatLevel::Critical,
                            engine::ThreatCategory::PolicyViol,
                            forensics::TimelineEventType::IpcViolation,
                            event.opcode,
                            burst,
                            b"ipc_violation_quarantine",
                        );
                    }
                    _ => {
                        result.raise(
                            event.severity,
                            engine::ThreatCategory::PolicyViol,
                            forensics::TimelineEventType::IpcViolation,
                            event.opcode,
                            burst,
                            b"ipc_violation",
                        );
                    }
                }
            }
        }
        engine::EventType::Filesystem => {
            forensics::record_timeline_event(
                forensics::TimelineEventType::SandboxViolation,
                event.pid,
                event.arg0 as u32,
                event.opcode,
                event.severity.as_u8() as u32,
            );
            if sandbox::is_pid_quarantined(event.pid) || event.severity >= engine::ThreatLevel::High
            {
                let (burst, action) = engine::record_violation_escalation(event.pid, event.severity);
                result.blocked = true;
                if action == engine::ContainmentAction::Kill {
                    result.kill_recommended = true;
                }
                let lvl = if matches!(
                    action,
                    engine::ContainmentAction::Quarantine | engine::ContainmentAction::Kill
                ) {
                    engine::ThreatLevel::Critical
                } else {
                    engine::ThreatLevel::High
                };
                result.raise(
                    lvl,
                    engine::ThreatCategory::PolicyViol,
                    forensics::TimelineEventType::SandboxViolation,
                    event.opcode,
                    burst,
                    b"fs_violation",
                );
            }
        }
        engine::EventType::Signal => {
            let sig = event.opcode;
            let target = event.arg0 as u32;
            forensics::record_timeline_event(
                forensics::TimelineEventType::SyscallAnomaly,
                event.pid,
                target,
                sig,
                event.severity.as_u8() as u32,
            );
            if event.severity >= engine::ThreatLevel::High || (sig == 9 && target != event.pid) {
                let (burst, action) = engine::record_violation_escalation(
                    event.pid,
                    event.severity.max(engine::ThreatLevel::High),
                );
                if action == engine::ContainmentAction::Kill {
                    result.kill_recommended = true;
                }
                result.blocked = true;
                result.raise(
                    if burst >= 3 {
                        engine::ThreatLevel::Critical
                    } else {
                        engine::ThreatLevel::High
                    },
                    engine::ThreatCategory::PolicyViol,
                    forensics::TimelineEventType::SyscallAnomaly,
                    sig,
                    target,
                    b"signal_violation",
                );
            }
        }
        engine::EventType::Capability => {
            forensics::record_timeline_event(
                forensics::TimelineEventType::ThreatDetected,
                event.pid,
                event.arg1 as u32,
                event.opcode,
                event.severity.as_u8() as u32,
            );
            if event.severity >= engine::ThreatLevel::High {
                let (burst, action) = engine::record_violation_escalation(event.pid, event.severity);
                result.blocked = true;
                if action == engine::ContainmentAction::Kill {
                    result.kill_recommended = true;
                }
                result.raise(
                    if matches!(
                        action,
                        engine::ContainmentAction::Quarantine | engine::ContainmentAction::Kill
                    ) {
                        engine::ThreatLevel::Critical
                    } else {
                        engine::ThreatLevel::High
                    },
                    engine::ThreatCategory::PrivilegeEsc,
                    forensics::TimelineEventType::ThreatDetected,
                    event.opcode,
                    burst,
                    b"capability_violation",
                );
            }
        }
        _ => {}
    }

    if result.category != engine::ThreatCategory::None {
        forensics::record_timeline_event(
            result.timeline_type,
            event.pid,
            0,
            result.detail1,
            result.detail2,
        );
        match result.level {
            engine::ThreatLevel::High => emit_audio_alert_high(),
            engine::ThreatLevel::Critical => emit_audio_alert_critical(),
            _ => {}
        }
    }

    result
}

fn emit_audio_alert_high() {
    let req = syscall::AudioRequest {
        sender_pid: 0,
        msg_type: syscall::AUDIO_MSG_BEEP,
        reply_endpoint: 0,
        a: 300, // 300 Hz
        b: 150, // 150 ms
        _reserved: [0; 16],
    };
    // Non-blocking send (timeout_ms == 0 -> IPC_FLAG_TIMEOUT nowait) so an
    // absent or saturated audio_server can never block threat containment.
    let flags = syscall::ipc_send_timeout_flags(0);
    // SAFETY: `req` is a valid stack-allocated `#[repr(C)]` `AudioRequest`.
    unsafe {
        let _ = syscall::syscall6(
            syscall::SYS_IPC_SEND,
            syscall::AUDIO_SERVER_ENDPOINT,
            &req as *const syscall::AudioRequest as u64,
            core::mem::size_of::<syscall::AudioRequest>() as u64,
            flags,
            0,
            0,
        );
    }
}

fn emit_audio_alert_critical() {
    let req = syscall::AudioRequest {
        sender_pid: 0,
        msg_type: syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND,
        reply_endpoint: 0,
        a: syscall::AUDIO_SOUND_SECURITY_ALERT,
        b: 0,
        _reserved: [0; 16],
    };
    let flags = syscall::ipc_send_timeout_flags(0);
    // SAFETY: `req` is a valid stack-allocated `#[repr(C)]` `AudioRequest`.
    unsafe {
        let _ = syscall::syscall6(
            syscall::SYS_IPC_SEND,
            syscall::AUDIO_SERVER_ENDPOINT,
            &req as *const syscall::AudioRequest as u64,
            core::mem::size_of::<syscall::AudioRequest>() as u64,
            flags,
            0,
            0,
        );
    }
}

