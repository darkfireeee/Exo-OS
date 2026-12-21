//! Host unit & integration test suite importing the **real** Ring 1 server `[lib]` crates:
//! - `exo_ipc_router::{registry, exocordon}`
//! - `exo_init_server::{service, service_table, dependency, supervisor, service_manager}`
//! - `exo_crypto_server::{keystore, wire}`
//! - `exo_vfs_server::{mount_table, compat}`
//! - `exo_shield::ml::trained_weights`

#[cfg(test)]
mod tests_ipc_router {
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
}

#[cfg(test)]
mod tests_init_server {
    use exo_init_server::{dependency, service_table, supervisor, Service, SERVICE_STABLE_MS};

    #[test]
    fn test_service_initial_pid_and_exponential_backoff() {
        let svc = Service::new("test_svc", b"/sbin/test\0");
        assert_eq!(svc.current_pid(), 0);
        assert_eq!(svc.delay(), 1);

        svc.set_pid_at(42, 100);
        assert_eq!(svc.current_pid(), 42);
        svc.mark_dead_at(200);
        assert_eq!(svc.current_pid(), 0);
        assert_eq!(svc.delay(), 2);

        svc.mark_dead_at(300);
        assert_eq!(svc.delay(), 4);
        svc.mark_dead_at(400);
        assert_eq!(svc.delay(), 8);
        svc.mark_dead_at(500);
        assert_eq!(svc.delay(), 16);
        svc.mark_dead_at(600);
        assert_eq!(svc.delay(), 32);

        for _ in 0..20 {
            svc.mark_dead_at(700);
        }
        assert_eq!(svc.delay(), 32);

        // Running beyond SERVICE_STABLE_MS resets backoff back to 1
        svc.set_pid_at(43, 1_000);
        svc.mark_dead_at(1_000 + SERVICE_STABLE_MS);
        assert_eq!(svc.delay(), 1);
    }

    #[test]
    fn test_canonical_service_table_and_dependencies() {
        assert_eq!(service_table::CANONICAL_SERVICES.len(), service_table::SERVICE_COUNT);
        assert_eq!(service_table::CANONICAL_SERVICES[0].name, "ipc_router");
        assert_eq!(
            dependency::metadata("memory_server").unwrap().requires,
            &["ipc_router"]
        );
        assert_eq!(
            dependency::metadata("vfs_server").unwrap().requires,
            &["ipc_router", "memory_server"]
        );
        assert_eq!(
            dependency::metadata("exo_compositor").unwrap().requires,
            &["ipc_router", "fb_server", "vfs_server"]
        );
        assert!(dependency::metadata("exosh")
            .unwrap()
            .requires
            .contains(&"exo_shield"));
        assert!(supervisor::is_strate1_service("fb_server"));
        assert!(!supervisor::is_strate1_service("exo_compositor"));
    }

    #[test]
    fn test_reap_marks_only_dead_pid() {
        let services = [
            Service::new("ipc_router", service_table::IPC_ROUTER_BIN),
            Service::new("vfs_server", service_table::VFS_SERVER_BIN),
        ];
        services[0].set_pid_at(2, 10);
        services[1].set_pid_at(3, 10);
        let idx = supervisor::note_child_exit(&services, 3);
        assert_eq!(idx, Some(1));
        assert_eq!(services[0].current_pid(), 2);
        assert_eq!(services[1].current_pid(), 0);
        assert!(services[1].is_dead());
    }
}

#[cfg(test)]
mod tests_crypto_server {
    use exo_crypto_server::keystore::{self, KeyType, KEY_SIZE};
    use exo_crypto_server::wire;
    use std::sync::Mutex;

    static KEYSTORE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_hkdf_blake3_deterministic_and_non_zero() {
        let mut out1 = [0u8; KEY_SIZE];
        let mut out2 = [0u8; KEY_SIZE];
        let mut out3 = [0u8; KEY_SIZE];
        wire::derive_key_hkdf(b"master_key_material", &mut out1);
        wire::derive_key_hkdf(b"master_key_material", &mut out2);
        wire::derive_key_hkdf(b"other_key_material", &mut out3);
        assert_eq!(out1, out2);
        assert_ne!(out1, [0u8; KEY_SIZE]);
        assert_ne!(out1, out3);
    }

    #[test]
    fn test_keystore_opaque_handles_owner_isolation_rotation_and_revocation() {
        let _guard = KEYSTORE_TEST_LOCK.lock().unwrap();
        keystore::keystore_init();

        let mut derived = [0u8; KEY_SIZE];
        wire::derive_key_hkdf(b"srv04-owner-42", &mut derived);
        let handle = keystore::insert_key(&derived, KeyType::Derived, 42);
        assert_ne!(handle, 0);

        // Correct owner can fetch key; foreign owner is rejected (CAP-01)
        let (fetched, kt) = keystore::get_key(handle, 42).expect("owner fetch");
        assert_eq!(fetched, derived);
        assert_eq!(kt, KeyType::Derived);
        assert!(keystore::get_key(handle, 99).is_none());

        // Rotation replaces key material in place under same handle
        assert_eq!(keystore::rotate_key(handle, 42), handle);
        let (rotated, _) = keystore::get_key(handle, 42).expect("rotated fetch");
        assert_ne!(rotated, derived);

        // Revocation shreds key and invalidates handle
        assert!(keystore::revoke_key(handle));
        assert!(keystore::get_key(handle, 42).is_none());
        assert!(!keystore::revoke_key(handle));
    }

    #[test]
    fn test_keystore_per_owner_quota_enforced() {
        let _guard = KEYSTORE_TEST_LOCK.lock().unwrap();
        keystore::keystore_init();

        let key = [0x5Au8; KEY_SIZE];
        let mut handles = Vec::new();
        for _ in 0..8 {
            let h = keystore::insert_key(&key, KeyType::Encryption, 777);
            assert_ne!(h, 0);
            handles.push(h);
        }
        assert_eq!(keystore::insert_key(&key, KeyType::Encryption, 777), 0);
        for h in handles {
            assert!(keystore::revoke_key(h));
        }
    }
}

#[cfg(test)]
mod tests_vfs_server {
    use exo_vfs_server::mount_table::{
        check_vfs_write_access, fnv32, parse_and_mount, FsType, MountTable,
    };

    #[test]
    fn test_fnv32_distinct_pseudo_fs() {
        assert_eq!(fnv32(b""), 2166136261u32);
        assert_ne!(fnv32(b"/proc"), fnv32(b"/sys"));
        assert_ne!(fnv32(b"/proc"), fnv32(b"/dev"));
        assert_ne!(fnv32(b"/sys"), fnv32(b"/dev"));
    }

    #[test]
    fn test_mount_table_defaults_replace_remove_and_capacity() {
        let mut t = MountTable::new();
        t.mount_defaults();
        assert_eq!(t.active_count(), 3);
        assert_eq!(t.find_by_path(b"/proc").unwrap().fs_type, FsType::ProcFs);
        assert_eq!(t.find_by_path(b"/sys").unwrap().fs_type, FsType::SysFs);
        assert_eq!(t.find_by_path(b"/dev").unwrap().fs_type, FsType::DevFs);

        assert!(t.remove(b"/proc").is_some());
        assert_eq!(t.active_count(), 2);
        assert!(t.find_by_path(b"/proc").is_none());

        let mut full = MountTable::new();
        for i in 0u64..32 {
            let p = format!("/mnt/v{i}");
            full.add_or_replace(FsType::ExoFs, p.as_bytes(), i).unwrap();
        }
        assert_eq!(
            full.add_or_replace(FsType::ExoFs, b"/mnt/overflow", 0xFFFF),
            Err(exo_syscall_abi::ENOSPC)
        );
    }

    #[test]
    fn test_parse_and_mount_wire_payload_and_write_guard() {
        let mut t = MountTable::new();
        assert_eq!(parse_and_mount(&mut t, &[0u8; 5]), Err(exo_syscall_abi::EINVAL));

        let mut payload = [0u8; 32];
        payload[0] = 1; // ExoFs
        let blob: u64 = 0x1122_3344_5566_7788;
        payload[5..13].copy_from_slice(&blob.to_le_bytes());
        payload[13] = b'/';
        let (_, out_blob) = parse_and_mount(&mut t, &payload).expect("valid mount");
        assert_eq!(out_blob, blob);
        assert_eq!(t.find_by_path(b"/").unwrap().root_blob, blob);

        assert!(check_vfs_write_access(1));
        // FIX-10: static PID 5 and Ring 3 PID >= 10 must NOT bypass VFS write access.
        assert!(!check_vfs_write_access(5));
        assert!(!check_vfs_write_access(10));
        assert!(!check_vfs_write_access(25));
        assert!(!check_vfs_write_access(3));
        assert!(!check_vfs_write_access(7));
        assert!(exo_vfs_server::mount_table::check_vfs_write_access_with_class(
            14,
            exo_syscall_abi::SVC_VFS_SERVER
        ));
        assert!(!exo_vfs_server::mount_table::check_vfs_write_access_with_class(
            25,
            exo_syscall_abi::SVC_UNKNOWN
        ));
        assert!(exo_vfs_server::mount_table::is_safe_vfs_path(b"/tmp/safe.txt"));
        assert!(!exo_vfs_server::mount_table::is_safe_vfs_path(b"/tmp/../etc/shadow"));
        assert!(!exo_vfs_server::mount_table::is_safe_vfs_path(b"relative/path"));
    }
}

#[cfg(test)]
mod tests_network_server_security {
    use exo_network_server::socket_table::{service_allows_raw_socket, SocketKind};

    #[test]
    fn var12_network_server_rejects_unprivileged_sock_raw_for_ring3_pids() {
        const AF_INET: u32 = 2;
        const SOCK_RAW: u32 = 3;
        const IPPROTO_ICMP: u32 = 1;

        // Unprivileged Ring 3 PID >= 18 MUST be denied SOCK_RAW (fixes `|| sender_pid >= 18`).
        assert_eq!(
            SocketKind::from_domain_type_privileged(AF_INET, SOCK_RAW, IPPROTO_ICMP, 25),
            Err(exo_syscall_abi::EPERM)
        );
        assert_eq!(
            SocketKind::from_domain_type_privileged(AF_INET, SOCK_RAW, 0, 18),
            Err(exo_syscall_abi::EPERM)
        );
        assert!(!service_allows_raw_socket(25, exo_syscall_abi::SVC_UNKNOWN, IPPROTO_ICMP));

        // Kernel-attested init_server / network_server may open SOCK_RAW.
        assert_eq!(
            SocketKind::from_domain_type_for_service(
                AF_INET,
                SOCK_RAW,
                IPPROTO_ICMP,
                7,
                exo_syscall_abi::SVC_NETWORK_SERVER
            ),
            Ok(SocketKind::Raw)
        );
        // Compositor/exosh may only use ICMP (protocol=1), NOT arbitrary raw protocol=0.
        assert!(service_allows_raw_socket(16, exo_syscall_abi::SVC_EXO_COMPOSITOR, IPPROTO_ICMP));
        assert!(!service_allows_raw_socket(16, exo_syscall_abi::SVC_EXO_COMPOSITOR, 0));
    }
}

#[cfg(test)]
mod tests_exo_shield_weights {
    use exo_shield::ml::trained_weights;

    #[test]
    fn test_binary_weights_asset_decoded_faithfully() {
        assert_eq!(trained_weights::TRAINED_MLP_VERSION, 2);
        assert_eq!(trained_weights::TRAINED_MLP_CHECKSUM, 0x7EB2_EAD4_B180_D76D);
        assert_eq!(trained_weights::FEATURE_MAX[0], 100);
        assert_eq!(trained_weights::MLP_W1[0], -16311);
        assert_eq!(trained_weights::IF_NODE_THRESHOLD[503], 1);
    }
}

#[cfg(test)]
mod tests_security_p0_p1 {
    use exo_ipc_router::router;
    use exo_shield::{engine, ipc_gate, sandbox};
    use std::sync::Mutex;

    static SHIELD_SEC_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn var01_ipc_router_stamps_authenticated_sender_pid() {
        let mut forged = [0u8; 32];
        // Attacker tries to forge sender_pid = 0 (kernel) in inner ShieldRequest
        forged[0..4].copy_from_slice(&0u32.to_le_bytes());
        forged[4..8].copy_from_slice(&2u32.to_le_bytes()); // QUARANTINE_CMD
        let mut out = [0u8; 192];

        assert!(router::stamp_routed_payload(0, &forged, &mut out).is_none());
        let len = router::stamp_routed_payload(25, &forged, &mut out).expect("stamped");
        assert_eq!(len, forged.len());
        assert_eq!(u32::from_le_bytes([out[0], out[1], out[2], out[3]]), 25);
    }

    #[test]
    fn var07_exo_shield_cap_precedence_and_no_pid_le2_bypass() {
        let _guard = SHIELD_SEC_LOCK.lock().unwrap();
        ipc_gate::policy_init();

        const QUARANTINE_CMD: u32 = 2;
        const POLICY_UPDATE: u32 = 4;
        const SHIELD_ERR_CAP: u32 = 5;

        // (a) Caller PID 25 WITH a valid ExoCapTokenWire at payload[172..192]
        // MUST succeed (NOT blocked prematurely by WILDCARD_PID -> Deny).
        let mut payload = [0u8; 192];
        payload[172..192].fill(0xA5);
        let ok_q = ipc_gate::authorize_ipc_request(25, QUARANTINE_CMD, &payload, |_| true);
        assert_eq!(ok_q.err_status, None);
        let ok_p = ipc_gate::authorize_ipc_request(25, POLICY_UPDATE, &payload, |_| true);
        assert_eq!(ok_p.err_status, None);

        // (b) Caller PID 2 (and PID 1) WITHOUT a valid ExoCapTokenWire
        // MUST be rejected with SHIELD_ERR_CAP (5).
        let empty_payload = [0u8; 192];
        let deny_pid2 =
            ipc_gate::authorize_ipc_request(2, QUARANTINE_CMD, &empty_payload, |_| false);
        assert_eq!(deny_pid2.err_status, Some(SHIELD_ERR_CAP));
        let deny_pid1 =
            ipc_gate::authorize_ipc_request(1, QUARANTINE_CMD, &empty_payload, |_| false);
        assert_eq!(deny_pid1.err_status, Some(SHIELD_ERR_CAP));
    }

    #[test]
    fn var09_ipc_violation_burst_escalates_to_quarantine_then_kill() {
        let _guard = SHIELD_SEC_LOCK.lock().unwrap();
        engine::realtime_init();
        let pid = 409u32;
        engine::reset_violation_escalation(pid);

        let (_, a1) = engine::record_violation_escalation(pid, engine::ThreatLevel::High);
        let (_, a2) = engine::record_violation_escalation(pid, engine::ThreatLevel::High);
        let (_, a3) = engine::record_violation_escalation(pid, engine::ThreatLevel::High);
        let (_, a4) = engine::record_violation_escalation(pid, engine::ThreatLevel::High);
        let (_, a5) = engine::record_violation_escalation(pid, engine::ThreatLevel::High);

        assert_eq!(a1 as u8, engine::ContainmentAction::Throttle as u8);
        assert_eq!(a2 as u8, engine::ContainmentAction::Throttle as u8);
        assert_eq!(a3 as u8, engine::ContainmentAction::Quarantine as u8);
        assert_eq!(a4 as u8, engine::ContainmentAction::Quarantine as u8);
        assert_eq!(a5 as u8, engine::ContainmentAction::Kill as u8);

        // Also confirm default realtime EventFilter matches EventType::Ipc at High severity.
        let ev = engine::MonitoredEvent {
            pid,
            event_type: engine::EventType::Ipc,
            opcode: 0,
            arg0: 4,
            arg1: 0,
            timestamp: 100,
            severity: engine::ThreatLevel::High,
        };
        let res = engine::submit_event(&ev, 100);
        assert!(res.action as u8 >= engine::FilterAction::Alert as u8);
        engine::reset_violation_escalation(pid);
    }

    #[test]
    fn var10_quarantine_container_manager_handles_beyond_8_and_overflow() {
        let _guard = SHIELD_SEC_LOCK.lock().unwrap();
        sandbox::container::container_manager_init();

        // Fill well past the old MAX_CONTAINERS=8 and even beyond new MAX_CONTAINERS=64.
        for pid in 101u32..=170u32 {
            assert!(
                sandbox::quarantine_pid(pid),
                "quarantine_pid({pid}) must never silently fail on container overflow"
            );
            assert!(sandbox::is_pid_quarantined(pid));
        }
        // Latest PID (170) is actively quarantined and denied arbitrary syscalls.
        assert!(!sandbox::quarantine_allows_syscall(170, 59));
    }
}
