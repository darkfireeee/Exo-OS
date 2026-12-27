//! What all the servers share (`exo-srv-rt`).

#[test]
fn test_srv_rt_restriction_flags_and_bit1_safe_timeout_encoding() {
    // EXO_RESTRICT_SANDBOX_FULL must match kernel restriction_flags::SANDBOX_FULL (1 << 5),
    // NOT NO_PROCESS_CREATE (1 << 7).
    assert_eq!(exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL, 1 << 5);
    assert_eq!(exo_syscall_abi::EXO_RESTRICT_NO_PROCESS_CREATE, 1 << 7);
    assert_eq!(exo_syscall_abi::EXO_RESTRICT_NO_RING1_CRITICAL_IPC, 1 << 10);

    // ipc_send_timeout_flags must NEVER set bit 1 (IPC_FLAG_INJECT_SRC_PID = 0x0002),
    // even for inputs like 10 (0b1010) that previously triggered kernel PID overwrite.
    for ms in [0u64, 1, 2, 3, 10, 12, 15, 255, 5_000] {
        let flags = exo_syscall_abi::ipc_send_timeout_flags(ms);
        assert_ne!(flags & exo_syscall_abi::IPC_FLAG_TIMEOUT, 0);
        assert_eq!(
            flags & exo_syscall_abi::IPC_FLAG_INJECT_SRC_PID,
            0,
            "timeout_ms={ms} collided with IPC_FLAG_INJECT_SRC_PID"
        );
        let decoded_ms = flags
            & !(exo_syscall_abi::IPC_FLAG_TIMEOUT
                | exo_syscall_abi::IPC_FLAG_INJECT_SRC_PID);
        if ms == 0 {
            assert_eq!(decoded_ms, 0);
        } else {
            assert!(decoded_ms >= 4, "non-zero timeout_ms={ms} must stay bounded (>0)");
        }
    }
}
