use super::*;
use exo_shield::ipc_gate::{self, AuditEntry, PolicyAction};
use exo_syscall_abi as syscall;

pub fn record_request_audit(req: &ShieldRequest, action: u8, rule_id: u32, result: u8) {
    ipc_gate::record_audit(AuditEntry {
        src_pid: req.sender_pid,
        dst_pid: EXO_SHIELD_POLICY_ID,
        msg_type: req.msg_type,
        action,
        rule_id,
        reply_nonce: 0,
        result,
        _pad: [0; 2],
        timestamp: read_tsc(),
    });
}

pub fn authorize_request(req: &ShieldRequest, payload_len: usize) -> Result<(), ShieldReply> {
    // Enforce kernel Zero-Trust confinement before accepting any IPC request
    // from a sandboxed or Ring-1-restricted caller.
    if req.sender_pid != 0 {
        let restrictions = syscall::peer_restrictions(req.sender_pid);
        let blocked_mask =
            syscall::EXO_RESTRICT_SANDBOX_FULL | syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC;
        if (restrictions & blocked_mask) != 0 {
            record_request_audit(req, PolicyAction::Deny as u8, 0, 1);
            return Err(ShieldReply::new(SHIELD_ERR_DENIED));
        }
    }

    let payload = &req.payload[..payload_len.min(req.payload.len())];

    // FIX-06: Delegate to canonical capability-first authorization in ipc_gate::access.
    let decision = ipc_gate::authorize_ipc_request(
        req.sender_pid,
        req.msg_type,
        payload,
        |raw_bytes| {
            let token = syscall::ExoCapTokenWire { bytes: *raw_bytes };
            // exo_cap_check requires target_pid == caller PID (ourselves):
            // pass our runtime PID, not a conventional static constant.
            // SAFETY: `token` is a valid stack-allocated `ExoCapTokenWire` passed by reference.
            !token.is_empty()
                && unsafe {
                    syscall::exo_cap_check(
                        &token,
                        syscall::EXO_CAP_RIGHT_IPC_SEND,
                        runtime_pid(),
                        syscall::EXO_CAP_TYPE_IPC_ENDPOINT,
                    )
                } == 0
        },
    );

    record_request_audit(
        req,
        decision.action,
        decision.rule_id,
        decision.audit_result,
    );

    if let Some(err_status) = decision.err_status {
        return Err(ShieldReply::new(err_status));
    }
    Ok(())
}

