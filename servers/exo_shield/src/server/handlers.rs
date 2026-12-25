use super::*;
use core::sync::atomic::Ordering;
use exo_shield::{
    engine, forensics,
    ipc_gate::{self, AuditEntry},
    ml, sandbox, signatures,
};
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;

// ── Message Handlers ────────────────────────────────────────────────────────

/// Handle SCAN_REQUEST (msg_type 0).
///
/// Payload layout:
///   [0..4]   target_pid (LE)
///   [4]      scan_type  (0=full, 1=quick, 2=memory, 3=behavioral)
///   [5]      priority   (0=low, 1=normal, 2=high, 3=critical)
///   [6..10]  scan_data_len (LE, max 100)
///   [10..]   scan_data (raw bytes to scan)
///
/// Reply:
///   data[0..4]  = scan_request_id (LE)
///   data[4..8]  = composite_score (LE)
///   data[8]     = max_severity
///   data[9]     = matched (0/1)
///   data[10..14] = match_count (LE)
pub fn handle_scan_request(req: &ShieldRequest, payload: &[u8]) -> ShieldReply {
    if payload.len() < 10 {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }
    let target_pid = read_u32_le(payload, 0);
    let scan_type = payload[4];
    let priority = payload[5];
    let data_len = read_u32_le(payload, 6) as usize;
    let max_inline_end = if target_pid == req.sender_pid {
        payload.len()
    } else {
        payload.len().min(ipc_gate::EXO_SHIELD_CAP_TOKEN_OFFSET)
    };
    let Some(data_end) = 10usize.checked_add(data_len) else {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    };
    if data_end > max_inline_end {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }
    let scan_data = &payload[10..data_end];
    let tick = current_tick();

    if target_pid == 0 {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }

    // Execute the scan directly against provided data — or, for `scan_type == 2` (memory)
    // with `data_len == 0` on bare-metal, pull up to 4 KiB from `target_pid` via
    // read-only `SYS_EXO_MEM_COPY_FROM_PID` (FIX-24).
    let profile = engine::active_scan_profile();
    let heuristic_level = profile.map(|p| p.heuristic_level).unwrap_or(1);

    let mut remote_buf = [0u8; 4096];
    let effective_data: &[u8] = if scan_type == 2 && data_len == 0 {
        #[cfg(target_os = "none")]
        {
            if payload.len() >= 22 {
                let remote_addr = read_u64_le(payload, 10);
                let remote_len = (read_u32_le(payload, 18) as usize).min(remote_buf.len());
                if remote_addr != 0 && remote_len > 0 {
                    // SAFETY: `remote_buf` is a valid stack buffer of size >= `remote_len`.
                    let rc = unsafe {
                        syscall::syscall5(
                            syscall::SYS_EXO_MEM_COPY_FROM_PID,
                            target_pid as u64,
                            remote_addr,
                            remote_buf.as_mut_ptr() as u64,
                            remote_len as u64,
                            0,
                        )
                    };
                    if rc > 0 {
                        &remote_buf[..(rc as usize).min(remote_len)]
                    } else {
                        scan_data
                    }
                } else {
                    scan_data
                }
            } else {
                scan_data
            }
        }
        #[cfg(not(target_os = "none"))]
        {
            let _ = &mut remote_buf;
            scan_data
        }
    } else {
        scan_data
    };

    let mut result =
        engine::execute_scan(target_pid, effective_data, scan_type, heuristic_level, tick);
    // Also evaluate the YARA-like rule engine so dynamically installed rules
    // (mirrored via POLICY_UPDATE subcommand 5) are actively enforced on scan data.
    if !effective_data.is_empty() {
        let yara_eval = signatures::yara::evaluate_all(effective_data);
        if yara_eval.rules_matched > 0 {
            let yara_score = ((yara_eval.threat_score as u32).saturating_mul(10)).min(1000);
            result.matched = true;
            result.match_count = result.match_count.saturating_add(yara_eval.rules_matched as u32);
            if yara_score > result.composite {
                result.composite = yara_score;
            }
            let yara_level = engine::score_to_level(yara_score);
            if yara_level > result.max_severity {
                result.max_severity = yara_level;
            }
        }
    }
    engine::stat_scan_executed(result.matched);

    // Also queue for periodic tracking
    let queued_scan_id: u32 =
        if let Some(scan_id) = engine::queue_scan(target_pid, scan_type, priority, tick) {
            engine::stat_scan_queued();
            scan_id
        } else {
            0
        };

    // Build reply
    let mut reply = ShieldReply::new(SHIELD_OK);
    reply.data[0..4].copy_from_slice(&queued_scan_id.to_le_bytes());
    reply.data[4..8].copy_from_slice(&result.composite.to_le_bytes());
    reply.data[8] = result.max_severity.as_u8();
    reply.data[9] = if result.matched { 1 } else { 0 };
    reply.data[10..14].copy_from_slice(&result.match_count.to_le_bytes());

    // Store the result
    let _ = engine::store_scan_result(&result);

    reply
}

/// Handle EVENT_REPORT (msg_type 1).
///
/// Payload layout:
///   [0..4]   target_pid (LE)
///   [4]      event_type (EventType as u8)
///   [8..12]  opcode (LE)
///   [12..20] arg0 (LE)
///   [20..28] arg1 (LE)
///   [28]     severity (ThreatLevel as u8)
///
/// Reply:
///   data[0..4]  = alert_id (LE, 0 if none)
///   data[4]     = action taken (FilterAction as u8)
///   data[5]     = rate_exceeded (0/1)
///   data[6]     = contained (0/1)
pub fn handle_event_report(_req: &ShieldRequest, payload: &[u8]) -> ShieldReply {
    if payload.len() < 29 {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }
    let target_pid = read_u32_le(payload, 0);
    let event_type = engine::EventType::from_u8(payload[4]);
    let opcode = read_u32_le(payload, 8);
    let arg0 = read_u64_le(payload, 12);
    let arg1 = read_u64_le(payload, 20);
    let severity = engine::ThreatLevel::from_u8(payload[28]);
    let tick = current_tick();

    if target_pid == 0 {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }

    let event = engine::MonitoredEvent {
        pid: target_pid,
        event_type,
        opcode,
        arg0,
        arg1,
        timestamp: tick,
        severity,
    };

    follow_process(target_pid);
    let hook_result = process_security_hooks(&event, payload);
    let result = engine::submit_event(&event, tick);
    let ml_classification = classify_event_ml(&event, &hook_result);
    let mut alert_id = result.alert_id;
    let mut action = result.action;
    let mut contained = result.contained;

    if hook_result.blocked {
        action = engine::FilterAction::Block;
        if alert_id == 0 {
            alert_id = engine::generate_manual_alert(
                target_pid,
                hook_result.level,
                hook_result.category,
                2,
                hook_result.alert_desc,
                tick,
            )
            .unwrap_or(0);
        }
    }

    if matches!(
        ml_classification,
        ml::Classification::Malicious | ml::Classification::Suspicious
    ) && alert_id == 0
    {
        let (level, desc) = if ml_classification == ml::Classification::Malicious {
            (engine::ThreatLevel::High, b"ml_malicious_event" as &[u8])
        } else {
            (engine::ThreatLevel::Medium, b"ml_suspicious_event" as &[u8])
        };
        alert_id = engine::generate_manual_alert(
            target_pid,
            level,
            engine::ThreatCategory::Anomaly,
            3,
            desc,
            tick,
        )
        .unwrap_or(0);
    }

    if hook_result.kill_recommended {
        contained = apply_kill_containment(target_pid, tick) || contained;
    } else if hook_result.level >= engine::ThreatLevel::Critical
        || ml_classification == ml::Classification::Malicious
    {
        contained = apply_containment(target_pid, tick) || contained;
    }

    let mut reply = ShieldReply::new(SHIELD_OK);
    reply.data[0..4].copy_from_slice(&alert_id.to_le_bytes());
    reply.data[4] = action as u8;
    reply.data[5] = if result.rate_exceeded { 1 } else { 0 };
    reply.data[6] = if contained { 1 } else { 0 };

    reply
}

/// Handle QUARANTINE_CMD (msg_type 2).
///
/// Payload layout:
///   [0]      command (0=contain, 1=release, 2=query status)
///   [1..5]   target_pid (LE)
///
/// Reply for contain (0):
///   data[0] = success (0/1)
/// Reply for release (1):
///   data[0] = success (0/1)
/// Reply for query (2):
///   data[0]    = is_contained (0/1)
///   data[1..5] = threat_count (LE)
pub fn handle_quarantine_cmd(_req: &ShieldRequest, payload: &[u8]) -> ShieldReply {
    if payload.len() < 5 {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }
    let cmd = payload[0];
    let target_pid = read_u32_le(payload, 1);
    let tick = current_tick();

    if target_pid == 0 {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }

    match cmd {
        0 => {
            if is_protected_pid(target_pid) {
                return ShieldReply::new(SHIELD_ERR_DENIED);
            }
            // Contain process
            let ok = apply_containment(target_pid, tick);
            if ok {
                engine::stat_containments_inc();
            }
            let mut reply = ShieldReply::new(if ok { SHIELD_OK } else { SHIELD_ERR_NOT_FOUND });
            reply.data[0] = if ok { 1 } else { 0 };
            reply
        }
        1 => {
            // Release process from containment
            let ok = release_containment(target_pid);
            let mut reply = ShieldReply::new(if ok {
                SHIELD_OK
            } else {
                SHIELD_ERR_NOT_CONTAINED
            });
            reply.data[0] = if ok { 1 } else { 0 };
            reply
        }
        2 => {
            // Query containment status
            let profile = engine::get_risk_profile(target_pid);
            let is_contained = profile
                .map(|p| if p.contained { 1u8 } else { 0u8 })
                .unwrap_or(0);
            let is_contained = if is_contained != 0 || sandbox::is_pid_quarantined(target_pid) {
                1u8
            } else {
                0u8
            };
            let threats = engine::active_threat_count();
            let mut reply = ShieldReply::new(SHIELD_OK);
            reply.data[0] = is_contained;
            reply.data[1..5].copy_from_slice(&threats.to_le_bytes());
            reply
        }
        _ => ShieldReply::new(SHIELD_ERR_ARGS),
    }
}

/// Handle THREAT_QUERY (msg_type 3).
///
/// Payload layout:
///   [0]      query_type (0=by_id, 1=by_pid, 2=assess_pid, 3=stats)
///   [1..5]   id_or_pid (LE)
///
/// Reply for by_id (0):
///   data[0..4]   = threat_id (LE)
///   data[4..8]   = pid (LE)
///   data[8]      = level
///   data[9]      = category
///   data[10..14] = score (LE)
///   data[14]     = contained (0/1)
///   data[15]     = resolved (0/1)
/// Reply for by_pid (1):
///   data[0..4]   = count of threats for pid
///   data[4..8]   = first threat id (or 0)
///   data[8..12]  = max score
///   data[12]     = max level
/// Reply for assess_pid (2):
///   data[0..4]   = composite_score (LE)
///   data[4]      = level
///   data[5]      = recommended_action
///   data[6..10]  = active_threats (LE)
///   data[10..14] = history_threats (LE)
/// Reply for stats (3):
///   data[0..8]   = total_assessments (LE)
///   data[8..16]  = total_threats (LE)
///   data[16..24] = containments (LE)
///   data[24..32] = resolved (LE)
///   data[32..36] = critical_alerts (LE)
///   data[36..40] = active_threats (LE)
pub fn handle_threat_query(_req: &ShieldRequest, payload: &[u8]) -> ShieldReply {
    let Some(&query_type) = payload.first() else {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    };
    if matches!(query_type, 0..=2) && payload.len() < 5 {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }
    let id_or_pid = read_u32_le(payload, 1);
    let tick = current_tick();

    match query_type {
        0 => {
            if id_or_pid == 0 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Query by threat ID
            match engine::get_threat(id_or_pid) {
                Some(threat) => {
                    let mut reply = ShieldReply::new(SHIELD_OK);
                    reply.data[0..4].copy_from_slice(&threat.id.to_le_bytes());
                    reply.data[4..8].copy_from_slice(&threat.pid.to_le_bytes());
                    reply.data[8] = threat.level.as_u8();
                    reply.data[9] = threat.category as u8;
                    reply.data[10..14].copy_from_slice(&threat.score.to_le_bytes());
                    reply.data[14] = if threat.contained { 1 } else { 0 };
                    reply.data[15] = if threat.resolved { 1 } else { 0 };
                    reply
                }
                None => ShieldReply::new(SHIELD_ERR_NOT_FOUND),
            }
        }
        1 => {
            if id_or_pid == 0 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Query by PID
            let mut threats = [engine::ThreatRecord::empty(); 16];
            let count = engine::get_threats_by_pid(id_or_pid, &mut threats, 16);
            let mut max_score = 0u32;
            let mut max_level = engine::ThreatLevel::Low;
            let mut first_id = 0u32;

            for i in 0..count {
                if threats[i].score > max_score {
                    max_score = threats[i].score;
                }
                if threats[i].level > max_level {
                    max_level = threats[i].level;
                }
                if first_id == 0 {
                    first_id = threats[i].id;
                }
            }

            let mut reply = ShieldReply::new(SHIELD_OK);
            reply.data[0..4].copy_from_slice(&(count as u32).to_le_bytes());
            reply.data[4..8].copy_from_slice(&first_id.to_le_bytes());
            reply.data[8..12].copy_from_slice(&max_score.to_le_bytes());
            reply.data[12] = max_level.as_u8();
            reply
        }
        2 => {
            if id_or_pid == 0 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Assess PID
            let assessment = engine::assess_pid(id_or_pid, tick);
            engine::stat_assessments_inc();
            let mut reply = ShieldReply::new(SHIELD_OK);
            reply.data[0..4].copy_from_slice(&assessment.composite_score.to_le_bytes());
            reply.data[4] = assessment.level.as_u8();
            reply.data[5] = assessment.recommended_action as u8;
            reply.data[6..10].copy_from_slice(&assessment.active_threats.to_le_bytes());
            reply.data[10..14].copy_from_slice(&assessment.history_threats.to_le_bytes());
            reply
        }
        3 => {
            // Get core stats
            let stats = engine::get_core_stats();
            let mut reply = ShieldReply::new(SHIELD_OK);
            reply.data[0..8].copy_from_slice(&stats.total_assessments.to_le_bytes());
            reply.data[8..16].copy_from_slice(&stats.total_threats.to_le_bytes());
            reply.data[16..24].copy_from_slice(&stats.containments.to_le_bytes());
            reply.data[24..32].copy_from_slice(&stats.resolved.to_le_bytes());
            reply.data[32..36].copy_from_slice(&stats.critical_alerts.to_le_bytes());
            reply.data[36..40].copy_from_slice(&stats.active_threats.to_le_bytes());
            reply
        }
        _ => ShieldReply::new(SHIELD_ERR_ARGS),
    }
}

/// Handle POLICY_UPDATE (msg_type 4).
///
/// Payload layout:
///   [0]      policy_type (0=add_filter, 1=remove_filter, 2=set_rate_limits,
///                         3=register_periodic, 4=unregister_periodic,
///                         5=add_signature, 6=disable_signature,
///                         7=enable_signature, 8=set_scan_profile,
///                         9=monitor_process, 10=unmonitor_process)
///   [1..]    policy-specific data
pub fn handle_policy_update(_req: &ShieldRequest, payload: &[u8]) -> ShieldReply {
    let Some(&policy_type) = payload.first() else {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    };
    let body = &payload[..payload.len().min(ipc_gate::EXO_SHIELD_CAP_TOKEN_OFFSET)];

    match policy_type {
        0 => {
            if body.len() < 12 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Add event filter
            // [1] event_type, [2] min_severity, [3] action, [4..8] pid, [8..12] opcode_mask
            let event_type = engine::EventType::from_u8(body[1]);
            let min_severity = engine::ThreatLevel::from_u8(body[2]);
            let action = engine::FilterAction::from_u8(body[3]);
            let pid = read_u32_le(body, 4);
            let opcode_mask = read_u32_le(body, 8);

            let filter = engine::EventFilter {
                id: 0,
                event_type,
                pid,
                opcode_mask,
                min_severity,
                action,
                enabled: true,
            };

            match engine::add_event_filter(&filter) {
                Some(id) => {
                    let mut reply = ShieldReply::new(SHIELD_OK);
                    reply.data[0..4].copy_from_slice(&id.to_le_bytes());
                    reply
                }
                None => ShieldReply::new(SHIELD_ERR_BUSY),
            }
        }
        1 => {
            if body.len() < 5 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Remove event filter
            // [1..5] filter_id (LE)
            let filter_id = read_u32_le(body, 1);
            if engine::remove_event_filter(filter_id) {
                ShieldReply::new(SHIELD_OK)
            } else {
                ShieldReply::new(SHIELD_ERR_NOT_FOUND)
            }
        }
        2 => {
            if body.len() < 21 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Set rate limits for a process
            // [1..5] pid, [5..9] syscall_limit, [9..13] net_limit,
            // [13..17] fs_limit, [17..21] anomaly_limit
            let pid = read_u32_le(body, 1);
            let sysc_limit = read_u32_le(body, 5);
            let net_limit = read_u32_le(body, 9);
            let fs_limit = read_u32_le(body, 13);
            let anom_limit = read_u32_le(body, 17);

            if engine::set_process_rate_limits(pid, sysc_limit, net_limit, fs_limit, anom_limit) {
                ShieldReply::new(SHIELD_OK)
            } else {
                ShieldReply::new(SHIELD_ERR_NOT_FOUND)
            }
        }
        3 => {
            if body.len() < 15 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Register periodic scan
            // [1..5] pid, [5..13] interval (LE), [13] scan_type, [14] priority
            let pid = read_u32_le(body, 1);
            let interval = read_u64_le(body, 5);
            let scan_type = body[13];
            let priority = body[14];

            if engine::register_periodic_scan(pid, interval, scan_type, priority) {
                ShieldReply::new(SHIELD_OK)
            } else {
                ShieldReply::new(SHIELD_ERR_BUSY)
            }
        }
        4 => {
            if body.len() < 5 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Unregister periodic scan
            // [1..5] pid
            let pid = read_u32_le(body, 1);
            if engine::unregister_periodic_scan(pid) {
                ShieldReply::new(SHIELD_OK)
            } else {
                ShieldReply::new(SHIELD_ERR_NOT_FOUND)
            }
        }
        5 => {
            if body.len() < POLICY_SIGNATURE_NAME_OFFSET {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Add signature
            // [1] sig_type, [2] category, [3] severity, [4..8] base_score (LE)
            // [8..72] pattern (64 bytes), [72] pattern_len,
            // [73] name_len, [74..106] name
            let sig_type = body[1];
            let category = engine::ThreatCategory::from_u8(body[2]);
            let severity = engine::ThreatLevel::from_u8(body[3]);
            let base_score = read_u32_le(body, 4);

            let mut entry = engine::SignatureEntry::empty();
            entry.sig_type = sig_type;
            entry.category = category;
            entry.severity = severity;
            entry.base_score = base_score;

            entry.pattern.copy_from_slice(
                &body[POLICY_SIGNATURE_PATTERN_OFFSET..POLICY_SIGNATURE_PATTERN_LEN_OFFSET],
            );
            entry.pattern_len = body[POLICY_SIGNATURE_PATTERN_LEN_OFFSET]
                .min(engine::SIGNATURE_PATTERN_SIZE as u8);
            entry.name_len = body[POLICY_SIGNATURE_NAME_LEN_OFFSET].min(engine::MAX_SIG_NAME as u8);
            let name_start = POLICY_SIGNATURE_NAME_OFFSET;
            let name_len = (entry.name_len as usize).min(body.len().saturating_sub(name_start));
            entry.name_len = name_len as u8;
            if name_len > 0 {
                entry.name[..name_len].copy_from_slice(&body[name_start..name_start + name_len]);
            }
            entry.enabled = true;

            match engine::add_signature(&entry) {
                Some(id) => {
                    // FIX-24: Mirror added signature into the YARA-like rule engine too.
                    let pat_len =
                        (entry.pattern_len as usize).min(signatures::yara::CONDITION_VALUE_SIZE);
                    if pat_len > 0 {
                        let rule_name =
                            &entry.name[..(entry.name_len as usize).min(entry.name.len())];
                        let mut rule = signatures::yara::Rule::new(
                            if rule_name.is_empty() {
                                b"dyn_sig"
                            } else {
                                rule_name
                            },
                            signatures::yara::RuleAction::Alert,
                            100,
                            entry.severity.as_u8(),
                        );
                        let mut cond = signatures::yara::Condition::empty();
                        cond.cond_type = signatures::yara::ConditionType::Contains;
                        cond.field = signatures::yara::FieldType::RawData;
                        cond.length = pat_len as u8;
                        cond.value[..pat_len].copy_from_slice(&entry.pattern[..pat_len]);
                        cond.enabled = true;
                        rule.conditions[0] = cond;
                        rule.condition_count = 1;
                        let _ = signatures::yara::add_rule(&rule);
                    }
                    let mut reply = ShieldReply::new(SHIELD_OK);
                    reply.data[0..4].copy_from_slice(&id.to_le_bytes());
                    reply
                }
                None => ShieldReply::new(SHIELD_ERR_BUSY),
            }
        }
        6 => {
            if body.len() < 5 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Disable signature
            let sig_id = read_u32_le(body, 1);
            if engine::disable_signature(sig_id) {
                ShieldReply::new(SHIELD_OK)
            } else {
                ShieldReply::new(SHIELD_ERR_NOT_FOUND)
            }
        }
        7 => {
            if body.len() < 5 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Enable signature
            let sig_id = read_u32_le(body, 1);
            if engine::enable_signature(sig_id) {
                ShieldReply::new(SHIELD_OK)
            } else {
                ShieldReply::new(SHIELD_ERR_NOT_FOUND)
            }
        }
        8 => {
            if body.len() < 11 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Set scan profile
            // [1] profile_index, [2] scan_memory, [3] scan_syscalls,
            // [4] scan_network, [5] scan_fs, [6] scan_behavior,
            // [7] max_depth, [8..10] timeout_ticks (LE), [10] heuristic_level
            let idx = body[1] as usize;
            let mut profile = engine::ScanProfile::empty();
            profile.scan_memory = body[2] != 0;
            profile.scan_syscalls = body[3] != 0;
            profile.scan_network = body[4] != 0;
            profile.scan_fs = body[5] != 0;
            profile.scan_behavior = body[6] != 0;
            profile.max_depth = body[7];
            profile.timeout_ticks = body[8] as u16 | ((body[9] as u16) << 8);
            profile.heuristic_level = body[10];
            profile.enabled = true;
            // Copy name from payload if available (bounded before capability tail).
            let name_start = 11;
            let name_len = if body.len() > name_start {
                let nl = (body.len() - name_start).min(24);
                profile.name[..nl].copy_from_slice(&body[name_start..name_start + nl]);
                nl as u8
            } else {
                0
            };
            profile.name_len = name_len;

            if engine::set_scan_profile(idx, &profile) {
                ShieldReply::new(SHIELD_OK)
            } else {
                ShieldReply::new(SHIELD_ERR_ARGS)
            }
        }
        9 => {
            if body.len() < 6 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Monitor process
            // [1..5] pid, [5] watch_level
            let pid = read_u32_le(body, 1);
            let watch_level = engine::ThreatLevel::from_u8(body[5]);
            if engine::monitor_process(pid, watch_level) {
                ShieldReply::new(SHIELD_OK)
            } else {
                ShieldReply::new(SHIELD_ERR_BUSY)
            }
        }
        10 => {
            if body.len() < 5 {
                return ShieldReply::new(SHIELD_ERR_ARGS);
            }
            // Unmonitor process
            // [1..5] pid
            let pid = read_u32_le(body, 1);
            if engine::unmonitor_process(pid) {
                ShieldReply::new(SHIELD_OK)
            } else {
                ShieldReply::new(SHIELD_ERR_NOT_FOUND)
            }
        }
        _ => ShieldReply::new(SHIELD_ERR_ARGS),
    }
}

/// Handle HEARTBEAT (msg_type 5).
///
/// Reply:
///   data[0]    = engine_init (0/1)
///   data[1..5] = active_threats (LE)
///   data[5..9] = pending_scans (LE)
///   data[9..13] = unacknowledged_alerts (LE)
pub fn handle_heartbeat(_req: &ShieldRequest) -> ShieldReply {
    let mut reply = ShieldReply::new(SHIELD_OK);
    reply.data[0] = if engine::engine_is_init() { 1 } else { 0 };
    let active = engine::active_threat_count();
    let pending = engine::pending_scan_count();
    let unack = engine::unacknowledged_alert_count();
    reply.data[1..5].copy_from_slice(&active.to_le_bytes());
    reply.data[5..9].copy_from_slice(&pending.to_le_bytes());
    reply.data[9..13].copy_from_slice(&unack.to_le_bytes());
    reply
}

/// Handle PMC_ANOMALY_REPORT (msg_type 6).
///
/// Payload layout:
///   [0..4]   target_pid (LE)
///   [4..12]  instructions retired (LE)
///   [12..20] cycles unhalted (LE)
///   [20..28] LLC misses (LE)
///   [28..36] branch mispredicts (LE)
///   [36..40] discordance score 0..1000 (LE)
///
/// Reply:
///   data[0..4] = alert_id (LE, 0 if none)
///   data[4]    = contained (0/1)
pub fn handle_pmc_anomaly_report(_req: &ShieldRequest, payload: &[u8]) -> ShieldReply {
    pub const PMC_ANOMALY_OPCODE: u32 = 0x504D_4300;
    if payload.len() < 40 {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }

    let target_pid = read_u32_le(payload, 0);
    let inst_retired = read_u64_le(payload, 4);
    let clk_unhalted = read_u64_le(payload, 12);
    let l3_miss = read_u64_le(payload, 20);
    let br_mispred = read_u64_le(payload, 28);
    let discordance = read_u32_le(payload, 36).min(1000);
    let tick = current_tick();

    if target_pid == 0 {
        return ShieldReply::new(SHIELD_ERR_ARGS);
    }

    let level = if discordance >= 750 {
        engine::ThreatLevel::Critical
    } else if discordance >= 500 {
        engine::ThreatLevel::High
    } else {
        engine::ThreatLevel::Medium
    };

    let event = engine::MonitoredEvent {
        pid: target_pid,
        event_type: engine::EventType::Custom(0xF0),
        opcode: PMC_ANOMALY_OPCODE,
        arg0: inst_retired ^ clk_unhalted,
        arg1: l3_miss ^ br_mispred,
        timestamp: tick,
        severity: level,
    };
    follow_process(target_pid);
    let result = engine::submit_event(&event, tick);

    forensics::record_timeline_event(
        forensics::TimelineEventType::ThreatDetected,
        target_pid,
        0,
        discordance,
        (l3_miss ^ br_mispred) as u32,
    );

    let alert_id = engine::generate_manual_alert(
        target_pid,
        level,
        engine::ThreatCategory::Anomaly,
        4,
        b"pmc_anomaly",
        tick,
    )
    .unwrap_or(result.alert_id);

    let contained = if level >= engine::ThreatLevel::Critical {
        apply_containment(target_pid, tick)
    } else {
        result.contained
    };

    let mut reply = ShieldReply::new(SHIELD_OK);
    reply.data[0..4].copy_from_slice(&alert_id.to_le_bytes());
    reply.data[4] = if contained { 1 } else { 0 };
    reply
}

/// Handle AUDIT_QUERY (msg_type 7 — FIX-06).
///
/// Capability-gated read of `ipc_gate` audit counters and most recent matching entry.
/// Payload layout:
///   [0..4] filter_src_pid (0 = any)
///   [4..8] filter_msg_type (`0xFFFF_FFFF` = any; `0` filters `SCAN_REQUEST`)
///   [8]    filter_action (0xFF = any)
/// Reply:
///   data[0..8]   = total_entries (LE)
///   data[8..16]  = denied_count (LE)
///   data[16..24] = rate_limited_count (LE)
///   data[24..28] = matched_count (LE)
///   data[28..32] = latest.src_pid (LE)
///   data[32..36] = latest.msg_type (LE)
///   data[36]     = latest.action
///   data[37]     = latest.result
pub fn handle_audit_query(_req: &ShieldRequest, payload: &[u8]) -> ShieldReply {
    let mut filter = ipc_gate::AuditFilter::default();
    if payload.len() >= 4 {
        filter.src_pid = read_u32_le(payload, 0);
    }
    if payload.len() >= 8 {
        filter.msg_type = read_u32_le(payload, 4);
    }
    if payload.len() >= 9 {
        filter.action = payload[8];
    }

    let stats = ipc_gate::get_audit_stats();
    let mut recent = [AuditEntry::empty(); 1];
    let res = ipc_gate::query_audit_filtered(&filter, &mut recent);

    let mut reply = ShieldReply::new(SHIELD_OK);
    reply.data[0..8].copy_from_slice(&stats.total_entries.to_le_bytes());
    reply.data[8..16].copy_from_slice(&stats.denied.to_le_bytes());
    reply.data[16..24].copy_from_slice(&stats.rate_limited.to_le_bytes());
    reply.data[24..28].copy_from_slice(&res.matched.to_le_bytes());
    if res.written > 0 {
        reply.data[28..32].copy_from_slice(&recent[0].src_pid.to_le_bytes());
        reply.data[32..36].copy_from_slice(&recent[0].msg_type.to_le_bytes());
        reply.data[36] = recent[0].action;
        reply.data[37] = recent[0].result;
    }
    reply
}

// ── Dispatch ────────────────────────────────────────────────────────────────

pub fn handle_request(req: &ShieldRequest, payload_len: usize) -> ShieldReply {
    REQUESTS_TOTAL.fetch_add(1, Ordering::Relaxed);
    advance_tick();

    let payload = &req.payload[..payload_len.min(req.payload.len())];

    if let Err(reply) = authorize_request(req, payload.len()) {
        REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
        return reply;
    }

    let reply = match req.msg_type {
        SCAN_REQUEST => handle_scan_request(req, payload),
        EVENT_REPORT => handle_event_report(req, payload),
        QUARANTINE_CMD => handle_quarantine_cmd(req, payload),
        THREAT_QUERY => handle_threat_query(req, payload),
        POLICY_UPDATE => handle_policy_update(req, payload),
        HEARTBEAT => handle_heartbeat(req),
        PMC_ANOMALY_REPORT => handle_pmc_anomaly_report(req, payload),
        AUDIT_QUERY => handle_audit_query(req, payload),
        _ => ShieldReply::new(SHIELD_ERR_ARGS),
    };

    if reply.status == SHIELD_OK {
        REQUESTS_OK.fetch_add(1, Ordering::Relaxed);
    } else {
        REQUESTS_ERR.fetch_add(1, Ordering::Relaxed);
    }

    reply
}

