//! Unit tests of `ipc_router`.

use exo_ipc_router::exocordon::{self, IpcError, ServiceId};
use exo_ipc_router::load_balancer::{self, CircuitState, LoadStrategy};
use exo_ipc_router::registry::Registry;
use exo_ipc_router::router::{self, RoutePolicy};
use exo_ipc_router::security_gate::{self, SecurityVerdict};
use std::sync::Mutex;

static EXOCORDON_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn test_fnv64a_deterministic_and_distinct() {
    let h1 = Registry::hash_name(b"ipc_router");
    let h2 = Registry::hash_name(b"vfs_server");
    let h3 = Registry::hash_name(b"crypto_server");
    let h4 = Registry::hash_name(b"init_server");
    assert_eq!(h1, Registry::hash_name(b"ipc_router"));
    assert_ne!(h1, h2);
    assert_ne!(h1, h3);
    assert_ne!(h1, h4);
    assert_ne!(h2, h3);
    assert_ne!(h2, h4);
    assert_ne!(h3, h4);
    assert_eq!(Registry::hash_name(b""), 0xcbf2_9ce4_8422_2325);
}

#[test]
fn test_register_resolve_and_idempotent_update() {
    let mut r = Registry::new();
    assert_eq!(r.resolve(b"unknown"), None);
    assert!(r.register(b"vfs_server", 3));
    assert!(r.register(b"crypto_server", 4));
    assert_eq!(r.resolve(b"vfs_server"), Some(3));
    assert_eq!(r.resolve(b"crypto_server"), Some(4));
    assert!(r.register(b"vfs_server", 33));
    assert_eq!(r.resolve(b"vfs_server"), Some(33));
    assert_eq!(r.count(), 2);
}

#[test]
fn test_register_table_full_returns_false() {
    let mut r = Registry::new();
    for i in 0u32..64 {
        let name = format!("svc{i:03}");
        assert!(r.register(name.as_bytes(), i), "slot {i} must be free");
    }
    assert_eq!(r.count(), 64);
    assert!(!r.register(b"svc_overflow", 99));
    assert_eq!(r.count(), 64);
    for i in 0u32..64 {
        let name = format!("svc{i:03}");
        assert_eq!(r.resolve(name.as_bytes()), Some(i));
    }
}

#[test]
fn test_registry_owner_anti_hijack_and_unregister() {
    let mut r = Registry::new();
    assert!(!r.register_with_owner(b"", 3, 100));
    assert!(!r.register_with_owner(&[b'a'; 33], 3, 100));

    assert!(r.register_with_owner(b"vfs_server", 3, 100));
    assert_eq!(r.owner_of_endpoint(3), Some(100));

    // Different PID cannot hijack an already-owned entry.
    assert!(!r.register_with_owner(b"vfs_server", 99, 200));
    assert_eq!(r.resolve(b"vfs_server"), Some(3));
    assert_eq!(r.owner_of_endpoint(3), Some(100));

    // Same owner can update its endpoint.
    assert!(r.register_with_owner(b"vfs_server", 30, 100));
    assert_eq!(r.resolve(b"vfs_server"), Some(30));

    // Additional service owned by PID 100.
    assert!(r.register_with_owner(b"vfs_aux", 31, 100));
    let mut eps = [0u32; 4];
    let n = r.endpoints_of_pid(100, &mut eps);
    assert_eq!(n, 2);
    assert!(eps[..n].contains(&30));
    assert!(eps[..n].contains(&31));

    // Unregistering by PID frees all entries so a respawned PID can claim the name.
    assert_eq!(r.unregister_by_pid(100), 2);
    assert_eq!(r.count(), 0);
    assert_eq!(r.resolve(b"vfs_server"), None);
    assert!(r.register_with_owner(b"vfs_server", 3, 200));
    assert!(r.unregister(b"vfs_server"));
    assert!(!r.unregister(b"vfs_server"));
}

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

#[test]
fn test_exocordon_blocks_network_to_crypto_direct() {
    let _guard = EXOCORDON_TEST_LOCK.lock().unwrap();
    exocordon::reset_dynamic_state();
    exocordon::reset_quotas();
    assert_eq!(
        exocordon::check_ipc(ServiceId::Network as u32, ServiceId::Crypto as u32),
        Err(IpcError::UnauthorizedPath)
    );
}

#[test]
fn test_exocordon_endpoint_vs_pid_separation_blocks_policy_laundering() {
    let _guard = EXOCORDON_TEST_LOCK.lock().unwrap();
    exocordon::reset_dynamic_state();
    exocordon::reset_quotas();
    security_gate::security_gate_init();

    // Canonical endpoints are strictly distinct from ServiceId discriminants.
    assert_eq!(exocordon::service_id_of_endpoint(3), Some(ServiceId::Vfs));
    assert_eq!(exocordon::service_id_of_endpoint(4), Some(ServiceId::Crypto));
    assert_eq!(exocordon::service_id_of_endpoint(5), Some(ServiceId::Memory));
    assert_eq!(exocordon::service_id_of_endpoint(6), Some(ServiceId::Device));
    assert_eq!(exocordon::service_id_of_endpoint(7), Some(ServiceId::Network));
    assert_eq!(exocordon::service_id_of_endpoint(8), Some(ServiceId::Scheduler));
    assert_eq!(exocordon::service_id_of_endpoint(10), Some(ServiceId::ExoShield));
    assert_eq!(exocordon::service_id_of_endpoint(13), Some(ServiceId::VirtioDrivers));
    assert_eq!(exocordon::service_id_of_endpoint(14), Some(ServiceId::VirtioDrivers));
    assert_eq!(exocordon::service_id_of_endpoint(15), Some(ServiceId::VirtioDrivers));
    assert_eq!(exocordon::service_id_of_endpoint(17), Some(ServiceId::Ps2));
    assert_eq!(exocordon::service_id_of_endpoint(18), Some(ServiceId::Usb));
    assert_eq!(exocordon::service_id_of_endpoint(20), Some(ServiceId::Fb));
    assert_eq!(exocordon::service_id_of_endpoint(21), Some(ServiceId::VirtioDrivers));
    assert_eq!(exocordon::service_id_of_endpoint(9), None);

    // ExoCompositor (18) must remain distinct from Usb (17) in PID classification.
    assert_eq!(exocordon::service_id_of(17), Some(ServiceId::Usb));
    assert_eq!(exocordon::service_id_of(18), Some(ServiceId::ExoCompositor));

    // Previously, Network -> ep 4 passed as Network -> Vfs because ep 4 was mapped to Vfs.
    // Now ep 4 is correctly classified as Crypto, so Network -> ep 4 is DENIED.
    assert_eq!(
        security_gate::check_message(ServiceId::Network as u32, 4, 1, 16),
        SecurityVerdict::Deny
    );
    // Network -> ep 3 (Vfs) and Vfs -> ep 4 (Crypto) are allowed by the DAG.
    assert_eq!(
        security_gate::check_message(ServiceId::Network as u32, 3, 1, 16),
        SecurityVerdict::Allow
    );
    assert_eq!(
        security_gate::check_message(ServiceId::Vfs as u32, 4, 1, 16),
        SecurityVerdict::Allow
    );
    // Unmapped endpoint 9 must be denied as UnknownService, not misclassified as VirtioDrivers.
    assert_eq!(
        security_gate::check_message(ServiceId::Network as u32, 9, 1, 16),
        SecurityVerdict::DenyUnknownService
    );
}

#[test]
fn test_exocordon_multi_instance_singleton_hijack_and_unregister() {
    let _guard = EXOCORDON_TEST_LOCK.lock().unwrap();
    exocordon::reset_dynamic_state();

    // Reserved PIDs and classes cannot be dynamically registered.
    assert!(!exocordon::register_pid(0, ServiceId::Vfs));
    assert!(!exocordon::register_pid(1, ServiceId::Vfs));
    assert!(!exocordon::register_pid(2, ServiceId::Vfs));
    assert!(!exocordon::register_pid(100, ServiceId::Init));
    assert!(!exocordon::register_pid(100, ServiceId::IpcBroker));

    // Multi-instance driver class allows multiple distinct PIDs.
    assert!(exocordon::register_pid(301, ServiceId::VirtioDrivers));
    assert!(exocordon::register_pid(302, ServiceId::VirtioDrivers));
    assert_eq!(exocordon::service_id_of(301), Some(ServiceId::VirtioDrivers));
    assert_eq!(exocordon::service_id_of(302), Some(ServiceId::VirtioDrivers));

    // Singleton class rejects hijacking by another PID until unregistered.
    assert!(exocordon::register_pid(303, ServiceId::Crypto));
    assert!(!exocordon::register_pid(304, ServiceId::Crypto));
    assert!(exocordon::register_endpoint(44, 303, ServiceId::Crypto));
    assert!(!exocordon::register_endpoint(44, 304, ServiceId::Crypto));
    assert_eq!(exocordon::service_id_of_endpoint(44), Some(ServiceId::Crypto));
    assert_eq!(exocordon::endpoint_owner_of(44), Some(303));

    // Clean unregistration frees both PID and endpoint bindings for respawned service.
    assert!(exocordon::unregister_pid(303) >= 2);
    assert_eq!(exocordon::service_id_of_endpoint(44), None);
    assert!(exocordon::register_pid(304, ServiceId::Crypto));
    assert!(exocordon::register_endpoint(44, 304, ServiceId::Crypto));
    exocordon::reset_dynamic_state();
}

#[test]
fn test_exocordon_allows_vfs_to_crypto_and_isolates_quotas() {
    let _guard = EXOCORDON_TEST_LOCK.lock().unwrap();
    exocordon::reset_dynamic_state();
    exocordon::reset_quotas();
    assert_eq!(
        exocordon::check_ipc(ServiceId::Vfs as u32, ServiceId::Crypto as u32),
        Ok(())
    );
    for _ in 0..10_000 {
        assert_eq!(
            exocordon::check_ipc(ServiceId::Init as u32, ServiceId::Memory as u32),
            Ok(())
        );
    }
    assert_eq!(
        exocordon::check_ipc(ServiceId::Init as u32, ServiceId::Memory as u32),
        Err(IpcError::QuotaExhausted)
    );
    assert_eq!(
        exocordon::check_ipc(ServiceId::Vfs as u32, ServiceId::Crypto as u32),
        Ok(())
    );
}

#[test]
fn test_security_gate_active_quarantine_confinement_and_release() {
    let _guard = EXOCORDON_TEST_LOCK.lock().unwrap();
    exocordon::reset_dynamic_state();
    exocordon::reset_quotas();
    security_gate::security_gate_init();

    // Confinement flags enforced before DAG.
    assert_eq!(
        security_gate::check_route(
            ServiceId::Vfs as u32,
            Some(ServiceId::Vfs),
            Some(ServiceId::Crypto),
            exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL,
            16
        ),
        SecurityVerdict::DenyConfined
    );
    assert_eq!(
        security_gate::check_route(
            ServiceId::Vfs as u32,
            Some(ServiceId::Vfs),
            Some(ServiceId::Crypto),
            exo_syscall_abi::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
            16
        ),
        SecurityVerdict::DenyConfined
    );
    // Non-critical destination still allowed under NO_RING1_CRITICAL_IPC.
    assert_eq!(
        security_gate::check_route(
            ServiceId::Vfs as u32,
            Some(ServiceId::Vfs),
            Some(ServiceId::Network),
            exo_syscall_abi::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
            16
        ),
        SecurityVerdict::Allow
    );

    // IPC-04 payload bound (192 bytes inline max).
    assert_eq!(
        security_gate::check_route(
            ServiceId::Vfs as u32,
            Some(ServiceId::Vfs),
            Some(ServiceId::Crypto),
            0,
            security_gate::MAX_INLINE_PAYLOAD + 1
        ),
        SecurityVerdict::DenyPayloadTooLarge
    );
    assert_eq!(
        security_gate::check_route(
            ServiceId::Vfs as u32,
            Some(ServiceId::Vfs),
            Some(ServiceId::Crypto),
            0,
            security_gate::MAX_INLINE_PAYLOAD
        ),
        SecurityVerdict::Allow
    );

    // Active quarantine enforcement after SOFT_QUARANTINE_THRESHOLD violations.
    let pid = 777u32;
    assert!(exocordon::register_pid(pid, ServiceId::Network));
    for _ in 0..security_gate::SOFT_QUARANTINE_THRESHOLD {
        assert_eq!(
            security_gate::check_route(
                pid,
                Some(ServiceId::Network),
                Some(ServiceId::Crypto),
                0,
                16
            ),
            SecurityVerdict::Deny
        );
    }
    assert!(security_gate::is_quarantined(pid));
    assert_eq!(security_gate::security_gate_stats().soft_quarantine_count, 1);

    // Once quarantined, even an allowed route (Network -> Vfs) is actively blocked.
    assert_eq!(
        security_gate::check_route(
            pid,
            Some(ServiceId::Network),
            Some(ServiceId::Vfs),
            0,
            16
        ),
        SecurityVerdict::DenyQuarantined
    );

    // Release clears quarantine without underflowing on repeated calls.
    assert!(security_gate::quarantine_release(pid));
    assert!(!security_gate::is_quarantined(pid));
    assert_eq!(security_gate::security_gate_stats().soft_quarantine_count, 0);
    assert!(security_gate::quarantine_release(pid));
    assert_eq!(security_gate::security_gate_stats().soft_quarantine_count, 0);

    // Allowed route works again after release.
    assert_eq!(
        security_gate::check_route(
            pid,
            Some(ServiceId::Network),
            Some(ServiceId::Vfs),
            0,
            16
        ),
        SecurityVerdict::Allow
    );

    assert!(security_gate::clear_pid_stats(pid));
    assert_eq!(security_gate::get_violation_count(pid), 0);
    exocordon::reset_dynamic_state();
}

#[test]
fn test_router_dead_reactivation_remove_edge_cases_and_policies() {
    let _guard = EXOCORDON_TEST_LOCK.lock().unwrap();
    exocordon::reset_dynamic_state();
    exocordon::reset_quotas();
    router::router_init();
    load_balancer::load_balancer_init();

    // 19 canonical routes installed at init.
    let summary = router::router_stats_summary();
    assert_eq!(summary.active_routes, 19);
    assert_eq!(summary.dead_routes, 0);

    // Edge case: priority == 0 and metric == u32::MAX must still resolve.
    assert!(router::add_route(50, 0, 50, u32::MAX, RoutePolicy::Direct));
    assert_eq!(router::resolve_route(50), Some((50, RoutePolicy::Direct)));

    // stamp_routed_payload rejects short payloads (<4 bytes) and sender_pid == 0.
    let mut out = [0u8; 64];
    assert!(router::stamp_routed_payload(7, &[], &mut out).is_none());
    assert!(router::stamp_routed_payload(7, &[1, 2, 3], &mut out).is_none());
    assert!(router::stamp_routed_payload(0, &[1, 2, 3, 4], &mut out).is_none());
    assert_eq!(router::stamp_routed_payload(7, &[0, 0, 0, 0, 0xAA], &mut out), Some(5));
    assert_eq!(u32::from_le_bytes([out[0], out[1], out[2], out[3]]), 7);
    assert_eq!(out[4], 0xAA);

    // Static untracked canonical routes must NOT expire on check_dead_routes_at.
    let t0 = 10_000_000_000u64;
    assert_eq!(router::check_dead_routes_at(t0 + 1_000_000_000_000), 0);
    assert!(router::is_route_alive(3));
    assert!(router::is_route_alive(4));

    // Heartbeat-tracked route expires after DEAD_THRESHOLD missed intervals.
    router::record_heartbeat_at(50, t0);
    let expired_t = t0 + router::HEARTBEAT_TIMEOUT_NS + 1;
    assert_eq!(router::check_dead_routes_at(expired_t), 0); // miss 1
    assert_eq!(router::check_dead_routes_at(expired_t), 0); // miss 2
    assert_eq!(router::check_dead_routes_at(expired_t), 1); // miss 3 -> Dead
    assert!(!router::is_route_alive(50));
    assert_eq!(router::resolve_route(50), None);
    assert_eq!(router::router_stats_summary().dead_routes, 1);

    // add_route reactivates Dead slot in place without duplicating it.
    assert!(router::add_route(50, 1, 50, 10, RoutePolicy::Direct));
    assert!(router::is_route_alive(50));
    assert_eq!(router::router_stats_summary().dead_routes, 0);
    assert_eq!(router::router_stats_summary().active_routes, 20);

    // Dead routes can be removed (no permanent slot leak).
    router::record_heartbeat_at(50, t0);
    for _ in 0..router::DEAD_THRESHOLD {
        let _ = router::check_dead_routes_at(expired_t);
    }
    assert!(!router::is_route_alive(50));
    assert!(router::remove_route(50));
    assert_eq!(router::router_stats_summary().dead_routes, 0);
    assert_eq!(router::router_stats_summary().active_routes, 19);

    // Forwarded policy sends to next_hop and records stats.
    assert!(exocordon::register_endpoint(60, 500, ServiceId::Vfs));
    assert!(router::add_route(60, 20, 61, 1, RoutePolicy::Forwarded));
    let mut sent = Vec::<(u32, Vec<u8>)>::new();
    let req = [0xFFu8, 0xFF, 0xFF, 0xFF, 0x11, 0x22];
    assert!(router::forward_message_with_sender(
        ServiceId::Network as u32,
        60,
        &req,
        req.len(),
        |ep, data| {
            sent.push((ep, data.to_vec()));
            0
        }
    ));
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, 61);
    assert_eq!(
        u32::from_le_bytes([sent[0].1[0], sent[0].1[1], sent[0].1[2], sent[0].1[3]]),
        ServiceId::Network as u32
    );
    assert_eq!(sent[0].1[4..], [0x11, 0x22]);
    let st = router::get_route_stats(60).expect("stats for route 60");
    assert_eq!(st.messages_routed, 1);
    assert_eq!(st.bytes_forwarded, 6);

    // LoadBalanced policy uses load_balancer target endpoint and trips circuit on failures.
    assert!(exocordon::register_endpoint(70, 501, ServiceId::VirtioDrivers));
    assert!(router::add_route(70, 20, 70, 1, RoutePolicy::LoadBalanced));
    assert!(load_balancer::register_instance_endpoint(70, 701, 71, 100, 10));
    assert!(load_balancer::register_instance_endpoint(70, 702, 72, 100, 5));
    assert!(load_balancer::set_strategy(70, LoadStrategy::PriorityBased));

    // Force instance 701 (ep 71) to fail 5 times -> circuit opens -> traffic fails over to 702 (ep 72).
    for _ in 0..load_balancer::CIRCUIT_FAILURE_THRESHOLD {
        assert!(!router::forward_message_with_sender(
            ServiceId::Network as u32,
            70,
            &req,
            req.len(),
            |ep, _| if ep == 71 { -1 } else { 0 }
        ));
    }
    assert_eq!(load_balancer::check_circuit(701), CircuitState::Open);
    let mut failover_ep = 0u32;
    assert!(router::forward_message_with_sender(
        ServiceId::Network as u32,
        70,
        &req,
        req.len(),
        |ep, _| {
            failover_ep = ep;
            0
        }
    ));
    assert_eq!(failover_ep, 72);

    // Broadcast policy enforces ExoCordon per target (Network must NEVER reach Crypto ep 4 or Memory ep 5).
    assert!(exocordon::register_endpoint(80, 502, ServiceId::Vfs));
    assert!(router::add_route(80, 20, 80, 1, RoutePolicy::Broadcast));
    let mut bcast_targets = Vec::<u32>::new();
    assert!(router::forward_message_with_sender(
        ServiceId::Network as u32,
        80,
        &req,
        req.len(),
        |ep, _| {
            bcast_targets.push(ep);
            0
        }
    ));
    assert!(bcast_targets.contains(&3), "Network -> Vfs(3) should be broadcast");
    assert!(bcast_targets.contains(&6), "Network -> Device(6) should be broadcast");
    assert!(!bcast_targets.contains(&4), "Network -> Crypto(4) must NEVER be broadcast");
    assert!(!bcast_targets.contains(&5), "Network -> Memory(5) must NEVER be broadcast");
    assert!(!bcast_targets.contains(&20), "Network -> Fb(20) must NEVER be broadcast");

    exocordon::reset_dynamic_state();
}

#[test]
fn test_load_balancer_strategies_circuits_eviction_and_stale_sweep() {
    let _guard = EXOCORDON_TEST_LOCK.lock().unwrap();
    load_balancer::load_balancer_init();

    // PriorityBased handles priority == 0.
    assert!(load_balancer::register_instance(100, 1001, 10, 0));
    assert!(load_balancer::set_strategy(100, LoadStrategy::PriorityBased));
    assert_eq!(load_balancer::select_instance_at(100, 1_000), Some(1001));
    assert!(load_balancer::register_instance(100, 1002, 10, 5));
    assert_eq!(load_balancer::select_instance_at(100, 1_000), Some(1002));

    // LeastLoaded handles pending_messages == u32::MAX.
    assert!(load_balancer::set_strategy(100, LoadStrategy::LeastLoaded));
    load_balancer::update_load_at(1001, u32::MAX, 100, 1_000);
    load_balancer::update_load_at(1002, u32::MAX, 100, 1_000);
    assert!(load_balancer::select_instance_at(100, 1_000).is_some());
    load_balancer::update_load_at(1002, 2, 50, 1_000);
    assert_eq!(load_balancer::select_instance_at(100, 1_000), Some(1002));

    // WeightedRandom handles all-zero weights via uniform fallback.
    assert!(load_balancer::register_instance(101, 2001, 0, 1));
    assert!(load_balancer::register_instance(101, 2002, 0, 1));
    assert!(load_balancer::set_strategy(101, LoadStrategy::WeightedRandom));
    for i in 0u64..16 {
        let pick = load_balancer::select_instance_at(101, 10_000 + i * 17);
        assert!(pick == Some(2001) || pick == Some(2002));
    }

    // RoundRobin rotates across instances.
    assert!(load_balancer::register_instance(102, 3001, 10, 1));
    assert!(load_balancer::register_instance(102, 3002, 10, 1));
    assert!(load_balancer::register_instance(102, 3003, 10, 1));
    assert!(load_balancer::set_strategy(102, LoadStrategy::RoundRobin));
    let p1 = load_balancer::select_instance_at(102, 1_000).unwrap();
    let p2 = load_balancer::select_instance_at(102, 1_000).unwrap();
    let p3 = load_balancer::select_instance_at(102, 1_000).unwrap();
    assert_ne!(p1, p2);
    assert_ne!(p2, p3);
    assert_ne!(p1, p3);

    // Full circuit breaker lifecycle: Closed -> Open -> HalfOpen -> Open -> HalfOpen -> Closed.
    let t0 = 1_000_000_000u64;
    for _ in 0..load_balancer::CIRCUIT_FAILURE_THRESHOLD {
        load_balancer::record_failure_at(3001, t0);
    }
    assert_eq!(load_balancer::check_circuit_at(3001, t0), CircuitState::Open);
    let t_half = t0 + load_balancer::CIRCUIT_OPEN_DURATION_NS + 1;
    assert_eq!(load_balancer::check_circuit_at(3001, t_half), CircuitState::HalfOpen);
    // Single failure in HalfOpen immediately re-opens.
    load_balancer::record_failure_at(3001, t_half + 10);
    assert_eq!(load_balancer::check_circuit_at(3001, t_half + 10), CircuitState::Open);
    // After cooldown, 3 successes close the circuit.
    let t_half2 = t_half + 10 + load_balancer::CIRCUIT_OPEN_DURATION_NS + 1;
    assert_eq!(load_balancer::check_circuit_at(3001, t_half2), CircuitState::HalfOpen);
    for _ in 0..load_balancer::CIRCUIT_HALF_OPEN_SUCCESS_THRESHOLD {
        load_balancer::record_success(3001);
    }
    assert_eq!(load_balancer::check_circuit_at(3001, t_half2 + 1), CircuitState::Closed);

    // Idle Closed circuit eviction when all MAX_CIRCUITS slots are filled.
    load_balancer::load_balancer_init();
    for pid in 4000u32..(4000 + load_balancer::MAX_CIRCUITS as u32) {
        load_balancer::record_failure_at(pid, t0);
        load_balancer::record_success(pid); // back to Closed with failure_count == 0
    }
    let extra_pid = 9999u32;
    for _ in 0..load_balancer::CIRCUIT_FAILURE_THRESHOLD {
        load_balancer::record_failure_at(extra_pid, t0);
    }
    assert_eq!(
        load_balancer::check_circuit_at(extra_pid, t0),
        CircuitState::Open,
        "idle Closed circuit must be evicted so new failing PIDs can still open a circuit"
    );

    // Stale heartbeat sweep marks expired tracked instances dead and skips them.
    load_balancer::load_balancer_init();
    assert!(load_balancer::register_instance(105, 5001, 10, 1));
    load_balancer::record_heartbeat_at(5001, t0);
    assert!(load_balancer::check_health_at(5001, t0 + 1_000));
    let expired = load_balancer::sweep_stale_instances_at(
        t0 + load_balancer::HEARTBEAT_TIMEOUT_NS + 1,
    );
    assert_eq!(expired, 1);
    assert_eq!(
        load_balancer::select_instance_at(105, t0 + load_balancer::HEARTBEAT_TIMEOUT_NS + 2),
        None
    );

    // Unregister removes PID from all pools and clears its circuit breaker.
    load_balancer::record_failure_at(5001, t0);
    assert_eq!(load_balancer::unregister_pid_from_all_pools(5001), 1);
    assert_eq!(load_balancer::check_circuit_at(5001, t0), CircuitState::Closed);
}
