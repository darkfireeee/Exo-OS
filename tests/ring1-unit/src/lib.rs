//! Host unit & integration test suite importing the **real** Ring 1 server `[lib]` crates:
//! - `exo_ipc_router::{registry, exocordon, security_gate, router, load_balancer}`
//! - `exo_init_server::{service, service_table, dependency, supervisor, service_manager}`
//! - `exo_memory_server::{allocator, ipc_bridge, mmap_service, shm_server}`
//! - `exo_crypto_server::{keystore, wire}`
//! - `exo_device_server::{claim_validator, hotplug, iommu_service, power, protocol, registry}`
//! - `exo_fb_server::{protocol, framebuffer, surface_table, vt_console, cursor, desktop}`
//! - `exo_input_server::{protocol, queue, subscribers}`
//! - `exo_tty_server::protocol`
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
        // PID 0 must never match any stopped service slot.
        assert_eq!(supervisor::note_child_exit(&services, 0), None);
        let idx = supervisor::note_child_exit(&services, 3);
        assert_eq!(idx, Some(1));
        assert_eq!(services[0].current_pid(), 2);
        assert_eq!(services[1].current_pid(), 0);
        assert!(services[1].is_dead());
        assert_eq!(supervisor::note_child_exit(&services, 0), None);
    }

    #[test]
    fn test_service_backoff_actually_escalates_across_supervision_ticks() {
        let svc = Service::new("crash_loop_svc", b"/sbin/crash\0");
        svc.set_pid_at(10, 1_000);

        // Crash 1 -> delay = 2, countdown = 2 (takes 2 supervision ticks to become ready).
        svc.mark_dead_at(1_100);
        assert_eq!(svc.delay(), 2);
        assert_eq!(svc.countdown(), 2);
        assert!(!svc.tick_restart_ready()); // 2 -> 1
        assert_eq!(svc.delay(), 2, "tick must NOT erase backoff ceiling");
        assert!(svc.tick_restart_ready()); // 1 -> 0 (ready)

        // Crash 2 shortly after respawn -> delay MUST escalate to 4 (not stay stuck at 2!).
        svc.set_pid_at(11, 1_200);
        svc.mark_dead_at(1_300);
        assert_eq!(svc.delay(), 4);
        assert_eq!(svc.countdown(), 4);
        assert!(!svc.tick_restart_ready());
        assert!(!svc.tick_restart_ready());
        assert!(!svc.tick_restart_ready());
        assert!(svc.tick_restart_ready());

        // Consecutive crashes escalate 8 -> 16 -> 32 (capped).
        for expected in [8u32, 16, 32, 32] {
            svc.set_pid_at(12, 1_400);
            svc.mark_dead_at(1_500);
            assert_eq!(svc.delay(), expected);
            while !svc.tick_restart_ready() {}
        }

        // Running >= SERVICE_STABLE_MS resets backoff and countdown.
        svc.set_pid_at(20, 10_000);
        svc.note_alive_at(10_000 + SERVICE_STABLE_MS);
        assert_eq!(svc.delay(), 1);
        assert_eq!(svc.countdown(), 0);

        // ExoPhoenix schedule_strate2_async_relaunch clears both delay and countdown.
        let s2 = [Service::new("network_server", service_table::NETWORK_SERVER_BIN)];
        s2[0].set_pid_at(30, 100);
        s2[0].mark_dead_at(200);
        assert_eq!(s2[0].delay(), 2);
        assert_eq!(supervisor::schedule_strate2_async_relaunch(&s2), 1);
        assert_eq!(s2[0].delay(), 0);
        assert_eq!(s2[0].countdown(), 0);
        assert!(s2[0].tick_restart_ready());
    }

    #[test]
    fn test_phx03_manifest_seals_at_boot_and_rejects_tampered_or_invalid_elf() {
        use exo_init_server::phx03::Phx03Manifest;

        let mut manifest = Phx03Manifest::empty();
        assert!(Phx03Manifest::is_tracked("crypto_server"));
        assert!(Phx03Manifest::is_tracked("init_server"));
        assert!(!Phx03Manifest::is_tracked("audio_server"));

        // Invalid binaries must be rejected before sealing.
        assert!(!manifest.verify_and_seal_bytes("crypto_server", b"\x7fELF\x02\x01")); // < 64 bytes
        let mut bad_magic = [0u8; 64];
        bad_magic[0..4].copy_from_slice(b"NOPE");
        assert!(!manifest.verify_and_seal_bytes("crypto_server", &bad_magic));
        let mut elf32 = [0u8; 64];
        elf32[0..6].copy_from_slice(b"\x7fELF\x01\x01");
        assert!(!manifest.verify_and_seal_bytes("crypto_server", &elf32));
        assert!(!manifest.is_sealed("crypto_server"));

        // Valid ELF64-LE binary seals on first observation at boot.
        let mut elf64 = [0u8; 128];
        elf64[0..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf64[64..72].copy_from_slice(b"EXO_CODE");
        assert!(manifest.verify_and_seal_bytes("crypto_server", &elf64));
        assert!(manifest.is_sealed("crypto_server"));
        assert_eq!(manifest.sealed_count(), 1);

        // Identical binary passes subsequent respawn verification.
        assert!(manifest.verify_and_seal_bytes("crypto_server", &elf64));

        // Tampered binary (single bit flip) is strictly rejected!
        let mut tampered = elf64;
        tampered[70] ^= 0x01;
        assert!(!manifest.verify_and_seal_bytes("crypto_server", &tampered));
    }

    #[test]
    fn test_isolation_blake3_checkpoint_and_watchdog_three_strikes() {
        use exo_init_server::{isolation, protocol, watchdog::InitWatchdog};

        let services = [
            Service::new("ipc_router", service_table::IPC_ROUTER_BIN),
            Service::new("memory_server", service_table::MEMORY_SERVER_BIN),
        ];
        services[0].set_pid_at(2, 100);
        services[0].mark_ready();
        services[1].set_pid_at(5, 100);

        let tag1 = isolation::checkpoint_tag(&services);
        let tag1_again = isolation::checkpoint_tag(&services);
        assert_eq!(tag1, tag1_again);
        assert_ne!(tag1, [0u8; 32]);

        // Mutating readiness changes BLAKE3 checkpoint tag.
        services[1].mark_ready();
        let tag2 = isolation::checkpoint_tag(&services);
        assert_ne!(tag1, tag2);

        let iso_rep = isolation::prepare_isolation_reply(&services);
        assert_eq!(iso_rep.status, 0);
        assert_eq!(&iso_rep.data[0..32], &tag2);
        assert_eq!(u32::from_le_bytes(iso_rep.data[32..36].try_into().unwrap()), 2);
        assert_eq!(
            u32::from_le_bytes(iso_rep.data[44..48].try_into().unwrap()),
            protocol::INIT_MSG_PREPARE_ISOLATION_ACK
        );

        // Watchdog 3-strike liveness detection and reset on recovery.
        let mut wd = InitWatchdog::<2>::new();
        assert!(wd.check_with(1, &services[1], |_| false)); // miss 1
        assert_eq!(wd.missed_count(1), 1);
        assert!(wd.check_with(1, &services[1], |_| true)); // alive resets counter
        assert_eq!(wd.missed_count(1), 0);
        assert!(wd.check_with(1, &services[1], |_| false)); // miss 1
        assert!(wd.check_with(1, &services[1], |_| false)); // miss 2
        assert!(!wd.check_with(1, &services[1], |_| false)); // miss 3 -> dead
        wd.observe_stop(1);
        assert_eq!(wd.missed_count(1), 0);
    }

    #[test]
    fn test_init_protocol_authorization_confinement_and_boot_info() {
        use exo_init_server::boot_info::{BootInfo, CapToken, ObjectId, BOOT_INFO_MAGIC, BOOT_INFO_VERSION};
        use exo_init_server::protocol;

        // Authorization matrix across roles and Zero-Trust confinement flags.
        assert_eq!(
            protocol::authorize_request(0, exo_syscall_abi::SVC_INIT_SERVER, 0, protocol::INIT_MSG_COLD_RESPAWN_PHOENIX),
            Ok(())
        );
        assert_eq!(
            protocol::authorize_request(10, exo_syscall_abi::SVC_EXO_SHIELD, 0, protocol::INIT_MSG_RESTART),
            Ok(())
        );
        assert_eq!(
            protocol::authorize_request(10, exo_syscall_abi::SVC_EXO_SHIELD, 0, protocol::INIT_MSG_COLD_RESPAWN_PHOENIX),
            Err(exo_syscall_abi::EPERM)
        );
        assert_eq!(
            protocol::authorize_request(18, exo_syscall_abi::SVC_EXO_COMPOSITOR, 0, protocol::INIT_MSG_POWER_ACTION),
            Ok(())
        );
        assert_eq!(
            protocol::authorize_request(18, exo_syscall_abi::SVC_EXO_COMPOSITOR, 0, protocol::INIT_MSG_STOP),
            Err(exo_syscall_abi::EPERM)
        );
        // Unprivileged caller denied STOP (2) and POWER_ACTION (10).
        assert_eq!(
            protocol::authorize_request(40, exo_syscall_abi::SVC_UNKNOWN, 0, protocol::INIT_MSG_STOP),
            Err(exo_syscall_abi::EPERM)
        );
        assert_eq!(
            protocol::authorize_request(40, exo_syscall_abi::SVC_UNKNOWN, 0, protocol::INIT_MSG_POWER_ACTION),
            Err(exo_syscall_abi::EPERM)
        );
        // Zero-Trust confinement overrides service class.
        assert_eq!(
            protocol::authorize_request(
                18,
                exo_syscall_abi::SVC_EXO_COMPOSITOR,
                exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL,
                protocol::INIT_MSG_HEARTBEAT
            ),
            Err(exo_syscall_abi::EPERM)
        );
        assert_eq!(
            protocol::authorize_request(
                18,
                exo_syscall_abi::SVC_EXO_COMPOSITOR,
                exo_syscall_abi::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
                protocol::INIT_MSG_POWER_ACTION
            ),
            Err(exo_syscall_abi::EPERM)
        );

        // Checked payload parsers reject overflow and truncation.
        assert_eq!(protocol::read_service_name(&[]), None);
        assert_eq!(protocol::read_service_name(&[5, b'a', b'b']), None);
        assert_eq!(protocol::read_service_name(&[4, b't', b'e', b's', b't']), Some(b"test".as_slice()));
        assert_eq!(protocol::read_u64(&[0u8; 8], usize::MAX), Err(exo_syscall_abi::EINVAL));

        // BootInfo strict validation.
        let mut bi = BootInfo {
            magic: BOOT_INFO_MAGIC,
            version: BOOT_INFO_VERSION,
            _pad: [0; 4],
            ipc_broker_cap: CapToken {
                generation: 1,
                object_id: ObjectId([1u8; 32]),
                rights: 0xFF,
                type_id: 1,
                _pad: [0; 2],
            },
            ssr_phys_addr: 0x1000,
            nr_cpus: 2,
            _pad2: [0; 4],
            memory_bitmap_phys: 0x2000,
            memory_bitmap_size: 4096,
            kernel_heap_start: 0xFFFF_8000_0000_0000,
            kernel_heap_end: 0xFFFF_8000_0100_0000,
            reserved: [0; 16],
        };
        assert!(bi.validate());
        bi.reserved[15] = 1;
        assert!(!bi.validate());
        bi.reserved[15] = 0;
        bi.nr_cpus = 0;
        assert!(!bi.validate());
        bi.nr_cpus = 2;
        bi.ipc_broker_cap.object_id = ObjectId([0u8; 32]);
        assert!(!bi.validate());
    }
}

#[cfg(test)]
mod tests_crypto_server {
    use core::sync::atomic::Ordering;
    use exo_crypto_server::dispatch::{self, DispatchHooks, RUNTIME_PID};
    use exo_crypto_server::keystore::{self, KeyType, KEY_SIZE};
    use exo_crypto_server::pki::{
        self, Capabilities, Certificate, CertificateChain, CertificateType, RevocationReason,
    };
    use exo_crypto_server::tls::{self, TlsState};
    use exo_crypto_server::tls_handler::{TLS_OP_COMPLETE_CLIENT, TLS_OP_RESPOND};
    use exo_crypto_server::verify::{
        self, VERIFY_OP_ABORT, VERIFY_OP_BEGIN, VERIFY_OP_FINAL, VERIFY_OP_UPDATE,
    };
    use exo_crypto_server::wire::{
        self, CryptoRequest, CRYPTO_DECRYPT, CRYPTO_DERIVE_KEY, CRYPTO_ENCRYPT, CRYPTO_ERR_ARGS,
        CRYPTO_ERR_AUTH, CRYPTO_ERR_CAP, CRYPTO_ERR_CRYPTO_FAULT, CRYPTO_ERR_KEY_INVALID,
        CRYPTO_HASH, CRYPTO_KEY_REVOKE, CRYPTO_KEY_ROTATE, CRYPTO_OK, CRYPTO_PROTOCOL_VERSION,
        CRYPTO_RANDOM, CRYPTO_REQUEST_PAYLOAD_SIZE, CRYPTO_SIGN, CRYPTO_TLS_CLOSE,
        CRYPTO_TLS_DECRYPT, CRYPTO_TLS_ENCRYPT, CRYPTO_TLS_HANDSHAKE, CRYPTO_TLS_INIT,
        CRYPTO_VERIFY, PHOENIX_WAKE_ENTROPY,
    };
    use exo_crypto_server::xchacha20::{self, NONCE_SIZE, TAG_SIZE};
    use exo_syscall_abi::{
        ExoCapTokenWire, EXO_CAP_RIGHT_IPC_MANAGE, EXO_CAP_RIGHT_IPC_SEND,
        EXO_RESTRICT_NO_RING1_CRITICAL_IPC, EXO_RESTRICT_SANDBOX_FULL,
    };
    use std::sync::Mutex;

    static CRYPTO_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn make_token(oid: u64, rights: u32) -> ExoCapTokenWire {
        let mut tok = ExoCapTokenWire::empty();
        tok.bytes[0..8].copy_from_slice(&oid.to_ne_bytes());
        tok.bytes[8..12].copy_from_slice(&rights.to_ne_bytes());
        tok
    }

    fn make_request(
        sender_pid: u32,
        msg_type: u32,
        token: ExoCapTokenWire,
        payload: &[u8],
    ) -> CryptoRequest {
        let mut req = CryptoRequest {
            sender_pid,
            msg_type,
            reply_endpoint: ((sender_pid as u64) << 32) | 1,
            payload_len: payload.len() as u16,
            version: CRYPTO_PROTOCOL_VERSION,
            flags: 0,
            cap_token: token,
            payload: [0u8; CRYPTO_REQUEST_PAYLOAD_SIZE],
        };
        req.payload[..payload.len()].copy_from_slice(payload);
        req
    }

    fn mock_cap_check_by_rights(
        token: &ExoCapTokenWire,
        required_rights: u32,
        _target_pid: u32,
        _expected_type: u32,
    ) -> i64 {
        if token.is_empty() {
            return -13;
        }
        let granted = u32::from_ne_bytes([
            token.bytes[8],
            token.bytes[9],
            token.bytes[10],
            token.bytes[11],
        ]);
        if (granted & required_rights) == required_rights {
            0
        } else {
            -13
        }
    }

    fn mock_no_restrictions(_pid: u32) -> u32 {
        0
    }

    fn mock_sandboxed_restrictions(_pid: u32) -> u32 {
        EXO_RESTRICT_SANDBOX_FULL
    }

    fn mock_no_ring1_ipc_restrictions(_pid: u32) -> u32 {
        EXO_RESTRICT_NO_RING1_CRITICAL_IPC
    }

    fn mock_failing_random(_buf: &mut [u8]) -> bool {
        false
    }

    const TEST_HOOKS_OK: DispatchHooks = DispatchHooks {
        cap_check: mock_cap_check_by_rights,
        peer_restrictions: mock_no_restrictions,
        peer_identity: |pid| Some(1000 + pid as u64),
        report_theft: |_| {},
        get_random: exo_crypto_server::secure_random,
        get_hw_random: exo_crypto_server::secure_random,
    };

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
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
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

        // Rotation replaces key material in place under the same generation-tagged handle
        assert_eq!(keystore::rotate_key(handle, 42), handle);
        let (rotated, _) = keystore::get_key(handle, 42).expect("rotated fetch");
        assert_ne!(rotated, derived);

        // Revocation shreds key and invalidates handle
        assert!(keystore::revoke_key(handle));
        assert!(keystore::get_key(handle, 42).is_none());
        assert!(!keystore::revoke_key(handle));

        // ABA protection: re-inserting into the recycled slot issues a distinct generation handle
        let mut new_handle = 0;
        for _ in 0..64 {
            let h = keystore::insert_key(&derived, KeyType::Derived, 42);
            if (h & 0xFF) == (handle & 0xFF) {
                new_handle = h;
                break;
            }
            assert!(keystore::revoke_key(h));
        }
        assert_ne!(new_handle, 0);
        assert_ne!(new_handle, handle);
        assert!(keystore::get_key(handle, 42).is_none());
        assert!(keystore::get_key(new_handle, 42).is_some());
        assert!(keystore::revoke_key(new_handle));
    }

    #[test]
    fn test_keystore_per_owner_quota_enforced() {
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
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

    #[test]
    fn test_keystore_owner_zero_isolation_and_atomic_owner_revoke() {
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        keystore::keystore_init();

        let key = [0xA5u8; KEY_SIZE];
        let h_zero = keystore::insert_key(&key, KeyType::Master, 0);
        assert_ne!(h_zero, 0);

        // Owner 0 must NEVER act as a wildcard readable/rotatable/revocable by arbitrary callers
        assert!(keystore::get_key(h_zero, 42).is_none());
        assert_eq!(keystore::rotate_key(h_zero, 42), 0);
        assert!(!keystore::revoke_key_for_owner(h_zero, 42));
        assert!(keystore::get_key(h_zero, 0).is_some());
        assert!(keystore::revoke_key_for_owner(h_zero, 0));
        assert!(keystore::get_key(h_zero, 0).is_none());
    }

    #[test]
    fn test_xchacha20_empty_plaintext_tamper_and_reseed() {
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        xchacha20::xchacha20_init();

        let key = [0x33u8; KEY_SIZE];
        let mut nonce_empty = [0u8; NONCE_SIZE];
        let mut sealed_empty = [0u8; TAG_SIZE];
        let n = xchacha20::xchacha20_seal(&key, &[], b"aad", &mut nonce_empty, &mut sealed_empty);
        assert_eq!(n, TAG_SIZE);

        let mut pt = [0xFFu8; 8];
        // Valid 0-byte plaintext MUST return Some(0), never be confused with auth error
        assert_eq!(
            xchacha20::xchacha20_open(&key, &nonce_empty, &sealed_empty, b"aad", &mut pt),
            Some(0)
        );
        // Wrong AAD MUST fail authentication with None
        assert_eq!(
            xchacha20::xchacha20_open(&key, &nonce_empty, &sealed_empty, b"bad", &mut pt),
            None
        );

        // Non-empty encrypt/decrypt + tamper rejection + post-Phoenix reseed uniqueness
        let msg = b"Exo-OS XChaCha20-Poly1305 AEAD";
        let mut n1 = [0u8; NONCE_SIZE];
        let mut c1 = [0u8; 64];
        let len1 = xchacha20::xchacha20_seal(&key, msg, b"ctx", &mut n1, &mut c1);
        assert_eq!(len1, msg.len() + TAG_SIZE);

        let mut out = [0u8; 64];
        assert_eq!(
            xchacha20::xchacha20_open(&key, &n1, &c1[..len1], b"ctx", &mut out),
            Some(msg.len())
        );
        assert_eq!(&out[..msg.len()], msg);

        let mut tampered = c1;
        tampered[0] ^= 0x01;
        assert_eq!(
            xchacha20::xchacha20_open(&key, &n1, &tampered[..len1], b"ctx", &mut out),
            None
        );
        assert_eq!(&out[..msg.len()], &[0u8; 30]);

        xchacha20::xchacha20_reseed_with_timestamp(0xDEAD_BEEF_CAFE_BABE, 987_654_321);
        let mut n2 = [0u8; NONCE_SIZE];
        let mut c2 = [0u8; 64];
        let len2 = xchacha20::xchacha20_seal(&key, msg, b"ctx", &mut n2, &mut c2);
        assert_eq!(len2, len1);
        assert_ne!(n1, n2);
        assert_ne!(&c1[..len1], &c2[..len2]);
    }

    #[test]
    fn test_wire_request_length_validation_and_wiping() {
        let mut req = make_request(13, CRYPTO_HASH, make_token(7, EXO_CAP_RIGHT_IPC_SEND), b"abcde");
        assert!(!wire::validate_received_request_len(&req, 39));
        assert!(!wire::validate_received_request_len(&req, 44));
        assert!(wire::validate_received_request_len(&req, 45));
        assert!(wire::validate_received_request_len(&req, 240));
        assert!(!wire::validate_received_request_len(&req, 241));

        wire::wipe_crypto_request(&mut req);
        assert_eq!(req.sender_pid, 0);
        assert_eq!(req.payload_len, 0);
        assert!(req.cap_token.is_empty());
        assert!(req.payload.iter().all(|&b| b == 0));

        let mut reply = wire::CryptoReply::new(CRYPTO_OK);
        reply.write_data(b"sensitive-secret");
        wire::wipe_crypto_reply_data(&mut reply);
        assert_eq!(reply.data_len, 0);
        assert!(reply.data.iter().all(|&b| b == 0));
    }

    #[test]
    fn test_dispatch_confinement_sender_pid_stamping_and_random_faults() {
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        RUNTIME_PID.store(10, Ordering::Release);
        keystore::keystore_init();

        let tok = make_token(50, EXO_CAP_RIGHT_IPC_SEND);

        // Zero-Trust confinement blocks sandboxed & NO_RING1_CRITICAL_IPC callers fail-closed
        let hooks_sandbox = DispatchHooks {
            peer_restrictions: mock_sandboxed_restrictions,
            ..TEST_HOOKS_OK
        };
        let r_sb = dispatch::handle_request_with(
            &make_request(13, CRYPTO_HASH, tok, b"hi"),
            &hooks_sandbox,
        );
        assert_eq!(r_sb.status, CRYPTO_ERR_CAP);
        assert_eq!(r_sb.sender_pid, 10);

        let hooks_no_r1 = DispatchHooks {
            peer_restrictions: mock_no_ring1_ipc_restrictions,
            ..TEST_HOOKS_OK
        };
        let r_nr1 = dispatch::handle_request_with(
            &make_request(13, CRYPTO_HASH, tok, b"hi"),
            &hooks_no_r1,
        );
        assert_eq!(r_nr1.status, CRYPTO_ERR_CAP);
        assert_eq!(r_nr1.sender_pid, 10);

        // CRYPTO_RANDOM rejects n == 0 and n > 224 instead of silently clamping
        let r_zero =
            dispatch::handle_request_with(&make_request(13, CRYPTO_RANDOM, tok, &[0]), &TEST_HOOKS_OK);
        assert_eq!(r_zero.status, CRYPTO_ERR_ARGS);
        assert_eq!(r_zero.sender_pid, 10);

        let r_over = dispatch::handle_request_with(
            &make_request(13, CRYPTO_RANDOM, tok, &[225]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_over.status, CRYPTO_ERR_ARGS);

        let r_ok = dispatch::handle_request_with(
            &make_request(13, CRYPTO_RANDOM, tok, &[32]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_ok.status, CRYPTO_OK);
        assert_eq!(r_ok.sender_pid, 10);
        assert_eq!(r_ok.data_len, 32);

        // CSPRNG failure returns CRYPTO_ERR_CRYPTO_FAULT and leaves reply.data zeroed
        let hooks_fail_rng = DispatchHooks {
            get_random: mock_failing_random,
            ..TEST_HOOKS_OK
        };
        let r_fault = dispatch::handle_request_with(
            &make_request(13, CRYPTO_RANDOM, tok, &[32]),
            &hooks_fail_rng,
        );
        assert_eq!(r_fault.status, CRYPTO_ERR_CRYPTO_FAULT);
        assert!(r_fault.data.iter().all(|&b| b == 0));

        // Invalid KeyType byte is rejected strictly with CRYPTO_ERR_ARGS
        let r_bad_kt = dispatch::handle_request_with(
            &make_request(13, CRYPTO_DERIVE_KEY, tok, &[99, 1, 2, 3]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_bad_kt.status, CRYPTO_ERR_ARGS);
    }

    /// The process 13 has these identities, one after the other. 0: it has ended.
    static LIFE_OF_13: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static IN_QUARANTINE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static REPORTED: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

    const HOOKS_WITH_LIVES: DispatchHooks = DispatchHooks {
        peer_identity: |pid| match pid {
            13 => Some(LIFE_OF_13.load(Ordering::Relaxed)).filter(|&life| life != 0),
            pid => Some(1000 + pid as u64),
        },
        peer_restrictions: |pid| if IN_QUARANTINE.load(Ordering::Relaxed) == pid { exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL } else { 0 },
        report_theft: |pid| REPORTED.lock().unwrap().push(pid),
        ..TEST_HOOKS_OK
    };

    /// The number of a process serves again. The next one gets nothing of what the first one had.
    #[test]
    fn a_new_process_does_not_inherit_keys() {
        use exo_crypto_server::wire::{CRYPTO_ERR_BUSY, CRYPTO_ERR_KEY_INVALID, CRYPTO_KEY_REVOKE, CRYPTO_TLS_SERVER_PUBKEY};
        use exo_crypto_server::{owners, tls_server_key};
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        RUNTIME_PID.store(10, Ordering::Release);
        keystore::keystore_init();
        tls::tls_init();
        tls_server_key::revoke_all();
        REPORTED.lock().unwrap().clear();
        IN_QUARANTINE.store(0, Ordering::Relaxed);
        let ask = |pid: u32, what: u32, payload: &[u8]| {
            dispatch::handle_request_with(&make_request(pid, what, make_token(200 + pid as u64, EXO_CAP_RIGHT_IPC_SEND), payload), &HOOKS_WITH_LIVES)
        };
        let encrypt = |pid: u32, handle: u32| {
            let mut payload = handle.to_le_bytes().to_vec();
            payload.extend_from_slice(&[0, 0]);
            ask(pid, CRYPTO_ENCRYPT, &payload).status
        };

        LIFE_OF_13.store(1, Ordering::Relaxed);
        let key = ask(13, CRYPTO_DERIVE_KEY, b"\x01the secret of the first one").key_handle;
        assert_eq!(encrypt(13, key), CRYPTO_OK);
        let server = ask(13, CRYPTO_TLS_SERVER_PUBKEY, b"");
        assert_eq!(server.status, CRYPTO_OK);

        // It ends, and another one has its number. Nobody has cleaned up yet.
        LIFE_OF_13.store(2, Ordering::Relaxed);
        assert_eq!(encrypt(13, key), CRYPTO_ERR_KEY_INVALID);
        assert_eq!(ask(13, CRYPTO_KEY_REVOKE, &key.to_le_bytes()).status, CRYPTO_ERR_KEY_INVALID);
        assert_eq!(*REPORTED.lock().unwrap(), [13, 13], "it used the key of somebody else");
        let other = ask(13, CRYPTO_TLS_SERVER_PUBKEY, b"");
        assert_eq!(other.status, CRYPTO_OK, "the identity of a server that has ended is not kept for ever");
        assert_ne!(other.data[..32], server.data[..32]);
        assert_eq!(keystore::get_stats().active, 0, "the key of the first one is destroyed");

        // Programs that end with all the places in hand do not close the server to the others.
        for life in 10..10 + 64 / 8 {
            LIFE_OF_13.store(life, Ordering::Relaxed);
            (0..8).for_each(|_| assert_eq!(ask(13, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_OK));
        }
        assert_eq!(keystore::get_stats().active, 64);
        LIFE_OF_13.store(0, Ordering::Relaxed);
        assert_eq!(ask(13, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_ERR_CAP, "it has just ended");
        assert_eq!(ask(14, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_OK);
        assert_eq!(keystore::get_stats().active, 1);

        (1..8).for_each(|_| assert_eq!(ask(14, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_OK));
        assert_eq!(ask(14, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_ERR_BUSY, "no more than 8 each");

        // `exo_shield` puts it in quarantine: its keys go, those of the others stay.
        let kept = ask(15, CRYPTO_DERIVE_KEY, b"\x01x").key_handle;
        IN_QUARANTINE.store(14, Ordering::Relaxed);
        assert_eq!(owners::forget_lost(&HOOKS_WITH_LIVES), 8);
        assert_eq!(encrypt(15, kept), CRYPTO_OK);
        IN_QUARANTINE.store(0, Ordering::Relaxed);
        assert_eq!(keystore::get_stats().active, 1);
        assert_eq!(REPORTED.lock().unwrap().len(), 2, "only the thief is reported");
        keystore::keystore_init();
    }

    #[test]
    fn test_dispatch_stable_pid_principal_across_token_refresh_and_zero_len_decrypt() {
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        RUNTIME_PID.store(10, Ordering::Release);
        keystore::keystore_init();
        xchacha20::xchacha20_init();

        // Derive key with token OID 101 as PID 13
        let r_der = dispatch::handle_request_with(
            &make_request(
                13,
                CRYPTO_DERIVE_KEY,
                make_token(101, EXO_CAP_RIGHT_IPC_SEND),
                b"\x01session-seed-material",
            ),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_der.status, CRYPTO_OK);
        let handle = r_der.key_handle;
        assert_ne!(handle, 0);

        // Encrypt 0-byte plaintext with a REFRESHED token OID 102 (same PID 13)
        let mut enc_pay = [0u8; 6];
        enc_pay[0..4].copy_from_slice(&handle.to_le_bytes());
        enc_pay[4..6].copy_from_slice(&0u16.to_le_bytes());
        let r_enc = dispatch::handle_request_with(
            &make_request(
                13,
                CRYPTO_ENCRYPT,
                make_token(102, EXO_CAP_RIGHT_IPC_SEND),
                &enc_pay,
            ),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_enc.status, CRYPTO_OK);
        assert_eq!(r_enc.data_len as usize, NONCE_SIZE + TAG_SIZE);

        // Decrypt 0-byte ciphertext with a THIRD refreshed token OID 103 (same PID 13)
        let mut dec_pay = [0u8; 6 + NONCE_SIZE + TAG_SIZE];
        dec_pay[0..4].copy_from_slice(&handle.to_le_bytes());
        dec_pay[4..6].copy_from_slice(&((NONCE_SIZE + TAG_SIZE) as u16).to_le_bytes());
        dec_pay[6..].copy_from_slice(&r_enc.data[..NONCE_SIZE + TAG_SIZE]);
        let r_dec = dispatch::handle_request_with(
            &make_request(
                13,
                CRYPTO_DECRYPT,
                make_token(103, EXO_CAP_RIGHT_IPC_SEND),
                &dec_pay,
            ),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_dec.status, CRYPTO_OK);
        assert_eq!(r_dec.data_len, 0);

        // Foreign PID 14 cannot decrypt, rotate, or revoke PID 13's key
        let tok_foreign = make_token(104, EXO_CAP_RIGHT_IPC_SEND);
        assert_eq!(
            dispatch::handle_request_with(
                &make_request(14, CRYPTO_DECRYPT, tok_foreign, &dec_pay),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_ERR_KEY_INVALID
        );
        assert_eq!(
            dispatch::handle_request_with(
                &make_request(14, CRYPTO_KEY_ROTATE, tok_foreign, &handle.to_le_bytes()),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_ERR_KEY_INVALID
        );
        assert_eq!(
            dispatch::handle_request_with(
                &make_request(14, CRYPTO_KEY_REVOKE, tok_foreign, &handle.to_le_bytes()),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_ERR_KEY_INVALID
        );

        // Owner PID 13 atomically revokes its key
        assert_eq!(
            dispatch::handle_request_with(
                &make_request(
                    13,
                    CRYPTO_KEY_REVOKE,
                    make_token(105, EXO_CAP_RIGHT_IPC_SEND),
                    &handle.to_le_bytes(),
                ),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_OK
        );
    }

    #[test]
    fn test_dispatch_sign_and_streaming_verify_including_abort_and_expiry() {
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        RUNTIME_PID.store(10, Ordering::Release);
        keystore::keystore_init();
        verify::clear_all_verify_contexts();

        let tok = make_token(200, EXO_CAP_RIGHT_IPC_SEND);
        let r_der = dispatch::handle_request_with(
            &make_request(13, CRYPTO_DERIVE_KEY, tok, b"\x00sign-key-seed"),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_der.status, CRYPTO_OK);
        let key_handle = r_der.key_handle;
        let owner = exo_crypto_server::owners::of_process(13, &TEST_HOOKS_OK).expect("it runs");
        let (seed, _) = keystore::get_key(key_handle, owner).expect("key exists");
        let pubkey = pki::public_key_from_seed(&seed);

        let message = b"ExoShield signed update payload v2";
        let mut sign_pay = [0u8; 6 + 64];
        sign_pay[0..4].copy_from_slice(&key_handle.to_le_bytes());
        sign_pay[4..6].copy_from_slice(&(message.len() as u16).to_le_bytes());
        sign_pay[6..6 + message.len()].copy_from_slice(message);
        let r_sign = dispatch::handle_request_with(
            &make_request(13, CRYPTO_SIGN, tok, &sign_pay[..6 + message.len()]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_sign.status, CRYPTO_OK);
        assert_eq!(r_sign.data_len, 64);
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&r_sign.data[..64]);

        // Valid streaming BEGIN -> UPDATE (2 chunks) -> FINAL
        let mut begin = [0u8; 99];
        begin[0] = VERIFY_OP_BEGIN;
        begin[1..33].copy_from_slice(&pubkey);
        begin[33..97].copy_from_slice(&sig);
        begin[97..99].copy_from_slice(&(message.len() as u16).to_le_bytes());
        let r_beg = dispatch::handle_request_with(
            &make_request(13, CRYPTO_VERIFY, tok, &begin),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_beg.status, CRYPTO_OK);
        let ctx = r_beg.key_handle;

        for chunk in message.chunks(16) {
            let mut upd = [0u8; 7 + 16];
            upd[0] = VERIFY_OP_UPDATE;
            upd[1..5].copy_from_slice(&ctx.to_le_bytes());
            upd[5..7].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
            upd[7..7 + chunk.len()].copy_from_slice(chunk);
            assert_eq!(
                dispatch::handle_request_with(
                    &make_request(13, CRYPTO_VERIFY, tok, &upd[..7 + chunk.len()]),
                    &TEST_HOOKS_OK,
                )
                .status,
                CRYPTO_OK
            );
        }

        let mut fin = [0u8; 5];
        fin[0] = VERIFY_OP_FINAL;
        fin[1..5].copy_from_slice(&ctx.to_le_bytes());
        assert_eq!(
            dispatch::handle_request_with(&make_request(13, CRYPTO_VERIFY, tok, &fin), &TEST_HOOKS_OK)
                .status,
            CRYPTO_OK
        );

        // VERIFY_OP_ABORT frees context and invalidates handle
        let r_beg2 = dispatch::handle_request_with(
            &make_request(13, CRYPTO_VERIFY, tok, &begin),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_beg2.status, CRYPTO_OK);
        let ctx2 = r_beg2.key_handle;
        let mut ab = [0u8; 5];
        ab[0] = VERIFY_OP_ABORT;
        ab[1..5].copy_from_slice(&ctx2.to_le_bytes());
        assert_eq!(
            dispatch::handle_request_with(&make_request(13, CRYPTO_VERIFY, tok, &ab), &TEST_HOOKS_OK)
                .status,
            CRYPTO_OK
        );
        assert_eq!(
            dispatch::handle_request_with(&make_request(13, CRYPTO_VERIFY, tok, &ab), &TEST_HOOKS_OK)
                .status,
            CRYPTO_ERR_ARGS
        );

        // Abandoned BEGIN contexts past timeout are reaped automatically (anti-DoS)
        let mut stale = Vec::new();
        for _ in 0..verify::MAX_VERIFY_PER_OWNER {
            let h = verify::alloc_verify_context(13, pubkey, sig, message.len());
            assert_ne!(h, 0);
            stale.push(h);
        }
        assert_eq!(verify::alloc_verify_context(13, pubkey, sig, message.len()), 0);
        for h in stale {
            assert!(verify::force_expire_context_for_test(h));
        }
        assert_ne!(verify::alloc_verify_context(13, pubkey, sig, message.len()), 0);
        verify::clear_all_verify_contexts();
    }

    #[test]
    fn test_exoipc_kx_complete_client_reachable_anti_replay_and_error_cleanup() {
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        RUNTIME_PID.store(10, Ordering::Release);
        tls::tls_init();

        let tok_c = make_token(301, EXO_CAP_RIGHT_IPC_SEND);
        let tok_s = make_token(302, EXO_CAP_RIGHT_IPC_SEND);

        // 1. Client (PID 13) initiates ExoIPC-KX handshake
        let r_init = dispatch::handle_request_with(
            &make_request(13, CRYPTO_TLS_INIT, tok_c, &15u32.to_le_bytes()),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_init.status, CRYPTO_OK);
        assert_eq!(r_init.data_len, 67);
        let client_handle = r_init.key_handle;
        let client_hello = &r_init.data[..67];

        // 2. Server (PID 15) responds using framed TLS_OP_RESPOND
        let mut resp_pay = [0u8; 7 + 67];
        resp_pay[0] = TLS_OP_RESPOND;
        resp_pay[1..5].copy_from_slice(&13u32.to_le_bytes());
        resp_pay[5..7].copy_from_slice(&67u16.to_le_bytes());
        resp_pay[7..74].copy_from_slice(client_hello);
        let r_resp = dispatch::handle_request_with(
            &make_request(15, CRYPTO_TLS_HANDSHAKE, tok_s, &resp_pay),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_resp.status, CRYPTO_OK);
        assert_eq!(r_resp.data_len, 67);
        let server_handle = r_resp.key_handle;
        let server_hello = &r_resp.data[..67];

        // 3. Client (PID 13) completes handshake via TLS_OP_COMPLETE_CLIENT (74 bytes;
        //    previously intercepted by raw ClientHello check!)
        let mut comp_pay = [0u8; 7 + 67];
        comp_pay[0] = TLS_OP_COMPLETE_CLIENT;
        comp_pay[1..5].copy_from_slice(&client_handle.to_le_bytes());
        comp_pay[5..7].copy_from_slice(&67u16.to_le_bytes());
        comp_pay[7..74].copy_from_slice(server_hello);
        let r_comp = dispatch::handle_request_with(
            &make_request(13, CRYPTO_TLS_HANDSHAKE, tok_c, &comp_pay),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_comp.status, CRYPTO_OK);
        assert_eq!(tls::session_state(client_handle), Some(TlsState::Verified));
        assert_eq!(tls::session_state(server_handle), Some(TlsState::Verified));

        // 4. Client encrypts record -> Server decrypts -> replay rejected!
        let msg = b"ExoIPC-KX protected control frame";
        let mut enc_pay = [0u8; 6 + 64];
        enc_pay[0..4].copy_from_slice(&client_handle.to_le_bytes());
        enc_pay[4..6].copy_from_slice(&(msg.len() as u16).to_le_bytes());
        enc_pay[6..6 + msg.len()].copy_from_slice(msg);
        let r_enc = dispatch::handle_request_with(
            &make_request(13, CRYPTO_TLS_ENCRYPT, tok_c, &enc_pay[..6 + msg.len()]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_enc.status, CRYPTO_OK);
        let wire_len = r_enc.data_len as usize;
        assert_eq!(wire_len, NONCE_SIZE + msg.len() + TAG_SIZE);

        let mut dec_pay = [0u8; 6 + 128];
        dec_pay[0..4].copy_from_slice(&server_handle.to_le_bytes());
        dec_pay[4..6].copy_from_slice(&(wire_len as u16).to_le_bytes());
        dec_pay[6..6 + wire_len].copy_from_slice(&r_enc.data[..wire_len]);
        let r_dec = dispatch::handle_request_with(
            &make_request(15, CRYPTO_TLS_DECRYPT, tok_s, &dec_pay[..6 + wire_len]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_dec.status, CRYPTO_OK);
        assert_eq!(&r_dec.data[..r_dec.data_len as usize], msg);

        // Strict anti-replay: submitting the same record a second time MUST fail
        let r_replay = dispatch::handle_request_with(
            &make_request(15, CRYPTO_TLS_DECRYPT, tok_s, &dec_pay[..6 + wire_len]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_replay.status, CRYPTO_ERR_AUTH);

        // Foreign PID 99 cannot close or use PID 13's session
        let tok_other = make_token(399, EXO_CAP_RIGHT_IPC_SEND);
        assert_eq!(
            dispatch::handle_request_with(
                &make_request(99, CRYPTO_TLS_CLOSE, tok_other, &client_handle.to_le_bytes()),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_ERR_KEY_INVALID
        );

        // Failed handshake cleans up session slot immediately (no ACTIVE_SESSION_COUNT leak)
        let active_before = tls::active_session_count();
        let (bad_h, _) = tls::tls_handshake_initiate(13, 15);
        assert_ne!(bad_h, 0);
        assert_eq!(tls::active_session_count(), active_before + 1);
        let mut bad_server_hello = [0u8; 67];
        bad_server_hello[0] = 2;
        bad_server_hello[1..3].copy_from_slice(&0xE701u16.to_le_bytes());
        // All-zero X25519 public key -> neutral point rejected per RFC 7748 §6
        assert!(!tls::tls_handshake_complete_client(bad_h, 13, &bad_server_hello));
        assert_eq!(tls::active_session_count(), active_before);

        assert_eq!(
            dispatch::handle_request_with(
                &make_request(13, CRYPTO_TLS_CLOSE, tok_c, &client_handle.to_le_bytes()),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_OK
        );
        assert_eq!(
            dispatch::handle_request_with(
                &make_request(15, CRYPTO_TLS_CLOSE, tok_s, &server_handle.to_le_bytes()),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_OK
        );
    }

    #[test]
    fn test_dispatch_phoenix_wake_entropy_auth_and_full_teardown() {
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        RUNTIME_PID.store(10, Ordering::Release);
        keystore::keystore_init();
        tls::tls_init();
        verify::clear_all_verify_contexts();

        let user_tok = make_token(400, EXO_CAP_RIGHT_IPC_SEND);
        let kernel_tok = make_token(401, EXO_CAP_RIGHT_IPC_SEND | EXO_CAP_RIGHT_IPC_MANAGE);

        // Populate pre-Phoenix keystore key, ExoIPC-KX session, and verify context
        let key_h = keystore::insert_key(&[0x77u8; KEY_SIZE], KeyType::Encryption, 13);
        let (sess_h, _) = tls::tls_handshake_initiate(13, 15);
        let ver_h = verify::alloc_verify_context(13, [0x11u8; 32], [0x22u8; 64], 32);
        assert_ne!(key_h, 0);
        assert_ne!(sess_h, 0);
        assert_ne!(ver_h, 0);

        let mut wake_pay = [0u8; 16];
        wake_pay[0..8].copy_from_slice(&0xCAFE_BABE_1234_5678u64.to_le_bytes());
        wake_pay[8..16].copy_from_slice(&0x0000_0001_0000_0042u64.to_le_bytes());

        // Reject non-kernel sender_pid, missing IPC_MANAGE, and empty payload (no cap_token fallback)
        assert_eq!(
            dispatch::handle_request_with(
                &make_request(13, PHOENIX_WAKE_ENTROPY, kernel_tok, &wake_pay),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_ERR_CAP
        );
        assert_eq!(
            dispatch::handle_request_with(
                &make_request(0, PHOENIX_WAKE_ENTROPY, user_tok, &wake_pay),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_ERR_CAP
        );
        let mut empty_wake = make_request(0, PHOENIX_WAKE_ENTROPY, kernel_tok, &[]);
        empty_wake.reply_endpoint = 0;
        assert_eq!(
            dispatch::handle_request_with(&empty_wake, &TEST_HOOKS_OK).status,
            CRYPTO_ERR_ARGS
        );

        // Valid Ring 0 authenticated wake tears down ALL pre-Phoenix state
        let r_wake = dispatch::handle_request_with(
            &make_request(0, PHOENIX_WAKE_ENTROPY, kernel_tok, &wake_pay),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_wake.status, CRYPTO_OK);
        assert_eq!(r_wake.data_len, 8);
        assert!(keystore::get_key(key_h, 13).is_none());
        assert_eq!(tls::active_session_count(), 0);
        assert!(!verify::append_verify_context(ver_h, 13, b"x"));
    }

    #[test]
    fn test_pki_root_forgery_rejected_chain_validation_and_crl_no_hole_skip() {
        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        pki::pki_init();
        let trusted_root = pki::root_certificate().expect("PKI initialized");
        assert!(pki::verify_certificate(&trusted_root));

        // Attacker crafts a self-signed CertificateType::Root with their own keypair -> MUST FAIL
        let attacker_priv = [0x42u8; 32];
        let mut forged_root = Certificate::empty();
        forged_root.cert_id = [0x99u8; pki::CERT_ID_SIZE];
        forged_root.issuer_id = [0u8; pki::CERT_ID_SIZE];
        forged_root.subject_id = [0x99u8; pki::CERT_ID_SIZE];
        forged_root.public_key = pki::public_key_from_seed(&attacker_priv);
        forged_root.not_before_tsc = trusted_root.not_before_tsc;
        forged_root.not_after_tsc = trusted_root.not_after_tsc;
        forged_root.cert_type = CertificateType::Root as u8;
        forged_root.capabilities = Capabilities::SIGN_CERTIFICATES;
        forged_root.serial = 9999;
        let mut tbs = [0u8; 256];
        let tbs_len = pki::certificate_message(&forged_root, &mut tbs);
        forged_root.signature = pki::sign_data(&attacker_priv, &tbs[..tbs_len]);

        assert!(!pki::verify_certificate(&forged_root));
        assert!(!pki::register_certificate(&forged_root));

        // Legitimate Root -> Intermediate -> Leaf chain validates cleanly
        let inter_priv = [0x24u8; 32];
        let mut inter = Certificate::empty();
        inter.cert_id = [1u8; pki::CERT_ID_SIZE];
        inter.issuer_id = trusted_root.subject_id;
        inter.subject_id = [1u8; pki::CERT_ID_SIZE];
        inter.public_key = pki::public_key_from_seed(&inter_priv);
        inter.not_before_tsc = trusted_root.not_before_tsc;
        inter.not_after_tsc = trusted_root.not_after_tsc;
        inter.cert_type = CertificateType::Intermediate as u8;
        inter.capabilities = Capabilities::SIGN_CERTIFICATES;
        inter.serial = 100;
        let inter_len = pki::certificate_message(&inter, &mut tbs);
        inter.signature = pki::root_sign(&tbs[..inter_len]).expect("root sign");

        let leaf_priv = [0x36u8; 32];
        let mut leaf = Certificate::empty();
        leaf.cert_id = [2u8; pki::CERT_ID_SIZE];
        leaf.issuer_id = inter.subject_id;
        leaf.subject_id = [2u8; pki::CERT_ID_SIZE];
        leaf.public_key = pki::public_key_from_seed(&leaf_priv);
        leaf.not_before_tsc = trusted_root.not_before_tsc;
        leaf.not_after_tsc = trusted_root.not_after_tsc;
        leaf.cert_type = CertificateType::Leaf as u8;
        leaf.capabilities = Capabilities::CRYPTO_ENCRYPT;
        leaf.serial = 200;
        let leaf_len = pki::certificate_message(&leaf, &mut tbs);
        leaf.signature = pki::sign_data(&inter_priv, &tbs[..leaf_len]);

        let mut chain = CertificateChain::new();
        assert!(chain.add(leaf));
        assert!(chain.add(inter));
        assert!(chain.add(trusted_root));
        assert!(pki::validate_chain(&chain));

        // Forged chain anchored at attacker root MUST FAIL
        let mut forged_chain = CertificateChain::new();
        assert!(forged_chain.add(forged_root));
        assert!(!pki::validate_chain(&forged_chain));

        // CRL hole-skipping regression: unrevoking an earlier slot must NOT hide later active revocations
        assert!(pki::revoke_certificate(7001, RevocationReason::KeyCompromise));
        assert!(pki::revoke_certificate(7002, RevocationReason::KeyCompromise));
        assert!(pki::unrevoke_certificate(7001));
        assert!(!pki::is_revoked(7001));
        assert!(pki::is_revoked(7002));
        assert!(pki::unrevoke_certificate(7002));
        assert!(!pki::is_revoked(7002));
    }

    fn tls13_server_cv_message(hash_len: usize) -> Vec<u8> {
        let mut msg = vec![0x20u8; 64];
        msg.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
        msg.extend((0..hash_len).map(|i| i as u8));
        msg
    }

    #[test]
    fn test_tls_server_key_signs_only_certificate_verify_for_its_owner() {
        use ed25519_dalek::{Signature, Verifier, VerifyingKey};
        use exo_crypto_server::tls_server_key;
        use exo_crypto_server::wire::{
            CRYPTO_KEY_REVOKE_OWNER, CRYPTO_TLS_SERVER_PUBKEY, CRYPTO_TLS_SERVER_SIGN,
        };

        let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
        RUNTIME_PID.store(10, Ordering::Release);
        let _ = tls_server_key::revoke_all();
        let tok = make_token(301, EXO_CAP_RIGHT_IPC_SEND);

        // Without hardware entropy the key is never created.
        let hooks_no_hw = DispatchHooks {
            get_hw_random: mock_failing_random,
            ..TEST_HOOKS_OK
        };
        let r = dispatch::handle_request_with(
            &make_request(21, CRYPTO_TLS_SERVER_PUBKEY, tok, &[]),
            &hooks_no_hw,
        );
        assert_eq!(r.status, CRYPTO_ERR_CRYPTO_FAULT);
        let cv = tls13_server_cv_message(32);
        let r = dispatch::handle_request_with(
            &make_request(21, CRYPTO_TLS_SERVER_SIGN, tok, &cv),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r.status, CRYPTO_ERR_KEY_INVALID);

        // The first caller creates and owns the key; asking again returns the same key.
        let r_pk = dispatch::handle_request_with(
            &make_request(21, CRYPTO_TLS_SERVER_PUBKEY, tok, &[]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_pk.status, CRYPTO_OK);
        assert_eq!(r_pk.data_len, 32);
        let mut pk = [0u8; 32];
        pk.copy_from_slice(&r_pk.data[..32]);
        let r_pk2 = dispatch::handle_request_with(
            &make_request(21, CRYPTO_TLS_SERVER_PUBKEY, tok, &[]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(&r_pk2.data[..32], &pk);
        let vk = VerifyingKey::from_bytes(&pk).unwrap();

        // SHA-256 and SHA-384 CertificateVerify inputs are signed and verify.
        for hash_len in [32usize, 48] {
            let msg = tls13_server_cv_message(hash_len);
            let r = dispatch::handle_request_with(
                &make_request(21, CRYPTO_TLS_SERVER_SIGN, tok, &msg),
                &TEST_HOOKS_OK,
            );
            assert_eq!(r.status, CRYPTO_OK);
            assert_eq!(r.data_len, 64);
            let mut sig = [0u8; 64];
            sig.copy_from_slice(&r.data[..64]);
            assert!(vk.verify(&msg, &Signature::from_bytes(&sig)).is_ok());
        }

        // Anything else is refused: arbitrary data, the client context, bad hash sizes.
        let mut client_cv = vec![0x20u8; 64];
        client_cv.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
        client_cv.extend_from_slice(&[7u8; 32]);
        let mut bad_pad = tls13_server_cv_message(32);
        bad_pad[3] = 0x21;
        let not_cv: [&[u8]; 5] = [
            b"please sign this firmware image",
            &client_cv,
            &bad_pad,
            &tls13_server_cv_message(31),
            &tls13_server_cv_message(64),
        ];
        for msg in not_cv {
            let r = dispatch::handle_request_with(
                &make_request(21, CRYPTO_TLS_SERVER_SIGN, tok, msg),
                &TEST_HOOKS_OK,
            );
            assert_eq!(r.status, CRYPTO_ERR_ARGS);
            assert_eq!(r.data_len, 0);
        }

        // Another process can neither read nor use the key.
        let tok_other = make_token(302, EXO_CAP_RIGHT_IPC_SEND);
        let r = dispatch::handle_request_with(
            &make_request(22, CRYPTO_TLS_SERVER_PUBKEY, tok_other, &[]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r.status, CRYPTO_ERR_KEY_INVALID);
        let r = dispatch::handle_request_with(
            &make_request(22, CRYPTO_TLS_SERVER_SIGN, tok_other, &cv),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r.status, CRYPTO_ERR_KEY_INVALID);

        // No capability, no key.
        let r = dispatch::handle_request_with(
            &make_request(21, CRYPTO_TLS_SERVER_SIGN, ExoCapTokenWire::empty(), &cv),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r.status, CRYPTO_ERR_CAP);

        // Revoking the owner's keys shreds the server key; the next key is a new one.
        let r = dispatch::handle_request_with(
            &make_request(21, CRYPTO_KEY_REVOKE_OWNER, tok, &[]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r.status, CRYPTO_OK);
        let r = dispatch::handle_request_with(
            &make_request(21, CRYPTO_TLS_SERVER_SIGN, tok, &cv),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r.status, CRYPTO_ERR_KEY_INVALID);
        let r_new = dispatch::handle_request_with(
            &make_request(22, CRYPTO_TLS_SERVER_PUBKEY, tok_other, &[]),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r_new.status, CRYPTO_OK);
        assert_ne!(&r_new.data[..32], &pk);
        let _ = tls_server_key::revoke_all();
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

#[cfg(test)]
mod tests_memory_server {
    use exo_memory_server::allocator::{QuotaTable, DEFAULT_LIMIT_BYTES, MAX_QUOTA_ENTRIES};
    use exo_memory_server::dispatch_request_with;
    use exo_memory_server::ipc_bridge::{
        MEMORY_MSG_ALLOC, MEMORY_MSG_CLEANUP_PID, MEMORY_MSG_FREE, MEMORY_MSG_HEARTBEAT,
        MEMORY_MSG_PROTECT, MEMORY_MSG_QUERY, MEMORY_MSG_QUOTA_QUERY, MEMORY_MSG_QUOTA_SET,
        MEMORY_MSG_SHM_ATTACH, MEMORY_MSG_SHM_CREATE, MEMORY_MSG_SHM_DESTROY, MEMORY_MSG_STATS,
        SERVER_ENDPOINT_ID,
    };
    use exo_memory_server::mmap_service::{MemoryOps, MemoryService, PAGE_SIZE};

    struct MockMemoryOps {
        next_addr: u64,
        mapped: Vec<(u32, u64, u64, u32, u64)>,
        unmapped: Vec<(u32, u64, u64)>,
        protected: Vec<(u32, u64, u64, u32)>,
        shared: Vec<(u32, u64, u32, u64, u32, u64)>,
        fail_munmap_pid: Option<(u32, i64)>,
        fail_mprotect_pid: Option<(u32, i64)>,
    }

    impl MockMemoryOps {
        fn new() -> Self {
            Self {
                next_addr: 0x1000_0000,
                mapped: Vec::new(),
                unmapped: Vec::new(),
                protected: Vec::new(),
                shared: Vec::new(),
                fail_munmap_pid: None,
                fail_mprotect_pid: None,
            }
        }
    }

    impl MemoryOps for MockMemoryOps {
        fn map_pid(&mut self, target_pid: u32, _hint: u64, len: u64, prot: u32, flags: u64) -> i64 {
            let addr = self.next_addr;
            self.next_addr += len.max(PAGE_SIZE) + PAGE_SIZE;
            self.mapped.push((target_pid, addr, len, prot, flags));
            addr as i64
        }

        fn munmap_pid(&mut self, target_pid: u32, addr: u64, len: u64) -> i64 {
            self.unmapped.push((target_pid, addr, len));
            if let Some((pid, err)) = self.fail_munmap_pid {
                if pid == target_pid {
                    return err;
                }
            }
            0
        }

        fn mprotect_pid(&mut self, target_pid: u32, addr: u64, len: u64, prot: u32) -> i64 {
            self.protected.push((target_pid, addr, len, prot));
            if let Some((pid, err)) = self.fail_mprotect_pid {
                if pid == target_pid {
                    return err;
                }
            }
            0
        }

        fn share_range(
            &mut self,
            src_pid: u32,
            src_addr: u64,
            dst_pid: u32,
            len: u64,
            prot: u32,
            dst_hint: u64,
        ) -> i64 {
            let addr = if dst_hint != 0 {
                dst_hint
            } else {
                let a = self.next_addr;
                self.next_addr += len.max(PAGE_SIZE) + PAGE_SIZE;
                a
            };
            self.shared
                .push((src_pid, src_addr, dst_pid, len, prot, addr));
            addr as i64
        }
    }

    fn alloc_payload(size: u64, prot: u32, flags: u32) -> [u8; 16] {
        let mut p = [0u8; 16];
        p[0..8].copy_from_slice(&size.to_le_bytes());
        p[8..12].copy_from_slice(&prot.to_le_bytes());
        p[12..16].copy_from_slice(&flags.to_le_bytes());
        p
    }

    fn shm_create_payload(size: u64, prot: u32, flags: u32, allowed_pid: u32) -> [u8; 20] {
        let mut p = [0u8; 20];
        p[0..8].copy_from_slice(&size.to_le_bytes());
        p[8..12].copy_from_slice(&prot.to_le_bytes());
        p[12..16].copy_from_slice(&flags.to_le_bytes());
        p[16..20].copy_from_slice(&allowed_pid.to_le_bytes());
        p
    }

    #[test]
    fn test_quota_table_rejects_pid0_and_reclaims_default_slots() {
        let mut q = QuotaTable::new();
        assert_eq!(q.reserve(0, PAGE_SIZE), Err(exo_syscall_abi::EINVAL));
        assert_eq!(q.set_limit(0, PAGE_SIZE), Err(exo_syscall_abi::EINVAL));
        assert_eq!(q.snapshot(0), Err(exo_syscall_abi::EINVAL));

        // Custom limit pins a slot; resetting unused PID back to default reclaims it.
        q.set_limit(42, 64 * PAGE_SIZE).unwrap();
        assert_eq!(q.active_entries(), 1);
        q.set_limit(42, DEFAULT_LIMIT_BYTES).unwrap();
        assert_eq!(q.active_entries(), 0);

        // Filling all 64 slots enforces ENOSPC; remove_pid frees idle custom-limit slots.
        for pid in 10u32..(10 + MAX_QUOTA_ENTRIES as u32) {
            q.set_limit(pid, 8 * PAGE_SIZE).unwrap();
        }
        assert_eq!(q.set_limit(999, 8 * PAGE_SIZE), Err(exo_syscall_abi::ENOSPC));
        assert!(q.remove_pid(10));
        assert!(q.set_limit(999, 8 * PAGE_SIZE).is_ok());
    }

    #[test]
    fn test_memory_server_confinement_wx_and_flag_smuggling_denied() {
        let mut svc = MemoryService::new();
        let mut ops = MockMemoryOps::new();
        let rw = (exo_syscall_abi::PROT_READ | exo_syscall_abi::PROT_WRITE) as u32;
        let ok_p = alloc_payload(PAGE_SIZE, rw, 0);

        // sender_pid == 0 rejected globally (including heartbeat and SHM create).
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 0, exo_syscall_abi::SVC_UNKNOWN, 0, 5, MEMORY_MSG_HEARTBEAT, &[]).status,
            exo_syscall_abi::EACCES
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 0, exo_syscall_abi::SVC_UNKNOWN, 0, 5, MEMORY_MSG_SHM_CREATE, &ok_p).status,
            exo_syscall_abi::EACCES
        );

        // SANDBOX_FULL denied everywhere; NO_RING1_CRITICAL_IPC denied on non-heartbeat ops.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                20,
                exo_syscall_abi::SVC_UNKNOWN,
                exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL,
                5,
                MEMORY_MSG_HEARTBEAT,
                &[]
            )
            .status,
            exo_syscall_abi::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                20,
                exo_syscall_abi::SVC_UNKNOWN,
                exo_syscall_abi::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
                5,
                MEMORY_MSG_ALLOC,
                &ok_p
            )
            .status,
            exo_syscall_abi::EPERM
        );

        // W^X: PROT_EXEC is strictly denied with EPERM on alloc and protect.
        let rwx = (exo_syscall_abi::PROT_READ
            | exo_syscall_abi::PROT_WRITE
            | exo_syscall_abi::PROT_EXEC) as u32;
        let exec_p = alloc_payload(PAGE_SIZE, rwx, 0);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &exec_p).status,
            exo_syscall_abi::EPERM
        );
        // Unknown prot bits rejected with EINVAL.
        let bad_prot = alloc_payload(PAGE_SIZE, 0x8000, 0);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &bad_prot).status,
            exo_syscall_abi::EINVAL
        );

        // Flag smuggling: passing MAP_SHARED or MAP_FIXED into Private alloc is rejected!
        let smuggle_shared = alloc_payload(PAGE_SIZE, rw, exo_syscall_abi::MAP_SHARED as u32);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &smuggle_shared).status,
            exo_syscall_abi::EINVAL
        );
        let smuggle_fixed = alloc_payload(PAGE_SIZE, rw, exo_syscall_abi::MAP_FIXED as u32);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &smuggle_fixed).status,
            exo_syscall_abi::EINVAL
        );
        assert!(ops.mapped.is_empty(), "denied requests must never invoke map_pid");
    }

    #[test]
    fn test_memory_server_shm_acl_multi_mprotect_rollback_and_peer_query() {
        let mut svc = MemoryService::new();
        svc.seed_entropy(0xCAFE_BABE_1234_5678);
        let mut ops = MockMemoryOps::new();
        let rw = (exo_syscall_abi::PROT_READ | exo_syscall_abi::PROT_WRITE) as u32;
        let ro = exo_syscall_abi::PROT_READ as u32;

        // Owner PID 10 creates 2-page SHM allowing peer PID 20.
        let create_p = shm_create_payload(PAGE_SIZE + 1, rw, 0, 20);
        let rep = dispatch_request_with(
            &mut svc,
            &mut ops,
            10,
            exo_syscall_abi::SVC_FB_SERVER,
            0,
            5,
            MEMORY_MSG_SHM_CREATE,
            &create_p,
        );
        assert_eq!(rep.status, 0);
        let handle = rep.handle;
        let owner_addr = rep.value0;
        assert_eq!(rep.value1, 2 * PAGE_SIZE);
        assert_eq!(ops.mapped[0].4, exo_syscall_abi::MAP_SHARED | exo_syscall_abi::MAP_ANONYMOUS);

        // Unauthorized PID 30 cannot attach or query even with the valid handle.
        let handle_p = handle.to_le_bytes();
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 30, exo_syscall_abi::SVC_UNKNOWN, 0, 5, MEMORY_MSG_SHM_ATTACH, &handle_p).status,
            exo_syscall_abi::EACCES
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 30, exo_syscall_abi::SVC_UNKNOWN, 0, 5, MEMORY_MSG_QUERY, &handle_p).status,
            exo_syscall_abi::EACCES
        );

        // Unaligned hint_addr is rejected.
        let mut bad_attach = [0u8; 16];
        bad_attach[0..8].copy_from_slice(&handle.to_le_bytes());
        bad_attach[8..16].copy_from_slice(&0x1234u64.to_le_bytes());
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_EXO_COMPOSITOR, 0, 5, MEMORY_MSG_SHM_ATTACH, &bad_attach).status,
            exo_syscall_abi::EINVAL
        );

        // Authorized peer PID 20 attaches and gets its own mapped_addr.
        let att_rep = dispatch_request_with(
            &mut svc,
            &mut ops,
            20,
            exo_syscall_abi::SVC_EXO_COMPOSITOR,
            0,
            5,
            MEMORY_MSG_SHM_ATTACH,
            &handle_p,
        );
        assert_eq!(att_rep.status, 0);
        let peer_addr = att_rep.value0;
        assert_ne!(peer_addr, owner_addr);

        // Attached peer PID 20 can QUERY and receives its OWN mapped_addr (not owner_addr).
        let q_peer = dispatch_request_with(
            &mut svc,
            &mut ops,
            20,
            exo_syscall_abi::SVC_EXO_COMPOSITOR,
            0,
            5,
            MEMORY_MSG_QUERY,
            &handle_p,
        );
        assert_eq!(q_peer.status, 0);
        assert_eq!(q_peer.value0, peer_addr);

        // mprotect on Shared region updates ALL active attachments; if peer 20 fails,
        // owner 10 is rolled back to old `rw` and `region.prot` stays `rw`.
        let mut prot_ro = [0u8; 12];
        prot_ro[0..8].copy_from_slice(&handle.to_le_bytes());
        prot_ro[8..12].copy_from_slice(&ro.to_le_bytes());
        ops.fail_mprotect_pid = Some((20, exo_syscall_abi::EFAULT));
        let fail_p = dispatch_request_with(
            &mut svc,
            &mut ops,
            10,
            exo_syscall_abi::SVC_FB_SERVER,
            0,
            5,
            MEMORY_MSG_PROTECT,
            &prot_ro,
        );
        assert_eq!(fail_p.status, exo_syscall_abi::EFAULT);
        // Verify rollback restored `rw` on owner PID 10.
        assert_eq!(ops.protected.last().copied(), Some((10, owner_addr, 2 * PAGE_SIZE, rw)));

        // Succeeding mprotect updates both owner 10 and peer 20.
        ops.fail_mprotect_pid = None;
        ops.protected.clear();
        let ok_prot = dispatch_request_with(
            &mut svc,
            &mut ops,
            10,
            exo_syscall_abi::SVC_FB_SERVER,
            0,
            5,
            MEMORY_MSG_PROTECT,
            &prot_ro,
        );
        assert_eq!(ok_prot.status, 0);
        assert_eq!(ops.protected.len(), 2);
        assert!(ops.protected.contains(&(10, owner_addr, 2 * PAGE_SIZE, ro)));
        assert!(ops.protected.contains(&(20, peer_addr, 2 * PAGE_SIZE, ro)));

        // Owner detaches first (SHM stays alive for peer 20); subsequent mprotect
        // must ONLY touch peer 20, NEVER owner 10's already-unmapped address!
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 10, exo_syscall_abi::SVC_FB_SERVER, 0, 5, MEMORY_MSG_SHM_DESTROY, &handle_p).status,
            0
        );
        ops.protected.clear();
        let mut prot_rw = [0u8; 12];
        prot_rw[0..8].copy_from_slice(&handle.to_le_bytes());
        prot_rw[8..12].copy_from_slice(&rw.to_le_bytes());
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 10, exo_syscall_abi::SVC_FB_SERVER, 0, 5, MEMORY_MSG_PROTECT, &prot_rw).status,
            0
        );
        assert_eq!(ops.protected, vec![(20, peer_addr, 2 * PAGE_SIZE, rw)]);

        // Owner calling FREE while peer 20 is still attached gets EBUSY;
        // init_server (PID 1) CAN force-free the shared region and release quota.
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 10, exo_syscall_abi::SVC_FB_SERVER, 0, 5, MEMORY_MSG_FREE, &handle_p).status,
            exo_syscall_abi::EBUSY
        );
        let init_free = dispatch_request_with(
            &mut svc,
            &mut ops,
            1,
            exo_syscall_abi::SVC_INIT_SERVER,
            0,
            5,
            MEMORY_MSG_FREE,
            &handle_p,
        );
        assert_eq!(init_free.status, 0);
        assert_eq!(init_free.value1, 0); // owner quota back to 0
        assert_eq!(svc.stats_snapshot().active_regions, 0);
    }

    #[test]
    fn test_memory_server_dead_pid_free_cleanup_pid_and_stats() {
        let mut svc = MemoryService::new();
        let mut ops = MockMemoryOps::new();
        let rw = (exo_syscall_abi::PROT_READ | exo_syscall_abi::PROT_WRITE) as u32;

        // PID 1 sets custom quota for PID 55.
        let mut qset = [0u8; 16];
        qset[0..4].copy_from_slice(&55u32.to_le_bytes());
        qset[8..16].copy_from_slice(&(16 * PAGE_SIZE).to_le_bytes());
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 1, exo_syscall_abi::SVC_INIT_SERVER, 0, 5, MEMORY_MSG_QUOTA_SET, &qset).status,
            0
        );

        // PID 55 allocates two private regions + one SHM shared with PID 66.
        let p_priv = alloc_payload(2 * PAGE_SIZE, rw, 0);
        let r1 = dispatch_request_with(&mut svc, &mut ops, 55, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &p_priv);
        let r2 = dispatch_request_with(&mut svc, &mut ops, 55, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &p_priv);
        assert_eq!(r1.status, 0);
        assert_eq!(r2.status, 0);
        let shm_p = shm_create_payload(4 * PAGE_SIZE, rw, 0, 66);
        let r_shm = dispatch_request_with(&mut svc, &mut ops, 55, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_SHM_CREATE, &shm_p);
        assert_eq!(r_shm.status, 0);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_SHM_ATTACH, &r_shm.handle.to_le_bytes()).status,
            0
        );

        // Even if PID 55 already exited in the kernel (munmap returns ENOENT), init_server
        // calling FREE on r1 must succeed and NOT leak the slot or quota.
        ops.fail_munmap_pid = Some((55, exo_syscall_abi::ENOENT));
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 1, exo_syscall_abi::SVC_INIT_SERVER, 0, 5, MEMORY_MSG_FREE, &r1.handle.to_le_bytes()).status,
            0
        );

        // Non-supervisor cannot call CLEANUP_PID.
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_CLEANUP_PID, &55u32.to_le_bytes()).status,
            exo_syscall_abi::EPERM
        );

        // ExoShield (supervisor) cleans up dead PID 55: frees r2 (2 pages), detaches 55 from SHM,
        // revokes further attachments while PID 66 drains.
        let clean55 = dispatch_request_with(
            &mut svc,
            &mut ops,
            10,
            exo_syscall_abi::SVC_EXO_SHIELD,
            0,
            5,
            MEMORY_MSG_CLEANUP_PID,
            &55u32.to_le_bytes(),
        );
        assert_eq!(clean55.status, 0);
        assert_eq!(clean55.value0, 1); // 1 private region freed
        assert_eq!(clean55.value1, 1); // 1 SHM attachment detached
        assert_eq!(clean55.flags, 2 * PAGE_SIZE);

        // When PID 66 finishes and detaches from the SHM, the region is destroyed AND
        // exited owner PID 55's custom quota slot is reclaimed!
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_SHM_DESTROY, &r_shm.handle.to_le_bytes()).status,
            0
        );
        assert_eq!(svc.stats_snapshot().active_regions, 0);
        assert_eq!(svc.stats_snapshot().tracked_pids, 0);

        // Quota query returns default after reclamation; STATS restricted to authorized callers.
        let qq = dispatch_request_with(&mut svc, &mut ops, 1, exo_syscall_abi::SVC_INIT_SERVER, 0, 5, MEMORY_MSG_QUOTA_QUERY, &55u32.to_le_bytes());
        assert_eq!(qq.status, 0);
        assert_eq!(qq.value0, 0);
        assert_eq!(qq.value1, DEFAULT_LIMIT_BYTES);

        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_STATS, &[]).status,
            exo_syscall_abi::EPERM
        );
        let st = dispatch_request_with(&mut svc, &mut ops, 1, exo_syscall_abi::SVC_INIT_SERVER, 0, 5, MEMORY_MSG_STATS, &[]);
        assert_eq!(st.status, 0);
        assert_eq!(st.handle, 0); // total_allocated_bytes
        assert_eq!(st.value1, 3); // total_allocs

        // Heartbeat returns router/self PID and SERVER_ENDPOINT_ID (5).
        let hb = dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_HEARTBEAT, &[]);
        assert_eq!(hb.status, 0);
        assert_eq!(hb.handle, 5);
        assert_eq!(hb.value0, SERVER_ENDPOINT_ID);
    }
}

#[cfg(test)]
mod tests_exo_shield_hardening {
    use exo_shield::{behavioral, engine, forensics, hooks, ipc_gate, ml, network, sandbox, signatures};
    use std::sync::Mutex;

    static HARDEN_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_ipc_gate_fail_closed_parsing_rate_limit_and_audit() {
        let _g = HARDEN_LOCK.lock().unwrap();
        ipc_gate::policy_init();
        ipc_gate::audit_init();

        const SCAN_REQUEST: u32 = 0;
        const EVENT_REPORT: u32 = 1;
        const QUARANTINE_CMD: u32 = 2;
        const THREAT_QUERY: u32 = 3;
        const SHIELD_ERR_ARGS: u32 = 1;
        const SHIELD_ERR_BUSY: u32 = 2;

        // Truncated payloads and target_pid == 0 must fail closed as Malformed (SHIELD_ERR_ARGS).
        let trunc_scan = ipc_gate::authorize_ipc_request(42, SCAN_REQUEST, &[1, 2], |_| true);
        assert_eq!(trunc_scan.err_status, Some(SHIELD_ERR_ARGS));
        let pid0_scan = ipc_gate::authorize_ipc_request(42, SCAN_REQUEST, &[0, 0, 0, 0], |_| true);
        assert_eq!(pid0_scan.err_status, Some(SHIELD_ERR_ARGS));
        let pid0_event = ipc_gate::authorize_ipc_request(42, EVENT_REPORT, &[0, 0, 0, 0], |_| true);
        assert_eq!(pid0_event.err_status, Some(SHIELD_ERR_ARGS));
        let pid0_query = ipc_gate::authorize_ipc_request(42, THREAT_QUERY, &[1, 0, 0, 0, 0], |_| true);
        assert_eq!(pid0_query.err_status, Some(SHIELD_ERR_ARGS));

        // Privileged capability path is still rate-limited (200/window); 201st returns SHIELD_ERR_BUSY.
        let mut cap_payload = [0u8; 192];
        cap_payload[172..192].fill(0x77);
        for i in 0..200 {
            let dec = ipc_gate::authorize_ipc_request(77, QUARANTINE_CMD, &cap_payload, |_| true);
            assert_eq!(dec.err_status, None, "privileged req {} should pass", i);
        }
        let limited = ipc_gate::authorize_ipc_request(77, QUARANTINE_CMD, &cap_payload, |_| true);
        assert_eq!(limited.err_status, Some(SHIELD_ERR_BUSY));

        // Audit: msg_type == 0 (SCAN_REQUEST) is filterable, self-IPC is not double-counted,
        // rate-limited events (result == 2) are counted, and export produces exact 40-byte LE entries.
        ipc_gate::record_audit(ipc_gate::AuditEntry {
            src_pid: 50,
            dst_pid: 50,
            msg_type: 0,
            action: 0,
            rule_id: 1,
            reply_nonce: 0,
            result: 0,
            _pad: [0; 2],
            timestamp: 1000,
        });
        ipc_gate::record_audit(ipc_gate::AuditEntry {
            src_pid: 50,
            dst_pid: 10,
            msg_type: 2,
            action: 2,
            rule_id: 2,
            reply_nonce: 0,
            result: 2,
            _pad: [0; 2],
            timestamp: 2000,
        });
        let mut by_pid = [ipc_gate::AuditEntry::empty(); 8];
        assert_eq!(ipc_gate::query_audit(50, &mut by_pid).written, 2);
        let filter_scan = ipc_gate::AuditFilter {
            msg_type: 0, // exact SCAN_REQUEST, NOT wildcard!
            ..ipc_gate::AuditFilter::default()
        };
        assert_eq!(ipc_gate::query_audit_filtered(&filter_scan, &mut by_pid).written, 1);
        assert_eq!(by_pid[0].msg_type, 0);
        let stats = ipc_gate::get_audit_stats();
        assert_eq!(stats.rate_limited, 1);
        let mut export_buf = [0u8; 128];
        let written = ipc_gate::export_audit(&ipc_gate::AuditFilter::default(), &mut export_buf);
        assert_eq!(written, 16 + 80); // 16-byte header + 2 entries * 40 bytes
        assert_eq!(
            u32::from_le_bytes([export_buf[16], export_buf[17], export_buf[18], export_buf[19]]),
            50
        );
    }

    #[test]
    fn test_sandbox_non_evictable_quarantine_canonical_fs_and_net_isolation() {
        let _g = HARDEN_LOCK.lock().unwrap();
        sandbox::sandbox_init();

        // Quarantine 70 PIDs (> MAX_CONTAINERS=64): earliest PID 201 MUST remain quarantined and fail-closed.
        for pid in 201u32..=270u32 {
            assert!(sandbox::quarantine_pid(pid));
        }
        assert!(sandbox::is_pid_quarantined(201));
        assert!(sandbox::is_pid_quarantined(270));
        assert!(!sandbox::quarantine_allows_syscall(201, 59));
        assert!(!sandbox::quarantine_allows_syscall(270, 59));
        assert!(sandbox::release_quarantine(201));
        assert!(!sandbox::is_pid_quarantined(201));
        assert!(sandbox::is_pid_quarantined(270));

        // Path canonicalization blocks traversal and duplicate slashes; DP glob resists ReDoS.
        let mut fs = sandbox::fs_restriction::FsRestrictionConfig::new(
            sandbox::fs_restriction::FsPolicy::BlacklistFirst,
            sandbox::fs_restriction::AccessMode::new(sandbox::fs_restriction::AccessMode::ALL),
        );
        let denied_rule = sandbox::fs_restriction::PathEntry::from_bytes(
            b"/etc/**",
            sandbox::fs_restriction::AccessMode::new(sandbox::fs_restriction::AccessMode::ALL),
        )
        .unwrap();
        let read_mode =
            sandbox::fs_restriction::AccessMode::new(sandbox::fs_restriction::AccessMode::READ);
        assert!(fs.add_blacklist(denied_rule));
        assert!(!fs.check_access(b"/tmp/../etc/shadow", read_mode));
        assert!(!fs.check_access(b"//etc//./shadow", read_mode));
        assert!(!fs.check_access(b"/etc/shadow\0/tmp/ok", read_mode));
        assert!(fs.check_access(b"/tmp/safe.txt", read_mode));
        assert!(!sandbox::fs_restriction::PathMatcher::matches(
            b"a*a*a*a*a*a*a*a*b",
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaac"
        ));

        // NetIsolationConfig deny-all fails closed; BandwidthLimit rejection does not poison bucket.
        let net = sandbox::net_isolation::NetIsolationConfig::new_deny_all();
        assert!(!net.is_port_allowed(80));
        assert!(!net.is_host_allowed(b"example.com"));
        let bw = sandbox::net_isolation::BandwidthLimit::new(500, 1_000);
        assert!(!bw.check_and_account(1_000, 100));
        assert!(bw.check_and_account(400, 100));

        // SyscallFilterProfile ring-buffer recency stays accurate after wraparound (> 32 entries).
        let mut sf = sandbox::syscall_filter::SyscallFilterProfile::new(
            300,
            sandbox::syscall_filter::SyscallBitmap::deny_all(),
            0, // 0 = threshold disabled
        );
        for i in 0u64..70 {
            assert!(!sf.record_violation(100 + i as u16, i));
        }
        let latest = sf.get_violation(0).expect("latest violation");
        assert_eq!(latest.syscall_nr(), 169);
    }

    #[test]
    fn test_hooks_overflow_uaf_exec_net_and_native_syscalls() {
        let _g = HARDEN_LOCK.lock().unwrap();
        hooks::mem_hooks_init();
        hooks::exec_hooks_init();
        hooks::net_hooks_init();
        hooks::syscall_hooks_init();

        // Memory hooks: canary intact -> Some(false); corrupted canary -> Some(true); UAF checks PID.
        hooks::memory_hooks::post_alloc_monitor(500, 0x1000_0000, 64, 0);
        assert_eq!(hooks::memory_hooks::detect_buffer_overflow(500, 0x1000_0000), Some(false));
        assert!(hooks::memory_hooks::update_allocation_canary(500, 0x1000_0000, 0x4141_4141));
        assert_eq!(hooks::memory_hooks::detect_buffer_overflow(500, 0x1000_0000), Some(true));
        hooks::memory_hooks::record_free(500, 0x1000_0000);
        assert!(hooks::memory_hooks::detect_use_after_free(500, 0x1000_0010).is_some());
        assert!(hooks::memory_hooks::detect_use_after_free(501, 0x1000_0010).is_none());

        // Exec hooks: unknown action fails closed to Deny; cyclic parent does not infinite-loop.
        assert_eq!(hooks::exec_hooks::ExecAction::from_u8(99), hooks::exec_hooks::ExecAction::Deny);
        hooks::exec_hooks::post_exec_monitor(
            600,
            600,
            b"/bin/self",
            0,
            0,
            hooks::exec_hooks::ExecAction::Allow,
        );
        let _ = hooks::exec_hooks::pre_exec_validate(600, 600, b"/bin/self", 0, 0);

        // Net hooks: single >= 10 MB burst immediately flags exfiltration and blocks pre_connect_check.
        hooks::net_hooks::post_connect_monitor(
            610,
            0x0A00_0001,
            0x0A00_0002,
            40000,
            443,
            6,
            12 * 1024 * 1024,
        );
        assert!(hooks::net_hooks::detect_exfiltration(610).is_some());
        assert!(hooks::net_hooks::pre_connect_check(610, 0x0A00_0001, 0x0A00_0002, 40001, 443, 6));

        // Syscall hooks: native Exo-OS dangerous syscalls recognized and blocked for userspace PIDs.
        assert!(
            hooks::syscall_hooks::detect_dangerous_syscall(
                exo_syscall_abi::SYS_EXO_MEM_COPY_FROM_PID as u32
            )
            .is_some()
        );
        assert!(hooks::syscall_hooks::pre_syscall_check(
            620,
            exo_syscall_abi::SYS_EXO_DEBUG_ATTACH as u32,
            [0; 3]
        ));
    }

    #[test]
    fn test_forensics_report_codec_dump_compaction_and_timeline() {
        let _g = HARDEN_LOCK.lock().unwrap();
        forensics::report_init();
        forensics::memory_dump_init();
        forensics::timeline_init();

        // Report deterministic 900-byte LE roundtrip and tamper detection.
        let rpt = forensics::report::generate_report(10, 5, 2, 1, 1, 0, 0, 0, 3);
        let mut wire = [0u8; 1024];
        let n = forensics::report::serialize_report(&rpt, &mut wire);
        assert_eq!(n, 900);
        let decoded = forensics::report::deserialize_report(&wire[..n]).expect("valid report");
        assert_eq!(decoded.overall_threat_level, rpt.overall_threat_level);
        assert_eq!(decoded.threat_count, rpt.threat_count);
        assert_eq!(decoded.total_events_analyzed, rpt.total_events_analyzed);
        wire[64] ^= 0x01;
        assert!(forensics::report::deserialize_report(&wire[..n]).is_none());

        // Memory dump multi-eviction + delete_dump compaction keeps surviving dumps intact.
        let d1 = [0x11u8; 4096];
        let d2 = [0x22u8; 4096];
        let idx1 = forensics::memory_dump::store_dump(701, 0x1000, &d1, 1);
        let idx2 = forensics::memory_dump::store_dump(702, 0x2000, &d2, 2);
        assert_eq!(idx1, 0);
        assert_eq!(idx2, 1);
        assert!(forensics::memory_dump::delete_dump(idx1));
        let mut readback = [0u8; 4096];
        let surviving = forensics::memory_dump::retrieve_dump(0, &mut readback).expect("compacted dump");
        assert_eq!(surviving.pid, 702);
        assert!(readback.iter().all(|&b| b == 0x22));
        assert_eq!(forensics::memory_dump::verify_dump_checksum(0).valid, 1);

        // Timeline: first event does not self-correlate; second causal event creates correlation;
        // cross-PID correlate_events orders (older -> newer).
        let seq1 = forensics::timeline::record_timeline_event(
            forensics::timeline::TimelineEventType::Exec,
            703,
            0,
            0,
            0,
        );
        assert_eq!(seq1, 1);
        assert_eq!(forensics::timeline::get_timeline_stats().correlations_found, 0);
        let seq2 = forensics::timeline::record_timeline_event(
            forensics::timeline::TimelineEventType::NetConnect,
            703,
            0,
            0,
            0,
        );
        assert_eq!(seq2, 2);
        assert!(forensics::timeline::get_timeline_stats().correlations_found >= 1);
        let seq3 = forensics::timeline::record_timeline_event(
            forensics::timeline::TimelineEventType::NetConnect,
            704,
            0,
            0,
            0,
        );
        let mut corrs = [forensics::timeline::TimelineCorrelation::empty(); 8];
        let found = forensics::timeline::correlate_events(u64::MAX, &mut corrs);
        assert!(found >= 1);
        assert!(corrs[..found].iter().any(|c| c.seq_a == seq1 && c.seq_b == seq3));
    }

    #[test]
    fn test_engine_signatures_behavioral_ml_and_network_hardening() {
        let _g = HARDEN_LOCK.lock().unwrap();
        engine::engine_init();
        signatures::database::database_init();
        signatures::yara::yara_init();
        behavioral::behavioral_init();
        ml::ensemble_init(0xA11CE);

        // Engine: high-severity threat is NOT diluted by low-severity threats; release_process rejects uncontained.
        let mut crit = engine::ThreatRecord::empty();
        crit.pid = 800;
        crit.level = engine::ThreatLevel::Critical;
        crit.category = engine::ThreatCategory::PrivilegeEsc;
        crit.score = 920;
        crit.timestamp = 10;
        assert!(engine::record_threat(&crit).is_some());
        for _ in 0..3 {
            let mut low = engine::ThreatRecord::empty();
            low.pid = 800;
            low.level = engine::ThreatLevel::Low;
            low.category = engine::ThreatCategory::Anomaly;
            low.score = 60;
            low.timestamp = 11;
            assert!(engine::record_threat(&low).is_some());
        }
        let assess = engine::assess_pid(800, 12);
        assert!(
            assess.composite_score >= 850,
            "critical threat must not be diluted: score={}",
            assess.composite_score
        );
        assert_eq!(assess.level, engine::ThreatLevel::Critical);
        assert!(!engine::release_process(899));

        // Scanner entropy: plain ASCII text has low/moderate entropy; uniform 256 bytes ~1000; constant = 0.
        let plain = engine::scanner::compute_entropy(b"hello world, this is plain english text!");
        assert!(plain < 700, "plain ASCII entropy too high: {}", plain);
        let uniform: Vec<u8> = (0u8..=255u8).collect();
        let high = engine::scanner::compute_entropy(&uniform);
        assert!(high >= 950, "uniform 256-byte entropy too low: {}", high);
        assert_eq!(engine::scanner::compute_entropy(&[0xAAu8; 128]), 0);

        // Signatures: mid-buffer wildcard match + YARA non-dilution & short-buffer safety.
        assert!(signatures::matcher::match_wildcard(b"MZ*PE", b"prefixMZ1234PEsuffix", 0).is_some());
        let mut r_hit = signatures::yara::Rule::new(
            b"hit_rule",
            signatures::yara::RuleAction::Block,
            200,
            3,
        );
        r_hit.add_condition(signatures::yara::Condition::contains(
            signatures::yara::FieldType::RawData,
            b"SHELLCODE",
        ));
        assert!(signatures::yara::add_rule(&r_hit) < signatures::yara::MAX_RULES);
        for i in 0..10u8 {
            let nm = [b'm', b'i', b's', b's', b'0' + i];
            let mut r_miss = signatures::yara::Rule::new(
                &nm,
                signatures::yara::RuleAction::Alert,
                50,
                1,
            );
            r_miss.add_condition(signatures::yara::Condition::contains(
                signatures::yara::FieldType::RawData,
                b"NEVER_PRESENT_XYZ",
            ));
            assert!(signatures::yara::add_rule(&r_miss) < signatures::yara::MAX_RULES);
        }
        let eval = signatures::yara::evaluate_all(b"xxxxSHELLCODExxxx");
        assert_eq!(eval.rules_matched, 1);
        assert!(
            eval.threat_score >= 70,
            "non-matching rules diluted YARA score: {}",
            eval.threat_score
        );

        // Behavioral: sequence completion frees active slot & remove_sequence reclaims definition slots.
        let mut seq = behavioral::sequence::SequenceDefinition::new(b"two_step", 3);
        seq.add_step(behavioral::sequence::SequenceStep::exact(behavioral::sequence::EventType::Syscall, 1));
        seq.add_step(behavioral::sequence::SequenceStep::exact(behavioral::sequence::EventType::Syscall, 2));
        let idx = behavioral::sequence::add_sequence(&seq);
        assert!(idx < behavioral::sequence::MAX_SEQUENCES);
        let e1 = behavioral::sequence::BehaviorEvent {
            event_type: behavioral::sequence::EventType::Syscall,
            pid: 810,
            event_code: 1,
            param: 0,
            timestamp_tsc: 100,
        };
        let e2 = behavioral::sequence::BehaviorEvent {
            event_type: behavioral::sequence::EventType::Syscall,
            pid: 810,
            event_code: 2,
            param: 0,
            timestamp_tsc: 200,
        };
        assert_eq!(behavioral::sequence::submit_event(&e1), 1);
        assert_eq!(behavioral::sequence::submit_event(&e2), 1);
        assert_eq!(behavioral::sequence::get_sequence_stats().active_sequences, 0);
        assert!(behavioral::sequence::remove_sequence(idx));

        // ML: minmax clamps large malicious values to FP_ONE (65536), not 0; IF discriminates;
        // update manager pops rollback stack cleanly without polluting on bad checksum.
        let mut fv = ml::features::FeatureVector::from_raw([10_000_000i32; ml::features::FEATURE_COUNT]);
        fv.normalise_minmax(&[0; ml::features::FEATURE_COUNT], &[100; ml::features::FEATURE_COUNT]);
        assert_eq!(fv.get(0), 65_536);

        let mut ben = [0i32; ml::features::FEATURE_COUNT];
        ben[0] = 5;
        let mut mal = [0i32; ml::features::FEATURE_COUNT];
        mal[12] = 90;
        mal[27] = 90;
        mal[30] = 90;
        let s_ben = ml::iforest::iforest_score(&ml::features::FeatureVector::from_raw(ben));
        let s_mal = ml::iforest::iforest_score(&ml::features::FeatureVector::from_raw(mal));
        assert!(s_mal > s_ben && s_mal > 0, "IF failed to separate mal={} ben={}", s_mal, s_ben);

        let initial = ml::model::ModelWeights::new_seeded(1, ml::model::ActivationFn::Relu);
        let mut mgr = ml::update::ModelUpdateManager::new(initial);
        let bad = ml::update::ModelUpdate::new([1i32; 512], [0i32; 16], 2, ml::model::ActivationFn::Relu, 0xBAD);
        assert_eq!(mgr.apply_update(&bad), ml::update::UpdateStatus::VerificationFailed);
        assert_eq!(mgr.snapshot_count(), 0);
        assert_eq!(mgr.total_rollbacks(), 0);

        // Network: DNS hex tunneling detected, wraparound log accurate, firewall u16::MAX & pid=0,
        // IDS Info severity & 64-byte pattern, traffic_analysis same-tick rate > 0.
        let hex_tunnel = b"4a7f9c2e1b8d05364a7f9c2e1b8d05364a7f9c2e1b8d05364a7f9c2e1b8d.exfil.io";
        assert!(network::dns_guard::compute_entropy_scaled(hex_tunnel) >= network::dns_guard::ENTROPY_THRESHOLD_SCALED);
        let mut dns = network::dns_guard::DnsGuard::new();
        assert!(!dns.is_domain_allowed(b"anything.example"));
        for i in 0u64..70 {
            let _ = dns.process_query(b"a.test", 1, 1, 1000 + i);
        }
        assert_eq!(dns.get_log_entry(0).unwrap().timestamp(), 1069);

        let mut fw = network::firewall::Firewall::new_deny_default();
        fw.add_rule(network::firewall::FirewallRule::new(0, 0, 0, 443, 6, network::firewall::FirewallAction::Allow, u16::MAX));
        assert_eq!(fw.evaluate(1, 2, 3, 443, 6), network::firewall::FirewallAction::Allow);
        network::firewall::firewall_init();
        assert!(!network::firewall::is_pid_blocked(0));
        assert!(!network::firewall::unblock_pid(0));

        let mut ids = network::ids::IntrusionDetectionSystem::new();
        assert!(network::ids::IdsSignature::new(1, b"", 0, 0, network::ids::AlertSeverity::Low, 1).is_none());
        let sig64 = network::ids::IdsSignature::new(99, &[b'X'; 64], 0, 0, network::ids::AlertSeverity::Info, 1).expect("64-byte sig");
        assert!(ids.add_signature(sig64));
        assert_eq!(ids.inspect_payload(&[b'X'; 64], 1, 2, 3, 4, 6, 10), Some(99));

        let mut ta = network::traffic_analysis::TrafficAnalyzer::new();
        let fk = network::traffic_analysis::FlowKey::new(1, 2, 3, 4, 6);
        for _ in 0..5 {
            ta.process_packet(fk, 64, 500);
        }
        assert_eq!(ta.find_flow(&fk).unwrap().packets_per_tick(), 5);
    }
}

#[cfg(test)]
mod tests_device_server {
    use exo_device_server::hotplug::{DeviceEvent, DeviceEventKind, HotplugQueue, MAX_EVENTS};
    use exo_device_server::power::{PowerPolicyTable, PowerState, MAX_BACKOFF_MS, MAX_POWER_POLICIES};
    use exo_device_server::protocol::{
        read_u32, read_u64, DeviceReply, DEVICE_CLAIM_FLAG_HAS_BDF, DEVICE_MSG_CLAIM,
        DEVICE_MSG_EVENT_POLL, DEVICE_MSG_FAULT, DEVICE_MSG_HEARTBEAT, DEVICE_MSG_POWER_SET,
        DEVICE_MSG_QUERY, DEVICE_MSG_REGISTER_DEVICE, DEVICE_MSG_RELEASE, DEVICE_MSG_STATS,
        DEVICE_QUERY_IOMMU, DEVICE_QUERY_PCI_META, DEVICE_QUERY_POWER, DEVICE_QUERY_REGISTRY,
        DEVICE_QUERY_STATS, DEVICE_REG_FLAG_SET_TOPOLOGY, SERVER_ENDPOINT_ID, SIGNAL_SIGKILL,
        SIGNAL_SIGTERM,
    };
    use exo_device_server::{dispatch_request_with, DeviceOps, DeviceService, DispatchContext};
    use exo_syscall_abi as syscall;
    use std::collections::HashMap;

    struct MockDeviceOps {
        classes: HashMap<u32, u8>,
        restrictions: HashMap<u32, u32>,
        topology_calls: Vec<(u32, u32)>,
        claim_calls: Vec<(u64, u64, u32, u32, bool)>,
        signal_calls: Vec<(u32, u32)>,
        next_topology_rc: i64,
        next_claim_rc: i64,
        next_signal_rc: i64,
    }

    impl MockDeviceOps {
        fn new() -> Self {
            let mut classes = HashMap::new();
            classes.insert(1, syscall::SVC_INIT_SERVER);
            classes.insert(2, syscall::SVC_IPC_BROKER);
            classes.insert(6, syscall::SVC_DEVICE_SERVER);
            classes.insert(9, syscall::SVC_EXO_SHIELD);
            classes.insert(20, syscall::SVC_VIRTIO_DRIVER);
            classes.insert(21, syscall::SVC_NETWORK_SERVER);
            classes.insert(22, syscall::SVC_FB_SERVER);
            classes.insert(23, syscall::SVC_AUDIO_SERVER);
            classes.insert(24, syscall::SVC_USB_SERVER);
            classes.insert(25, syscall::SVC_PS2_DRIVER);
            classes.insert(30, syscall::SVC_SCHEDULER_SERVER);
            classes.insert(40, syscall::SVC_EXOSH);
            classes.insert(41, syscall::SVC_EXO_COMPOSITOR);
            Self {
                classes,
                restrictions: HashMap::new(),
                topology_calls: Vec::new(),
                claim_calls: Vec::new(),
                signal_calls: Vec::new(),
                next_topology_rc: 0,
                next_claim_rc: 0,
                next_signal_rc: 0,
            }
        }
    }

    impl DeviceOps for MockDeviceOps {
        fn set_pci_topology(&mut self, bdf_raw: u32, parent_bdf_raw: u32) -> i64 {
            self.topology_calls.push((bdf_raw, parent_bdf_raw));
            self.next_topology_rc
        }

        fn claim_pci_device(
            &mut self,
            phys_base: u64,
            size: u64,
            owner_pid: u32,
            bdf_raw: u32,
            has_bdf: bool,
        ) -> i64 {
            self.claim_calls
                .push((phys_base, size, owner_pid, bdf_raw, has_bdf));
            self.next_claim_rc
        }

        fn signal_driver(&mut self, driver_pid: u32, signal: u32) -> i64 {
            self.signal_calls.push((driver_pid, signal));
            self.next_signal_rc
        }

        fn peer_class(&self, pid: u32) -> u8 {
            self.classes
                .get(&pid)
                .copied()
                .unwrap_or(syscall::SVC_UNKNOWN)
        }

        fn peer_restrictions(&self, pid: u32) -> u32 {
            self.restrictions.get(&pid).copied().unwrap_or(0)
        }
    }

    fn init_ctx() -> DispatchContext {
        DispatchContext {
            sender_pid: 1,
            sender_class: syscall::SVC_INIT_SERVER,
            sender_restrictions: 0,
            self_pid: 6,
        }
    }

    fn shield_ctx() -> DispatchContext {
        DispatchContext {
            sender_pid: 9,
            sender_class: syscall::SVC_EXO_SHIELD,
            sender_restrictions: 0,
            self_pid: 6,
        }
    }

    fn encode_register(
        phys_base: u64,
        size: u64,
        bdf_raw: u32,
        parent_bdf_raw: u32,
        vendor_device: u32,
        class_code: u32,
        flags: u32,
    ) -> [u8; 36] {
        let mut p = [0u8; 36];
        p[0..8].copy_from_slice(&phys_base.to_le_bytes());
        p[8..16].copy_from_slice(&size.to_le_bytes());
        p[16..20].copy_from_slice(&bdf_raw.to_le_bytes());
        p[20..24].copy_from_slice(&parent_bdf_raw.to_le_bytes());
        p[24..28].copy_from_slice(&vendor_device.to_le_bytes());
        p[28..32].copy_from_slice(&class_code.to_le_bytes());
        p[32..36].copy_from_slice(&flags.to_le_bytes());
        p
    }

    fn encode_claim(phys_base: u64, size: u64, owner_pid: u32, bdf_raw: u32, flags: u32) -> [u8; 28] {
        let mut p = [0u8; 28];
        p[0..8].copy_from_slice(&phys_base.to_le_bytes());
        p[8..16].copy_from_slice(&size.to_le_bytes());
        p[16..20].copy_from_slice(&owner_pid.to_le_bytes());
        p[20..24].copy_from_slice(&bdf_raw.to_le_bytes());
        p[24..28].copy_from_slice(&flags.to_le_bytes());
        p
    }

    fn encode_release(driver_pid: u32, signal: u32) -> [u8; 8] {
        let mut p = [0u8; 8];
        p[0..4].copy_from_slice(&driver_pid.to_le_bytes());
        p[4..8].copy_from_slice(&signal.to_le_bytes());
        p
    }

    fn encode_fault(driver_pid: u32, fault_code: u32, value0: u64, value1: u64) -> [u8; 24] {
        let mut p = [0u8; 24];
        p[0..4].copy_from_slice(&driver_pid.to_le_bytes());
        p[4..8].copy_from_slice(&fault_code.to_le_bytes());
        p[8..16].copy_from_slice(&value0.to_le_bytes());
        p[16..24].copy_from_slice(&value1.to_le_bytes());
        p
    }

    fn encode_power(driver_pid: u32, state: u32, value: u64) -> [u8; 16] {
        let mut p = [0u8; 16];
        p[0..4].copy_from_slice(&driver_pid.to_le_bytes());
        p[4..8].copy_from_slice(&state.to_le_bytes());
        p[8..16].copy_from_slice(&value.to_le_bytes());
        p
    }

    fn encode_query(selector: u32, mode: u32) -> [u8; 8] {
        let mut p = [0u8; 8];
        p[0..4].copy_from_slice(&selector.to_le_bytes());
        p[4..8].copy_from_slice(&mode.to_le_bytes());
        p
    }

    #[test]
    fn test_device_confinement_and_sender_auth() {
        let mut svc = DeviceService::new();
        let mut ops = MockDeviceOps::new();

        // sender_pid == 0 rejected on heartbeat and control opcodes.
        let zero_ctx = DispatchContext {
            sender_pid: 0,
            sender_class: syscall::SVC_UNKNOWN,
            sender_restrictions: 0,
            self_pid: 6,
        };
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, zero_ctx, DEVICE_MSG_HEARTBEAT, &[]).status,
            syscall::EACCES
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, zero_ctx, DEVICE_MSG_EVENT_POLL, &[]).status,
            syscall::EACCES
        );

        // SANDBOX_FULL blocked even on heartbeat.
        let sandbox_ctx = DispatchContext {
            sender_pid: 20,
            sender_class: syscall::SVC_VIRTIO_DRIVER,
            sender_restrictions: syscall::EXO_RESTRICT_SANDBOX_FULL,
            self_pid: 6,
        };
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, sandbox_ctx, DEVICE_MSG_HEARTBEAT, &[])
                .status,
            syscall::EPERM
        );

        // NO_RING1_CRITICAL_IPC allowed on heartbeat, blocked on non-heartbeat.
        let restricted_ctx = DispatchContext {
            sender_pid: 20,
            sender_class: syscall::SVC_VIRTIO_DRIVER,
            sender_restrictions: syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
            self_pid: 6,
        };
        let hb = dispatch_request_with(&mut svc, &mut ops, restricted_ctx, DEVICE_MSG_HEARTBEAT, &[]);
        assert_eq!(hb.status, 0);
        assert_eq!(hb.handle, 6);
        assert_eq!(hb.value0, SERVER_ENDPOINT_ID);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                restricted_ctx,
                DEVICE_MSG_QUERY,
                &encode_query(0, DEVICE_QUERY_STATS),
            )
            .status,
            syscall::EPERM
        );

        // Stratum 2 / Ring 3 cannot query or control device_server.
        let exosh_ctx = DispatchContext {
            sender_pid: 40,
            sender_class: syscall::SVC_EXOSH,
            sender_restrictions: 0,
            self_pid: 6,
        };
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                exosh_ctx,
                DEVICE_MSG_QUERY,
                &encode_query(0, DEVICE_QUERY_STATS),
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, exosh_ctx, DEVICE_MSG_STATS, &[]).status,
            syscall::EPERM
        );

        // AudioServer has no inbound IPC edge to DeviceServer in ipc_policy.rs / exocordon.rs,
        // so DEVICE_MSG_QUERY must also deny it (while AudioServer remains allowed to own PCI claims).
        let audio_ctx = DispatchContext {
            sender_pid: 23,
            sender_class: syscall::SVC_AUDIO_SERVER,
            sender_restrictions: 0,
            self_pid: 6,
        };
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                audio_ctx,
                DEVICE_MSG_QUERY,
                &encode_query(0, DEVICE_QUERY_STATS),
            )
            .status,
            syscall::EPERM
        );
        assert!(svc.stats_snapshot().denied_requests >= 7);
    }

    #[test]
    fn test_device_register_prevalidation_and_owned_immutability() {
        let mut svc = DeviceService::new();
        let mut ops = MockDeviceOps::new();

        // Zero phys_base, zero size, overflow, unknown flag, and self-loop topology MUST NOT call Ring 0.
        let bad_cases = [
            encode_register(0, 0x1000, 0x0018, 0, 0x1041_1AF4, 0x0200_0000, DEVICE_REG_FLAG_SET_TOPOLOGY),
            encode_register(0xFE00_0000, 0, 0x0018, 0, 0x1041_1AF4, 0x0200_0000, DEVICE_REG_FLAG_SET_TOPOLOGY),
            encode_register(u64::MAX - 16, 64, 0x0018, 0, 0x1041_1AF4, 0x0200_0000, DEVICE_REG_FLAG_SET_TOPOLOGY),
            encode_register(0xFE00_0000, 0x1000, 0x0018, 0, 0x1041_1AF4, 0x0200_0000, 0x0002),
            encode_register(0xFE00_0000, 0x1000, 0x0018, 0x0018, 0x1041_1AF4, 0x0200_0000, DEVICE_REG_FLAG_SET_TOPOLOGY),
        ];
        for payload in bad_cases {
            let r = dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &payload);
            assert_eq!(r.status, syscall::EINVAL);
        }
        assert!(ops.topology_calls.is_empty(), "invalid register must never call SYS_PCI_SET_TOPOLOGY");

        // Valid registration calls SYS_PCI_SET_TOPOLOGY once.
        let reg1 = encode_register(0xFE00_0000, 0x4000, 0x0018, 0x0000, 0x1041_1AF4, 0x0200_0000, DEVICE_REG_FLAG_SET_TOPOLOGY);
        let r1 = dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &reg1);
        assert_eq!(r1.status, 0);
        assert_eq!(ops.topology_calls, vec![(0x0018, 0x0000)]);

        // Overlapping BAR on a different BDF rejected with EBUSY before topology syscall.
        let overlap = encode_register(0xFE00_2000, 0x4000, 0x0020, 0x0000, 0x100E_8086, 0x0200_0000, DEVICE_REG_FLAG_SET_TOPOLOGY);
        let ro = dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &overlap);
        assert_eq!(ro.status, syscall::EBUSY);
        assert_eq!(ops.topology_calls.len(), 1);

        // Claim the device for PID 20 (VirtioDriver), then attempt to mutate its BAR -> EBUSY, no topology call.
        let claim = encode_claim(0xFE00_0000, 0x4000, 20, 0x0018, DEVICE_CLAIM_FLAG_HAS_BDF);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_CLAIM, &claim).status,
            0
        );
        let mutate = encode_register(0xFE10_0000, 0x4000, 0x0018, 0x0000, 0x1041_1AF4, 0x0200_0000, DEVICE_REG_FLAG_SET_TOPOLOGY);
        let rm = dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &mutate);
        assert_eq!(rm.status, syscall::EBUSY);
        assert_eq!(ops.topology_calls.len(), 1);

        // Kernel topology failure must not pollute registry.
        ops.next_topology_rc = syscall::ENOMEM;
        let reg2 = encode_register(0xFE20_0000, 0x4000, 0x0028, 0x0000, 0x100E_8086, 0x0200_0000, DEVICE_REG_FLAG_SET_TOPOLOGY);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &reg2)
                .status,
            syscall::ENOMEM
        );
        assert!(svc.registry.snapshot_by_bdf(0x0028).is_none());
    }

    #[test]
    fn test_device_claim_validation_and_class_alignment() {
        let mut svc = DeviceService::new();
        let mut ops = MockDeviceOps::new();

        let reg = encode_register(0xFE00_0000, 0x4000, 0x0018, 0, 0x1041_1AF4, 0x0200_0000, 0);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &reg)
                .status,
            0
        );

        // SchedulerServer, InitServer (PID 1), IpcBroker (PID 2), DeviceServer (self_pid=6),
        // ExoShield (9), Exosh (40), Unknown (999) MUST be denied with EPERM and 0 kernel calls.
        for denied_pid in [1u32, 2, 6, 9, 30, 40, 41, 999] {
            let p = encode_claim(0xFE00_0000, 0x4000, denied_pid, 0x0018, DEVICE_CLAIM_FLAG_HAS_BDF);
            let r = dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_CLAIM, &p);
            assert_eq!(r.status, syscall::EPERM, "pid {denied_pid} must not claim PCI devices");
        }

        // Confined hardware driver denied with EPERM.
        ops.restrictions.insert(20, syscall::EXO_RESTRICT_SANDBOX_FULL);
        let p_conf = encode_claim(0xFE00_0000, 0x4000, 20, 0x0018, DEVICE_CLAIM_FLAG_HAS_BDF);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_CLAIM, &p_conf).status,
            syscall::EPERM
        );
        ops.restrictions.remove(&20);

        // Missing HAS_BDF flag, unknown flag, or BAR size mismatch rejected with EINVAL.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_CLAIM,
                &encode_claim(0xFE00_0000, 0x4000, 20, 0x0018, 0),
            )
            .status,
            syscall::EINVAL
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_CLAIM,
                &encode_claim(0xFE00_0000, 0x4000, 20, 0x0018, 0x3),
            )
            .status,
            syscall::EINVAL
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_CLAIM,
                &encode_claim(0xFE00_0000, 0x8000, 20, 0x0018, DEVICE_CLAIM_FLAG_HAS_BDF),
            )
            .status,
            syscall::EINVAL
        );
        assert!(ops.claim_calls.is_empty());

        // Kernel SYS_PCI_CLAIM error leaves registry/IOMMU/power untouched.
        ops.next_claim_rc = syscall::EACCES;
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_CLAIM, &p_conf).status,
            syscall::EACCES
        );
        assert_eq!(svc.registry.owned_count(20), 0);
        assert!(svc.iommu.snapshot(20).is_none());
        assert!(svc.power.snapshot(20).is_none());

        // All 6 real hardware driver classes succeed on distinct registered devices.
        ops.next_claim_rc = 0;
        for (i, pid) in [20u32, 21, 22, 23, 24, 25].into_iter().enumerate() {
            let bdf = 0x0100 + (i as u32) * 8;
            let base = 0xFA00_0000 + (i as u64) * 0x1_0000;
            let rp = encode_register(base, 0x4000, bdf, 0, 0x1234_5678, 0x0200_0000, 0);
            assert_eq!(
                dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &rp)
                    .status,
                0
            );
            let cp = encode_claim(base, 0x4000, pid, bdf, DEVICE_CLAIM_FLAG_HAS_BDF);
            assert_eq!(
                dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_CLAIM, &cp).status,
                0,
                "hardware driver pid {pid} should succeed"
            );
        }
    }

    #[test]
    fn test_device_release_ordering_multi_device_and_dead_driver_reclaim() {
        let mut svc = DeviceService::new();
        let mut ops = MockDeviceOps::new();

        // Register 2 distinct devices and claim BOTH under driver PID 20.
        let r1 = encode_register(0xFE00_0000, 0x4000, 0x0018, 0, 0x1041_1AF4, 0x0200_0000, 0);
        let r2 = encode_register(0xFE01_0000, 0x4000, 0x0020, 0, 0x1042_1AF4, 0x0100_0000, 0);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &r1)
                .status,
            0
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &r2)
                .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_CLAIM,
                &encode_claim(0xFE00_0000, 0x4000, 20, 0x0018, DEVICE_CLAIM_FLAG_HAS_BDF),
            )
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_CLAIM,
                &encode_claim(0xFE01_0000, 0x4000, 20, 0x0020, DEVICE_CLAIM_FLAG_HAS_BDF),
            )
            .status,
            0
        );
        assert_eq!(svc.registry.owned_count(20), 2);
        assert_eq!(svc.iommu.snapshot(20).unwrap().device_count, 2);

        // CRITICAL: Releasing an unowned PID (21) or protected PID (1, 2, 6, 9) or invalid signal
        // MUST NEVER invoke SYS_KILL!
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_RELEASE, &encode_release(21, 0))
                .status,
            syscall::ENOENT
        );
        for protected in [1u32, 2, 6, 9] {
            assert_eq!(
                dispatch_request_with(
                    &mut svc,
                    &mut ops,
                    init_ctx(),
                    DEVICE_MSG_RELEASE,
                    &encode_release(protected, SIGNAL_SIGKILL),
                )
                .status,
                syscall::EPERM
            );
        }
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_RELEASE, &encode_release(20, 42))
                .status,
            syscall::EINVAL
        );
        assert!(ops.signal_calls.is_empty(), "rejected releases must never call SYS_KILL");

        // Drain earlier events before releasing.
        while dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_EVENT_POLL, &[]).status == 0 {}

        // ExoShield can release driver PID 20 with default signal (0 -> SIGTERM=15); BOTH devices released.
        let rel = dispatch_request_with(
            &mut svc,
            &mut ops,
            shield_ctx(),
            DEVICE_MSG_RELEASE,
            &encode_release(20, 0),
        );
        assert_eq!(rel.status, 0);
        assert_eq!(rel.value0, 20);
        assert_eq!(rel.value1, SIGNAL_SIGTERM as u64);
        assert_eq!(rel.flags >> 16, 2, "both owned devices must be released");
        assert_eq!(ops.signal_calls, vec![(20, SIGNAL_SIGTERM)]);
        assert_eq!(svc.registry.owned_count(20), 0);
        assert!(svc.iommu.snapshot(20).is_none());
        assert_eq!(svc.power.snapshot(20).unwrap().state, PowerState::RestartPending);
        assert_eq!(svc.power.snapshot(20).unwrap().last_signal, SIGNAL_SIGTERM);

        // Both Released hotplug events were emitted.
        let ev1 = dispatch_request_with(&mut svc, &mut ops, shield_ctx(), DEVICE_MSG_EVENT_POLL, &[]);
        let ev2 = dispatch_request_with(&mut svc, &mut ops, shield_ctx(), DEVICE_MSG_EVENT_POLL, &[]);
        assert_eq!(ev1.status, 0);
        assert_eq!(ev1.flags, DeviceEventKind::Released as u32);
        assert_eq!(ev2.status, 0);
        assert_eq!(ev2.flags, DeviceEventKind::Released as u32);

        // Re-claim under PID 21, simulate driver already dead (SYS_KILL returns ESRCH) -> still reclaimed!
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_CLAIM,
                &encode_claim(0xFE00_0000, 0x4000, 21, 0x0018, DEVICE_CLAIM_FLAG_HAS_BDF),
            )
            .status,
            0
        );
        ops.next_signal_rc = syscall::ESRCH;
        let dead_rel = dispatch_request_with(
            &mut svc,
            &mut ops,
            init_ctx(),
            DEVICE_MSG_RELEASE,
            &encode_release(21, SIGNAL_SIGKILL),
        );
        assert_eq!(dead_rel.status, 0);
        assert_eq!(svc.registry.owned_count(21), 0);
        assert!(svc.iommu.snapshot(21).is_none());
    }

    #[test]
    fn test_device_fault_event_poll_and_hotplug_wraparound() {
        let mut svc = DeviceService::new();
        let mut ops = MockDeviceOps::new();

        let reg = encode_register(0xFE00_0000, 0x4000, 0x0018, 0, 0x1041_1AF4, 0x0200_0000, 0);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &reg)
                .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_CLAIM,
                &encode_claim(0xFE00_0000, 0x4000, 20, 0x0018, DEVICE_CLAIM_FLAG_HAS_BDF),
            )
            .status,
            0
        );

        let drv20 = DispatchContext {
            sender_pid: 20,
            sender_class: syscall::SVC_VIRTIO_DRIVER,
            sender_restrictions: 0,
            self_pid: 6,
        };
        let drv21 = DispatchContext {
            sender_pid: 21,
            sender_class: syscall::SVC_NETWORK_SERVER,
            sender_restrictions: 0,
            self_pid: 6,
        };

        // Non-supervisor cannot pop global hotplug events.
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, drv20, DEVICE_MSG_EVENT_POLL, &[]).status,
            syscall::EPERM
        );

        // Driver 21 cannot forge fault for driver 20 (or probe unowned PID 99).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                drv21,
                DEVICE_MSG_FAULT,
                &encode_fault(20, 0x07, 0xDEAD_BEEF, 0x1234),
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                drv21,
                DEVICE_MSG_FAULT,
                &encode_fault(99, 0x07, 0xDEAD_BEEF, 0x1234),
            )
            .status,
            syscall::EPERM
        );

        // Owner (20) and ExoShield (9) CAN report faults for PID 20.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                drv20,
                DEVICE_MSG_FAULT,
                &encode_fault(20, 0x0007, 0xCAFE_0000, 0x0001),
            )
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                shield_ctx(),
                DEVICE_MSG_FAULT,
                &encode_fault(20, 0x000B, 0xCAFE_1000, 0x0002),
            )
            .status,
            0
        );
        let dom = svc.iommu.snapshot(20).unwrap();
        assert_eq!(dom.fault_count, 2);
        assert_eq!(dom.last_fault_code, 0x000B);
        assert_eq!(dom.last_fault_value0, 0xCAFE_1000);
        assert_eq!(dom.last_fault_value1, 0x0002);

        // HotplugQueue overflow tracking and FIFO eviction.
        let mut q = HotplugQueue::new();
        for i in 0..(MAX_EVENTS + 10) {
            q.push(DeviceEvent::new(DeviceEventKind::Faulted, i as u32, 20, i as u64));
        }
        assert_eq!(q.len(), MAX_EVENTS);
        assert_eq!(q.dropped_events(), 10);
        let first = q.pop().unwrap();
        assert_eq!(first.bdf_raw, 10);
        assert_eq!(q.len(), MAX_EVENTS - 1);
    }

    #[test]
    fn test_device_power_backoff_cap_no_slot0_clobber_and_tombstone_reclaim() {
        let mut tbl = PowerPolicyTable::new();
        assert_eq!(tbl.set_state(0, PowerState::Active), Err(syscall::EINVAL));

        // Exponential backoff caps at MAX_BACKOFF_MS and resets on Active.
        for _ in 0..20 {
            let snap = tbl.note_release(20, SIGNAL_SIGTERM).unwrap();
            assert!(snap.restart_backoff_ms <= MAX_BACKOFF_MS);
        }
        assert_eq!(tbl.snapshot(20).unwrap().restart_backoff_ms, MAX_BACKOFF_MS);
        let active = tbl.set_state(20, PowerState::Active).unwrap();
        assert_eq!(active.restart_backoff_ms, 0);

        // Fill all 64 slots with Active drivers -> 65th fails with ENOSPC, slot 0 NOT clobbered!
        let mut tbl2 = PowerPolicyTable::new();
        for i in 0..MAX_POWER_POLICIES {
            tbl2.set_state(100 + i as u32, PowerState::Active).unwrap();
        }
        assert_eq!(
            tbl2.set_state(999, PowerState::Active),
            Err(syscall::ENOSPC)
        );
        assert_eq!(tbl2.snapshot(100).unwrap().state, PowerState::Active);

        // Reclaim only touches unowned RestartPending tombstones, never Active slots.
        assert!(!tbl2.reclaim_oldest_released(|_| false));
        tbl2.note_release(105, SIGNAL_SIGKILL).unwrap();
        tbl2.note_release(110, SIGNAL_SIGTERM).unwrap();
        // If 105 still owns a device, 110 is reclaimed instead.
        assert!(tbl2.reclaim_oldest_released(|pid| pid == 105));
        assert!(tbl2.snapshot(110).is_none());
        assert!(tbl2.snapshot(105).is_some());
        tbl2.set_state(999, PowerState::Active).unwrap();

        // Dispatch POWER_SET rejects untracked/unowned PIDs (ENOENT) and protected PIDs (EPERM).
        let mut svc = DeviceService::new();
        let mut ops = MockDeviceOps::new();
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_POWER_SET,
                &encode_power(20, PowerState::Quiesced as u32, 0),
            )
            .status,
            syscall::ENOENT
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_POWER_SET,
                &encode_power(1, PowerState::Quiesced as u32, 0),
            )
            .status,
            syscall::EPERM
        );
    }

    #[test]
    fn test_device_lossless_queries_and_stats() {
        let mut svc = DeviceService::new();
        let mut ops = MockDeviceOps::new();

        let bdf = 0x0018u32;
        let parent = 0x0008u32;
        let vendor_device = 0x1041_1AF4u32;
        let class_code = 0x0200_0001u32;

        let reg = encode_register(
            0xFE00_0000,
            0x4000,
            bdf,
            parent,
            vendor_device,
            class_code,
            DEVICE_REG_FLAG_SET_TOPOLOGY,
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, init_ctx(), DEVICE_MSG_REGISTER_DEVICE, &reg)
                .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_CLAIM,
                &encode_claim(0xFE00_0000, 0x4000, 20, bdf, DEVICE_CLAIM_FLAG_HAS_BDF),
            )
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_FAULT,
                &encode_fault(20, 0x0042, 0x1122_3344_5566_7788, 0x8877_6655_4433_2211),
            )
            .status,
            0
        );

        // Mode 0: Registry core (exact bdf, parent, phys_base, size, owner_pid — no XOR).
        let q0 = dispatch_request_with(
            &mut svc,
            &mut ops,
            init_ctx(),
            DEVICE_MSG_QUERY,
            &encode_query(bdf, DEVICE_QUERY_REGISTRY),
        );
        assert_eq!(q0.status, 0);
        assert_eq!((q0.handle & 0xFFFF_FFFF) as u32, bdf);
        assert_eq!((q0.handle >> 32) as u32, parent);
        assert_eq!(q0.value0, 0xFE00_0000);
        assert_eq!(q0.value1, 0x4000);
        assert_eq!(q0.flags, 20);

        // Mode 4: Registry PCI metadata (exact vendor_device, class_code, flags — no XOR).
        let q4 = dispatch_request_with(
            &mut svc,
            &mut ops,
            init_ctx(),
            DEVICE_MSG_QUERY,
            &encode_query(bdf, DEVICE_QUERY_PCI_META),
        );
        assert_eq!(q4.status, 0);
        assert_eq!((q4.value0 & 0xFFFF_FFFF) as u32, vendor_device);
        assert_eq!((q4.value0 >> 32) as u32, class_code);
        assert_eq!(q4.value1, 0x4000);
        assert_eq!(q4.flags, DEVICE_REG_FLAG_SET_TOPOLOGY);

        // Mode 1: IOMMU (exact domain_hint, device_count, fault_count, last_fault_code — no XOR).
        let q1 = dispatch_request_with(
            &mut svc,
            &mut ops,
            shield_ctx(),
            DEVICE_MSG_QUERY,
            &encode_query(20, DEVICE_QUERY_IOMMU),
        );
        assert_eq!(q1.status, 0);
        assert_eq!((q1.handle & 0xFFFF_FFFF) as u32, bdf);
        assert_eq!((q1.handle >> 32) as u32, 1);
        assert_eq!(q1.value0, 0x1122_3344_5566_7788);
        assert_eq!(q1.value1, 0x8877_6655_4433_2211);
        assert_eq!(q1.flags >> 16, 1);
        assert_eq!(q1.flags & 0xFFFF, 0x0042);

        // Mode 2: Power policy.
        let q2 = dispatch_request_with(
            &mut svc,
            &mut ops,
            shield_ctx(),
            DEVICE_MSG_QUERY,
            &encode_query(20, DEVICE_QUERY_POWER),
        );
        assert_eq!(q2.status, 0);
        assert_eq!(q2.handle, 20);
        assert_eq!(q2.value0, PowerState::Active as u64);
        assert_eq!(q2.value1, 0);

        // Mode 3 & DEVICE_MSG_STATS match exact telemetry counters.
        let q3 = dispatch_request_with(
            &mut svc,
            &mut ops,
            shield_ctx(),
            DEVICE_MSG_QUERY,
            &encode_query(0, DEVICE_QUERY_STATS),
        );
        let st = dispatch_request_with(&mut svc, &mut ops, shield_ctx(), DEVICE_MSG_STATS, &[]);
        assert_eq!(q3, st);
        assert_eq!(st.status, 0);
        assert_eq!((st.handle & 0xFFFF_FFFF) as u32, 1);
        assert_eq!((st.handle >> 32) as u32, 1);
        assert_eq!((st.value0 & 0xFFFF_FFFF) as u32, 1);
        assert_eq!((st.value0 >> 32) as u32, 1);

        // Unknown query mode rejected with EINVAL.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                init_ctx(),
                DEVICE_MSG_QUERY,
                &encode_query(bdf, 99),
            )
            .status,
            syscall::EINVAL
        );

        // Checked payload readers reject short slices and overflow.
        assert_eq!(read_u32(&[1, 2, 3], 0), Err(syscall::EINVAL));
        assert_eq!(read_u32(&[1, 2, 3, 4], usize::MAX), Err(syscall::EINVAL));
        assert_eq!(read_u64(&[0; 7], 0), Err(syscall::EINVAL));
        assert_eq!(read_u64(&[0; 8], usize::MAX), Err(syscall::EINVAL));
        assert_eq!(core::mem::size_of::<DeviceReply>(), 64);
    }
}

#[cfg(test)]
mod tests_fb_server {
    use exo_fb_server::framebuffer::Framebuffer;
    use exo_fb_server::protocol::{
        validate_reply_endpoint, FB_MSG_HEARTBEAT, FB_MSG_STATS, FB_REQ_HEADER_SIZE,
        MAX_SURFACES_PER_CLIENT,
    };
    use exo_fb_server::surface_table::{validate_surface_dimensions, SurfaceOps};
    use exo_fb_server::{dispatch_request_with, DispatchContext, FbService};
    use exo_syscall_abi as syscall;
    use std::collections::HashMap;

    struct MockSurfaceOps {
        local_bufs: HashMap<u64, Vec<u8>>,
        remote_bufs: HashMap<(u32, u64), Vec<u8>>,
        next_remote_addr: u64,
        mmap_local_calls: usize,
        munmap_local_calls: Vec<(u64, u64)>,
        map_remote_calls: Vec<(u32, u64)>,
        munmap_remote_calls: Vec<(u32, u64, u64)>,
        copy_calls: Vec<(u32, u64, u64, u64)>,
        fail_map_remote: Option<i64>,
        fail_copy_from_pid: Option<i64>,
    }

    impl MockSurfaceOps {
        fn new() -> Self {
            Self {
                local_bufs: HashMap::new(),
                remote_bufs: HashMap::new(),
                next_remote_addr: 0x7000_0000_0000,
                mmap_local_calls: 0,
                munmap_local_calls: Vec::new(),
                map_remote_calls: Vec::new(),
                munmap_remote_calls: Vec::new(),
                copy_calls: Vec::new(),
                fail_map_remote: None,
                fail_copy_from_pid: None,
            }
        }

        fn fill_remote(&mut self, pid: u32, handle: u64, byte: u8) {
            if let Some(buf) = self.remote_bufs.get_mut(&(pid, handle)) {
                buf.fill(byte);
            }
        }
    }

    impl SurfaceOps for MockSurfaceOps {
        fn mmap_local(&mut self, size_bytes: u64) -> Result<u64, i64> {
            self.mmap_local_calls += 1;
            let buf = vec![0u8; size_bytes as usize];
            let ptr = buf.as_ptr() as u64;
            self.local_bufs.insert(ptr, buf);
            Ok(ptr)
        }

        fn munmap_local(&mut self, addr: u64, size_bytes: u64) -> i64 {
            self.munmap_local_calls.push((addr, size_bytes));
            self.local_bufs.remove(&addr);
            0
        }

        fn map_remote(&mut self, owner_pid: u32, size_bytes: u64) -> Result<u64, i64> {
            self.map_remote_calls.push((owner_pid, size_bytes));
            if let Some(err) = self.fail_map_remote {
                return Err(err);
            }
            let handle = self.next_remote_addr;
            self.next_remote_addr += size_bytes + 0x10000;
            self.remote_bufs
                .insert((owner_pid, handle), vec![0xA5u8; size_bytes as usize]);
            Ok(handle)
        }

        fn munmap_remote(&mut self, owner_pid: u32, addr: u64, size_bytes: u64) -> i64 {
            self.munmap_remote_calls.push((owner_pid, addr, size_bytes));
            self.remote_bufs.remove(&(owner_pid, addr));
            0
        }

        fn copy_from_pid(
            &mut self,
            owner_pid: u32,
            remote_src: u64,
            local_dst: u64,
            len: u64,
        ) -> i64 {
            self.copy_calls.push((owner_pid, remote_src, local_dst, len));
            if let Some(err) = self.fail_copy_from_pid {
                return err;
            }
            for ((pid, base), src_buf) in &self.remote_bufs {
                if *pid == owner_pid
                    && remote_src >= *base
                    && (remote_src - *base).saturating_add(len) <= src_buf.len() as u64
                {
                    let off = (remote_src - *base) as usize;
                    let slice = &src_buf[off..off + len as usize];
                    // SAFETY: `local_dst` points into a live `Vec<u8>` owned by `local_bufs` or
                    // the test framebuffer `shadow` buffer with at least `len` valid bytes.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            slice.as_ptr(),
                            local_dst as *mut u8,
                            len as usize,
                        );
                    }
                    return len as i64;
                }
            }
            syscall::EFAULT
        }

        fn log(&mut self, _msg: &[u8]) {}
    }

    fn make_ctx(pid: u32, class: u8, restrictions: u32) -> DispatchContext {
        DispatchContext {
            sender_pid: pid,
            sender_class: class,
            sender_restrictions: restrictions,
            self_pid: 20,
        }
    }

    fn make_req(msg_type: u32, reply_endpoint: u64, a: u64, b: u64) -> syscall::FbRequest {
        let mut r = syscall::FbRequest::zeroed();
        r.msg_type = msg_type;
        r.reply_endpoint = reply_endpoint;
        r.a = a;
        r.b = b;
        r
    }

    #[test]
    fn test_fb_confinement_sender_auth_and_reply_endpoint_anti_spoofing() {
        let mut svc = FbService::new();
        let mut ops = MockSurfaceOps::new();

        // Direct validate_reply_endpoint invariants.
        assert!(validate_reply_endpoint(40, 0));
        assert!(validate_reply_endpoint(40, 40));
        assert!(validate_reply_endpoint(40, (40u64 << 32) | 7));
        assert!(!validate_reply_endpoint(0, 1));
        assert!(!validate_reply_endpoint(40, 1));
        assert!(!validate_reply_endpoint(40, 20));
        assert!(!validate_reply_endpoint(40, (41u64 << 32) | 1));

        // sender_pid == 0 rejected with EACCES even on heartbeat.
        let hb = make_req(FB_MSG_HEARTBEAT, 0, 0, 0);
        let r0 = dispatch_request_with(
            &mut svc,
            &mut ops,
            make_ctx(0, syscall::SVC_UNKNOWN, 0),
            &hb,
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(r0.status, syscall::EACCES);

        // Forged cross-PID reply_endpoint rejected with EPERM.
        let spoof_req = make_req(syscall::DISPLAY_OP_GET_INFO, 1, 0, 0);
        let r_spoof = dispatch_request_with(
            &mut svc,
            &mut ops,
            make_ctx(40, syscall::SVC_EXOSH, 0),
            &spoof_req,
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(r_spoof.status, syscall::EPERM);

        // SANDBOX_FULL blocked on ALL opcodes including heartbeat.
        let sb_ctx = make_ctx(
            41,
            syscall::SVC_EXO_COMPOSITOR,
            syscall::EXO_RESTRICT_SANDBOX_FULL,
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, sb_ctx, &hb, FB_REQ_HEADER_SIZE).status,
            syscall::EPERM
        );

        // NO_RING1_CRITICAL_IPC allowed on heartbeat, denied on non-heartbeat opcodes.
        let no_r1_ctx = make_ctx(
            41,
            syscall::SVC_EXO_COMPOSITOR,
            syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, no_r1_ctx, &hb, FB_REQ_HEADER_SIZE).status,
            0
        );
        let info_req = make_req(syscall::DISPLAY_OP_GET_INFO, 41, 0, 0);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, no_r1_ctx, &info_req, FB_REQ_HEADER_SIZE)
                .status,
            syscall::EPERM
        );

        // Unauthorized service classes denied on display/console/stats/move/wire opcodes.
        let net_ctx = make_ctx(21, syscall::SVC_NETWORK_SERVER, 0);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                net_ctx,
                &make_req(syscall::DISPLAY_OP_GET_INFO, 21, 0, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                net_ctx,
                &make_req(syscall::FB_MSG_WRITE, 0, 4, 0),
                FB_REQ_HEADER_SIZE + 4,
            )
            .status,
            syscall::EACCES
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                net_ctx,
                &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 21, 64, 64),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                net_ctx,
                &make_req(syscall::DISPLAY_OP_WAYLAND_WIRE, 0, 16, 0),
                FB_REQ_HEADER_SIZE + 16,
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                net_ctx,
                &make_req(FB_MSG_STATS, 21, 0, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(ops.mmap_local_calls, 0);
        assert_eq!(svc.stats_snapshot().denied_requests, 9);
    }

    #[test]
    fn test_fb_surface_creation_bounds_flags_quota_and_root_respawn_unmap() {
        let mut svc = FbService::new();
        let mut ops = MockSurfaceOps::new();

        // Direct dimension validator bounds.
        assert_eq!(validate_surface_dimensions(0, 100), Err(syscall::EINVAL));
        assert_eq!(validate_surface_dimensions(100, 0), Err(syscall::EINVAL));
        assert_eq!(validate_surface_dimensions(4097, 16), Err(syscall::EINVAL));
        assert_eq!(validate_surface_dimensions(16, 4097), Err(syscall::EINVAL));
        assert_eq!(validate_surface_dimensions(4096, 2049), Err(syscall::ENOMEM));
        assert_eq!(validate_surface_dimensions(64, 64), Ok((256, 16384)));

        let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
        let comp_ctx_1 = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
        let comp_ctx_2 = make_ctx(42, syscall::SVC_EXO_COMPOSITOR, 0);

        // Non-compositor cannot allocate root desktop surface.
        let root_req = make_req(
            syscall::DISPLAY_OP_CREATE_SURFACE,
            0,
            syscall::DISPLAY_SURFACE_FLAG_ROOT_DESKTOP | 128,
            64,
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, exosh_ctx, &root_req, FB_REQ_HEADER_SIZE)
                .status,
            syscall::EPERM
        );

        // Undefined high bits in req.a or req.b rejected with EINVAL.
        let bad_flag_a = make_req(
            syscall::DISPLAY_OP_CREATE_SURFACE,
            0,
            (1u64 << 40) | 64,
            64,
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, comp_ctx_1, &bad_flag_a, FB_REQ_HEADER_SIZE)
                .status,
            syscall::EINVAL
        );
        let bad_flag_b = make_req(
            syscall::DISPLAY_OP_CREATE_SURFACE,
            0,
            64,
            (1u64 << 32) | 64,
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, comp_ctx_1, &bad_flag_b, FB_REQ_HEADER_SIZE)
                .status,
            syscall::EINVAL
        );
        assert_eq!(ops.mmap_local_calls, 0);

        // map_remote failure rolls back mmap_local cleanly (zero leak).
        ops.fail_map_remote = Some(syscall::ENOMEM);
        let r_fail = dispatch_request_with(
            &mut svc,
            &mut ops,
            exosh_ctx,
            &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 64, 64),
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(r_fail.status, syscall::ENOMEM);
        assert_eq!(ops.mmap_local_calls, 1);
        assert_eq!(ops.munmap_local_calls.len(), 1);
        assert!(ops.local_bufs.is_empty());
        ops.fail_map_remote = None;

        // Per-PID quota caps non-compositor clients at MAX_SURFACES_PER_CLIENT (4).
        for _ in 0..MAX_SURFACES_PER_CLIENT {
            let r = dispatch_request_with(
                &mut svc,
                &mut ops,
                exosh_ctx,
                &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 32, 32),
                FB_REQ_HEADER_SIZE,
            );
            assert!(r.status > 0);
            assert!(r.len >= 2);
            assert_eq!(r._pad, 128);
        }
        let r_over = dispatch_request_with(
            &mut svc,
            &mut ops,
            exosh_ctx,
            &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 32, 32),
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(r_over.status, syscall::ENOMEM);

        // Root compositor allocates root surface, then respawns under PID 42:
        // stale root surface from PID 41 MUST be unmapped locally AND remotely!
        let r_root1 = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx_1,
            &root_req,
            FB_REQ_HEADER_SIZE,
        );
        assert!(r_root1.status > 0);
        let root1_handle = r_root1.status as u64;
        let local_unmaps_before = ops.munmap_local_calls.len();
        let remote_unmaps_before = ops.munmap_remote_calls.len();

        let r_root2 = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx_2,
            &root_req,
            FB_REQ_HEADER_SIZE,
        );
        assert!(r_root2.status > 0);
        assert_eq!(ops.munmap_local_calls.len(), local_unmaps_before + 1);
        assert_eq!(ops.munmap_remote_calls.len(), remote_unmaps_before + 1);
        assert_eq!(ops.munmap_remote_calls.last().unwrap().0, 41);
        assert_eq!(ops.munmap_remote_calls.last().unwrap().1, root1_handle);
    }

    #[test]
    fn test_fb_surface_destroy_ownership_acl_and_zero_leak() {
        let mut svc = FbService::new();
        let mut ops = MockSurfaceOps::new();

        let owner_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
        let other_ctx = make_ctx(45, syscall::SVC_EXOSH, 0);
        let shield_ctx = make_ctx(9, syscall::SVC_EXO_SHIELD, 0);

        let r1 = dispatch_request_with(
            &mut svc,
            &mut ops,
            owner_ctx,
            &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 64, 64),
            FB_REQ_HEADER_SIZE,
        );
        assert!(r1.status > 0);
        let sid1 = r1.len;
        let r2 = dispatch_request_with(
            &mut svc,
            &mut ops,
            owner_ctx,
            &make_req(syscall::DISPLAY_OP_CREATE_SURFACE, 40, 64, 64),
            FB_REQ_HEADER_SIZE,
        );
        assert!(r2.status > 0);
        let sid2 = r2.len;
        assert_eq!(svc.surfaces.total_allocated_bytes(), 32768);

        // Surface IDs 0 and 1 (system console) cannot be destroyed.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                owner_ctx,
                &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 40, 0, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EINVAL
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                shield_ctx,
                &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 9, 1, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EINVAL
        );

        // Non-owner cannot destroy PID 40's surface.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                other_ctx,
                &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 45, sid1 as u64, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EPERM
        );
        assert!(ops.munmap_local_calls.is_empty());
        assert!(ops.munmap_remote_calls.is_empty());

        // Owner destroys sid1 -> both local and remote mappings released.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                owner_ctx,
                &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 40, sid1 as u64, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            0
        );
        assert_eq!(ops.munmap_local_calls.len(), 1);
        assert_eq!(ops.munmap_remote_calls.len(), 1);

        // Supervisor (ExoShield) destroys sid2 -> both local and remote mappings released.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                shield_ctx,
                &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 9, sid2 as u64, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            0
        );
        assert_eq!(ops.munmap_local_calls.len(), 2);
        assert_eq!(ops.munmap_remote_calls.len(), 2);
        assert!(ops.local_bufs.is_empty());
        assert!(ops.remote_bufs.is_empty());
        assert_eq!(svc.surfaces.total_allocated_bytes(), 0);

        // Destroying missing surface returns ENOENT.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                owner_ctx,
                &make_req(syscall::DISPLAY_OP_DESTROY_SURFACE, 40, sid1 as u64, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::ENOENT
        );
    }

    #[test]
    fn test_fb_commit_damage_bounds_error_propagation_dead_client_and_wayland_wire() {
        let mut svc = FbService::new();
        let mut ops = MockSurfaceOps::new();

        // Backing framebuffer: 64x32 32-bit RGB (8192 bytes).
        let mut mmio = vec![0u8; 64 * 32 * 4];
        let mut shadow = vec![0u8; 64 * 32 * 4];
        let fb = Framebuffer {
            virt_addr: mmio.as_mut_ptr() as u64,
            shadow_addr: shadow.as_mut_ptr() as u64,
            width: 64,
            height: 32,
            stride_pixels: 64,
            bpp: 32,
            format: 0,
            size_bytes: (64 * 32 * 4) as u64,
        };
        svc.configure_framebuffer(fb);

        // DISPLAY_OP_WAYLAND_WIRE from exosh succeeds, updates telemetry, and NEVER hijacks surfaces[0].owner_pid.
        let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
        let wire_rep = dispatch_request_with(
            &mut svc,
            &mut ops,
            exosh_ctx,
            &make_req(syscall::DISPLAY_OP_WAYLAND_WIRE, 0, 12, 0),
            FB_REQ_HEADER_SIZE + 12,
        );
        assert_eq!(wire_rep.status, 1);
        assert_eq!(wire_rep.len, 12);
        assert_eq!(svc.surfaces.surfaces[0].owner_pid, 0);
        assert_eq!(svc.surfaces.wire_messages_processed, 1);

        // Unauthorized peer cannot commit damage to system console surface 1.
        let dev_ctx = make_ctx(6, syscall::SVC_DEVICE_SERVER, 0);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                dev_ctx,
                &make_req(syscall::DISPLAY_OP_COMMIT_DAMAGE, 6, 1u64 << 32, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EACCES
        );

        // Root surface taller than framebuffer (64x48 > 64x32):
        // Full-height commit MUST NOT direct-copy past fb.size_bytes; it copies to s_virt and blits clipped.
        let comp_ctx = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
        let root_rep = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(
                syscall::DISPLAY_OP_CREATE_SURFACE,
                41,
                syscall::DISPLAY_SURFACE_FLAG_ROOT_DESKTOP | 64,
                48,
            ),
            FB_REQ_HEADER_SIZE,
        );
        assert!(root_rep.status > 0);
        let root_sid = root_rep.len;
        let root_handle = root_rep.status as u64;
        ops.fill_remote(41, root_handle, 0x55);

        // Full-surface commit (48 rows > fb.height 32): destination must be s_virt, NOT shadow.
        let c_tall = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(
                syscall::DISPLAY_OP_COMMIT_DAMAGE,
                41,
                (root_sid as u64) << 32,
                0,
            ),
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(c_tall.status, 0);
        assert_ne!(ops.copy_calls.last().unwrap().2, fb.shadow_addr);
        assert!(shadow.iter().all(|&b| b == 0x55));

        // Partial in-bounds band (y=0, h=16 <= fb.height 32): direct_shadow_copy writes straight to shadow!
        ops.fill_remote(41, root_handle, 0x77);
        let c_direct = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(
                syscall::DISPLAY_OP_COMMIT_DAMAGE,
                41,
                (root_sid as u64) << 32,
                (16u64 << 16) | 64,
            ),
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(c_direct.status, 0);
        assert_eq!(ops.copy_calls.last().unwrap().2, fb.shadow_addr);
        assert!(shadow[..(64 * 16 * 4)].iter().all(|&b| b == 0x77));
        assert!(shadow[(64 * 16 * 4)..].iter().all(|&b| b == 0x55));

        // Transient EFAULT from copy_from_pid propagates (not masked as 0) and preserves slot.
        ops.fail_copy_from_pid = Some(syscall::EFAULT);
        let c_efault = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(
                syscall::DISPLAY_OP_COMMIT_DAMAGE,
                41,
                (root_sid as u64) << 32,
                (4u64 << 16) | 64,
            ),
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(c_efault.status, syscall::EFAULT);
        assert!(svc.surfaces.has_active_root_compositor());

        // Dead client (ESRCH) reclaims slot and unmaps BOTH local and remote buffers.
        ops.fail_copy_from_pid = Some(syscall::ESRCH);
        let c_dead = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(
                syscall::DISPLAY_OP_COMMIT_DAMAGE,
                41,
                (root_sid as u64) << 32,
                (4u64 << 16) | 64,
            ),
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(c_dead.status, syscall::ENOENT);
        assert!(!svc.surfaces.has_active_root_compositor());
        assert!(ops.local_bufs.is_empty());
        assert!(ops.remote_bufs.is_empty());
        assert_eq!(ops.munmap_local_calls.len(), 1);
        assert_eq!(ops.munmap_remote_calls.len(), 1);
    }

    #[test]
    fn test_fb_geometry_flush_rect_write_clamping_and_misc_opcodes() {
        // Framebuffer::is_present rejects unsupported bpp, stride < width, and undersized buffer.
        let mut mmio24 = vec![0u8; 9 * 4 * 3];
        let mut shadow24 = vec![0u8; 9 * 4 * 3];
        let bad_bpp = Framebuffer {
            virt_addr: mmio24.as_mut_ptr() as u64,
            shadow_addr: shadow24.as_mut_ptr() as u64,
            width: 9,
            height: 4,
            stride_pixels: 9,
            bpp: 16,
            format: 0,
            size_bytes: (9 * 4 * 3) as u64,
        };
        assert!(!bad_bpp.is_present());
        let bad_size = Framebuffer {
            bpp: 24,
            size_bytes: (9 * 4 * 3 - 1) as u64,
            ..bad_bpp
        };
        assert!(!bad_size.is_present());
        let bad_stride = Framebuffer {
            bpp: 24,
            stride_pixels: 8,
            ..bad_bpp
        };
        assert!(!bad_stride.is_present());

        // Valid 24-bit odd-width (9x4, 108 bytes = 13*8 + 4 trailing bytes!) flush_rect test.
        let fb24 = Framebuffer {
            bpp: 24,
            ..bad_bpp
        };
        assert!(fb24.is_present());
        for (i, b) in shadow24.iter_mut().enumerate() {
            *b = ((i * 7 + 3) & 0xFF) as u8;
        }
        fb24.flush_rect(0, 0, 9, 4);
        assert_eq!(mmio24, shadow24);

        // Partial rect flush on 32-bit odd-width buffer (7x4, 112 bytes).
        let mut mmio32 = vec![0u8; 7 * 4 * 4];
        let mut shadow32 = vec![0xCCu8; 7 * 4 * 4];
        let fb32 = Framebuffer {
            virt_addr: mmio32.as_mut_ptr() as u64,
            shadow_addr: shadow32.as_mut_ptr() as u64,
            width: 7,
            height: 4,
            stride_pixels: 7,
            bpp: 32,
            format: 0,
            size_bytes: (7 * 4 * 4) as u64,
        };
        assert!(fb32.is_present());
        fb32.flush_rect(1, 1, 5, 2);
        // Rows 0 and 3 untouched; rows 1..3 have pixels flushed cleanly.
        assert!(mmio32[..(7 * 4)].iter().all(|&b| b == 0));
        assert!(mmio32[(3 * 7 * 4)..].iter().all(|&b| b == 0));
        assert!(mmio32[(7 * 4)..(7 * 4 + 6 * 4)].iter().all(|&b| b == 0xCC));

        // DISPLAY_OP_GET_INFO returns ENODEV when fb absent, packed geometry when present.
        let mut svc = FbService::new();
        let mut ops = MockSurfaceOps::new();
        let comp_ctx = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                comp_ctx,
                &make_req(syscall::DISPLAY_OP_GET_INFO, 41, 0, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::ENODEV
        );

        svc.configure_framebuffer(fb32);
        svc.set_gpu_hw_active(true);
        let info = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(syscall::DISPLAY_OP_GET_INFO, 41, 0, 0),
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(info.status, (7i64 << 32) | 4i64);
        assert_eq!(info.len, 32);
        assert_eq!(info._pad, 1u32 << 31);

        // FB_MSG_WRITE clamps req.a against received_bytes - FB_REQ_HEADER_SIZE (no stale byte read).
        let tty_ctx = make_ctx(12, syscall::SVC_TTY_SERVER, 0);
        let mut wr = make_req(syscall::FB_MSG_WRITE, 12, 200, 0);
        wr.data[0..5].copy_from_slice(b"hello");
        wr.data[5..20].fill(b'X');
        let wr_rep = dispatch_request_with(
            &mut svc,
            &mut ops,
            tty_ctx,
            &wr,
            FB_REQ_HEADER_SIZE + 5,
        );
        assert_eq!(wr_rep.status, 0);
        assert_eq!(wr_rep.len, 5);

        // DISPLAY_OP_MOVE_WINDOW ACL and bounds.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                tty_ctx,
                &make_req(syscall::DISPLAY_OP_MOVE_WINDOW, 0, 10, 20),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                comp_ctx,
                &make_req(syscall::DISPLAY_OP_MOVE_WINDOW, 0, (u32::MAX as u64) + 1, 20),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EINVAL
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                comp_ctx,
                &make_req(syscall::DISPLAY_OP_MOVE_WINDOW, 0, 10, 20),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            0
        );

        // DISPLAY_OP_SET_BRIGHTNESS -> ENOSYS; unknown opcode -> EINVAL; FB_MSG_STATS accurate.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                comp_ctx,
                &make_req(syscall::DISPLAY_OP_SET_BRIGHTNESS, 41, 50, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::ENOSYS
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                comp_ctx,
                &make_req(0xDEAD_BEEF, 41, 0, 0),
                FB_REQ_HEADER_SIZE,
            )
            .status,
            syscall::EINVAL
        );

        let st = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(FB_MSG_STATS, 41, 0, 0),
            FB_REQ_HEADER_SIZE,
        );
        assert_eq!(st.status & 0xFFFF, 1); // system console surface active
        assert_ne!(st.status & (1 << 17), 0); // fb_present
        assert_ne!(st.status & (1 << 18), 0); // gpu_hw_active
        assert_eq!(st.len, 1); // 1 denied request (tty_ctx MOVE_WINDOW)
        assert_eq!(st._pad, 0); // 0 KiB dynamic surface allocation
    }
}

#[cfg(test)]
mod tests_input_server {
    use exo_input_server::protocol::{
        validate_input_event, validate_reply_endpoint, INPUT_MSG_STATS, INPUT_REQ_ENDPOINT_SIZE,
        INPUT_REQ_FULL_SIZE, INPUT_REQ_MIN_HEADER_SIZE,
    };
    use exo_input_server::queue::INPUT_QUEUE_LEN;
    use exo_input_server::subscribers::{InputOps, MAX_SUBSCRIBERS_PER_PID};
    use exo_input_server::{dispatch_request_with, DispatchContext, InputService};
    use exo_syscall_abi as syscall;
    use std::collections::HashMap;

    struct MockInputOps {
        delivered: Vec<(u64, syscall::InputEventWire, u64)>,
        endpoint_rc: HashMap<u64, i64>,
        restrictions: HashMap<u32, u32>,
    }

    impl MockInputOps {
        fn new() -> Self {
            Self {
                delivered: Vec::new(),
                endpoint_rc: HashMap::new(),
                restrictions: HashMap::new(),
            }
        }
    }

    impl InputOps for MockInputOps {
        fn deliver_reply(
            &mut self,
            endpoint: u64,
            reply: &syscall::InputReply,
            timeout_ms: u64,
        ) -> i64 {
            let rc = self.endpoint_rc.get(&endpoint).copied().unwrap_or(0);
            if rc >= 0 {
                self.delivered.push((endpoint, reply.event, timeout_ms));
            }
            rc
        }

        fn peer_restrictions(&self, pid: u32) -> u32 {
            self.restrictions.get(&pid).copied().unwrap_or(0)
        }
    }

    fn make_ctx(pid: u32, class: u8, restrictions: u32) -> DispatchContext {
        DispatchContext {
            sender_pid: pid,
            sender_class: class,
            sender_restrictions: restrictions,
            self_pid: 11,
        }
    }

    fn kbd_event(code: u16, ascii: u8) -> syscall::InputEventWire {
        syscall::InputEventWire {
            device: syscall::INPUT_DEVICE_KEYBOARD,
            state: syscall::INPUT_KEY_PRESSED,
            code,
            value: 1,
            ascii,
            modifiers: syscall::INPUT_MOD_SHIFT,
            _pad: [0; 4],
        }
    }

    fn mouse_event(code: u16, value: i16) -> syscall::InputEventWire {
        syscall::InputEventWire {
            device: syscall::INPUT_DEVICE_MOUSE,
            state: syscall::INPUT_KEY_PRESSED,
            code,
            value,
            ascii: 0,
            modifiers: 0,
            _pad: [0; 4],
        }
    }

    fn make_req(
        sender_pid: u32,
        msg_type: u32,
        reply_endpoint: u64,
        event: syscall::InputEventWire,
    ) -> syscall::InputRequest {
        syscall::InputRequest {
            sender_pid,
            msg_type,
            reply_endpoint,
            event,
        }
    }

    #[test]
    fn test_input_confinement_sender_auth_and_reply_anti_spoofing() {
        let mut svc = InputService::new();
        let mut ops = MockInputOps::new();

        // Direct validate_reply_endpoint invariants.
        assert!(validate_reply_endpoint(40, 0));
        assert!(validate_reply_endpoint(40, 40));
        assert!(validate_reply_endpoint(40, (40u64 << 32) | 7));
        assert!(!validate_reply_endpoint(0, 1));
        assert!(!validate_reply_endpoint(40, 1));
        assert!(!validate_reply_endpoint(40, 11));
        assert!(!validate_reply_endpoint(40, (41u64 << 32) | 1));

        // sender_pid == 0 rejected with EACCES and no reply.
        let hb = make_req(0, syscall::INPUT_MSG_HEARTBEAT, 0, syscall::InputEventWire::default());
        let r0 = dispatch_request_with(
            &mut svc,
            &mut ops,
            make_ctx(0, syscall::SVC_UNKNOWN, 0),
            &hb,
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(r0.reply.status, syscall::EACCES);
        assert_eq!(r0.reply_target, 0);

        // Truncated frame (< 8 bytes) rejected with EINVAL and no reply.
        let r_short = dispatch_request_with(
            &mut svc,
            &mut ops,
            make_ctx(40, syscall::SVC_EXOSH, 0),
            &hb,
            INPUT_REQ_MIN_HEADER_SIZE - 1,
        );
        assert_eq!(r_short.reply.status, syscall::EINVAL);
        assert_eq!(r_short.reply_target, 0);

        // Forged cross-PID reply_endpoint rejected with EPERM and no reply.
        let spoof = make_req(40, syscall::INPUT_MSG_ATTACH, 1, syscall::InputEventWire::default());
        let r_spoof = dispatch_request_with(
            &mut svc,
            &mut ops,
            make_ctx(40, syscall::SVC_EXOSH, 0),
            &spoof,
            INPUT_REQ_ENDPOINT_SIZE,
        );
        assert_eq!(r_spoof.reply.status, syscall::EPERM);
        assert_eq!(r_spoof.reply_target, 0);

        // Attach exosh first, then quarantine it: SANDBOX_FULL blocks EVEN heartbeat
        // and immediately detaches exosh's active subscription.
        let exosh_ep = (40u64 << 32) | 0x494E_5001;
        let att = make_req(40, syscall::INPUT_MSG_ATTACH, exosh_ep, syscall::InputEventWire::default());
        let r_att = dispatch_request_with(
            &mut svc,
            &mut ops,
            make_ctx(40, syscall::SVC_EXOSH, 0),
            &att,
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(r_att.reply.status, 0);
        assert_eq!(r_att.reply_target, 0);
        assert_eq!(svc.subscribers.active_count(), 1);

        let sb_ctx = make_ctx(40, syscall::SVC_EXOSH, syscall::EXO_RESTRICT_SANDBOX_FULL);
        let r_sb = dispatch_request_with(
            &mut svc,
            &mut ops,
            sb_ctx,
            &make_req(40, syscall::INPUT_MSG_HEARTBEAT, 40, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(r_sb.reply.status, syscall::EPERM);
        assert_eq!(svc.subscribers.active_count(), 0);

        // NO_RING1_CRITICAL_IPC allowed on heartbeat, denied on POLL/ATTACH/STATS.
        let no_r1_ctx = make_ctx(
            41,
            syscall::SVC_EXO_COMPOSITOR,
            syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                no_r1_ctx,
                &make_req(41, syscall::INPUT_MSG_HEARTBEAT, 41, syscall::InputEventWire::default()),
                INPUT_REQ_MIN_HEADER_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                no_r1_ctx,
                &make_req(41, syscall::INPUT_MSG_POLL, 41, syscall::InputEventWire::default()),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EPERM
        );

        // Unauthorized classes denied on PUSH, POLL, ATTACH, DETACH, GRAB_KBD, STATS;
        // VAR-15 unknown opcodes (1, 5) rejected with EINVAL.
        let net_ctx = make_ctx(21, syscall::SVC_NETWORK_SERVER, 0);
        for op in [
            syscall::INPUT_MSG_PUSH,
            syscall::INPUT_MSG_POLL,
            syscall::INPUT_MSG_ATTACH,
            syscall::INPUT_MSG_DETACH,
            syscall::INPUT_MSG_GRAB_KBD,
            INPUT_MSG_STATS,
        ] {
            let ep = if op == syscall::INPUT_MSG_ATTACH { (21u64 << 32) | 1 } else { 21 };
            let r = dispatch_request_with(
                &mut svc,
                &mut ops,
                net_ctx,
                &make_req(21, op, ep, kbd_event(0x1E, b'a')),
                INPUT_REQ_FULL_SIZE,
            );
            assert_eq!(r.reply.status, syscall::EPERM, "op {:#x} must fail with EPERM", op);
        }
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                net_ctx,
                &make_req(21, 1, 21, syscall::InputEventWire::default()),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EINVAL
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                net_ctx,
                &make_req(21, 5, 21, syscall::InputEventWire::default()),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EINVAL
        );
    }

    #[test]
    fn test_input_producer_acl_event_validation_and_queue_device_filtering() {
        let mut svc = InputService::new();
        let mut ops = MockInputOps::new();

        // Direct event wire validator checks.
        assert!(validate_input_event(&kbd_event(0x1E, b'a')));
        assert!(validate_input_event(&mouse_event(0x0110, 5)));
        let mut bad_dev = kbd_event(0x1E, b'a');
        bad_dev.device = 3;
        assert!(!validate_input_event(&bad_dev));
        let mut bad_state = kbd_event(0x1E, b'a');
        bad_state.state = 2;
        assert!(!validate_input_event(&bad_state));
        let mut bad_mod = kbd_event(0x1E, b'a');
        bad_mod.modifiers = 0x10;
        assert!(!validate_input_event(&bad_mod));

        let ps2_ctx = make_ctx(17, syscall::SVC_PS2_DRIVER, 0);
        let usb_ctx = make_ctx(18, syscall::SVC_USB_SERVER, 0);
        let fb_ctx = make_ctx(20, syscall::SVC_FB_SERVER, 0);
        let tty_ctx = make_ctx(12, syscall::SVC_TTY_SERVER, 0);
        let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);

        // Unauthorized caller pushing malformed event STILL gets EPERM (auth before validation).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                exosh_ctx,
                &make_req(40, syscall::INPUT_MSG_PUSH, 40, bad_dev),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EPERM
        );

        // Authorized producer pushing malformed event gets EINVAL.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 17, bad_mod),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EINVAL
        );

        // fb_server may inject keyboard paste events, NOT mouse events.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                fb_ctx,
                &make_req(20, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 10)),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EPERM
        );
        let r_fb_kbd = dispatch_request_with(
            &mut svc,
            &mut ops,
            fb_ctx,
            &make_req(20, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'A')),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(r_fb_kbd.reply.status, 0);
        assert_eq!(r_fb_kbd.reply_target, 0); // fire-and-forget

        // Queue mixed mouse + keyboard events with no subscribers attached.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 11)),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                usb_ctx,
                &make_req(18, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x30, b'B')),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                usb_ctx,
                &make_req(18, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0111, -4)),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(svc.queue.len(), 4);

        // Keyboard-only subscriber (tty_server) pops ONLY keyboard events in FIFO order,
        // leaving mouse events untouched!
        let p1 = dispatch_request_with(
            &mut svc,
            &mut ops,
            tty_ctx,
            &make_req(12, syscall::INPUT_MSG_POLL, 12, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(p1.reply.status, 0);
        assert_eq!(p1.reply.event.ascii, b'A');
        let p2 = dispatch_request_with(
            &mut svc,
            &mut ops,
            tty_ctx,
            &make_req(12, syscall::INPUT_MSG_POLL, 12, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(p2.reply.status, 0);
        assert_eq!(p2.reply.event.ascii, b'B');
        let p3 = dispatch_request_with(
            &mut svc,
            &mut ops,
            tty_ctx,
            &make_req(12, syscall::INPUT_MSG_POLL, 12, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(p3.reply.status, syscall::EAGAIN);
        assert_eq!(svc.queue.len(), 2);

        // Mouse-only subscriber (fb_server) pops the 2 mouse events in exact FIFO order!
        let m1 = dispatch_request_with(
            &mut svc,
            &mut ops,
            fb_ctx,
            &make_req(20, syscall::INPUT_MSG_POLL, 20, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(m1.reply.status, 0);
        assert_eq!(m1.reply.event.value, 11);
        let m2 = dispatch_request_with(
            &mut svc,
            &mut ops,
            fb_ctx,
            &make_req(20, syscall::INPUT_MSG_POLL, 20, syscall::InputEventWire::default()),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(m2.reply.status, 0);
        assert_eq!(m2.reply.event.value, -4);
        assert!(svc.queue.is_empty());

        // Queue overflow beyond INPUT_QUEUE_LEN returns ENOBUFS and increments dropped_events.
        for _ in 0..INPUT_QUEUE_LEN {
            assert_eq!(
                dispatch_request_with(
                    &mut svc,
                    &mut ops,
                    ps2_ctx,
                    &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'x')),
                    INPUT_REQ_FULL_SIZE,
                )
                .reply
                .status,
                0
            );
        }
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'y')),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::ENOBUFS
        );
        assert_eq!(svc.stats_snapshot().dropped_events, 1);
    }

    #[test]
    fn test_input_class_based_routing_per_pid_quota_and_quarantine_eviction() {
        let mut svc = InputService::new();
        let mut ops = MockInputOps::new();

        let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
        let fb_ctx = make_ctx(20, syscall::SVC_FB_SERVER, 0);
        let comp_ctx = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
        let ps2_ctx = make_ctx(17, syscall::SVC_PS2_DRIVER, 0);

        // Deliberately pick non-standard channel numbers: routing MUST obey ServiceClass!
        let exosh_ep1 = (40u64 << 32) | 0x9999;
        let exosh_ep2 = (40u64 << 32) | 0x999A;
        let exosh_ep3 = (40u64 << 32) | 0x999B;
        let fb_ep = (20u64 << 32) | 0x8888;
        let comp_ep = (41u64 << 32) | 0x434F_4D50;

        for (ctx, ep) in [(exosh_ctx, exosh_ep1), (fb_ctx, fb_ep), (comp_ctx, comp_ep)] {
            let r = dispatch_request_with(
                &mut svc,
                &mut ops,
                ctx,
                &make_req(ctx.sender_pid, syscall::INPUT_MSG_ATTACH, ep, syscall::InputEventWire::default()),
                INPUT_REQ_FULL_SIZE,
            );
            assert_eq!(r.reply.status, 0);
            assert_eq!(r.reply_target, 0);
        }

        // Per-PID quota caps exosh at MAX_SUBSCRIBERS_PER_PID (2); idempotent refresh succeeds.
        assert_eq!(MAX_SUBSCRIBERS_PER_PID, 2);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                exosh_ctx,
                &make_req(40, syscall::INPUT_MSG_ATTACH, exosh_ep1, syscall::InputEventWire::default()),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                exosh_ctx,
                &make_req(40, syscall::INPUT_MSG_ATTACH, exosh_ep2, syscall::InputEventWire::default()),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                exosh_ctx,
                &make_req(40, syscall::INPUT_MSG_ATTACH, exosh_ep3, syscall::InputEventWire::default()),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::ENOMEM
        );

        // Mouse event delivered ONLY to fb_server + exo_compositor, NEVER to exosh!
        ops.delivered.clear();
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 7)),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        let mouse_targets: Vec<u64> = ops.delivered.iter().map(|(ep, _, _)| *ep).collect();
        assert_eq!(mouse_targets, vec![fb_ep, comp_ep]);

        // Keyboard event delivered ONLY to exosh + exo_compositor, NEVER to fb_server!
        ops.delivered.clear();
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'k')),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        let kbd_targets: Vec<u64> = ops.delivered.iter().map(|(ep, _, _)| *ep).collect();
        assert_eq!(kbd_targets, vec![exosh_ep1, comp_ep, exosh_ep2]);

        // Quarantining exosh (PID 40) immediately stops delivery and evicts BOTH its slots!
        ops.restrictions.insert(40, syscall::EXO_RESTRICT_SANDBOX_FULL);
        ops.delivered.clear();
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1F, b's')),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        let kbd_after_quarantine: Vec<u64> = ops.delivered.iter().map(|(ep, _, _)| *ep).collect();
        assert_eq!(kbd_after_quarantine, vec![comp_ep]);
        assert_eq!(svc.subscribers.pid_subscription_count(40), 0);

        // Transient EAGAIN does NOT evict fb_ep; dead ESRCH DOES evict fb_ep.
        ops.endpoint_rc.insert(fb_ep, syscall::EAGAIN);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 1)),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(svc.subscribers.pid_subscription_count(20), 1);

        ops.endpoint_rc.insert(fb_ep, syscall::ESRCH);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, mouse_event(0x0110, 2)),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(svc.subscribers.pid_subscription_count(20), 0);
    }

    #[test]
    fn test_input_kbd_focus_anti_hijack_no_backpressure_leak_and_supervisor_detach() {
        let mut svc = InputService::new();
        let mut ops = MockInputOps::new();

        let exosh_ctx = make_ctx(40, syscall::SVC_EXOSH, 0);
        let tty_ctx = make_ctx(12, syscall::SVC_TTY_SERVER, 0);
        let fb_ctx = make_ctx(20, syscall::SVC_FB_SERVER, 0);
        let comp_ctx = make_ctx(41, syscall::SVC_EXO_COMPOSITOR, 0);
        let shield_ctx = make_ctx(9, syscall::SVC_EXO_SHIELD, 0);
        let ps2_ctx = make_ctx(17, syscall::SVC_PS2_DRIVER, 0);

        let exosh_ep = (40u64 << 32) | 1;
        let comp_ep = (41u64 << 32) | 0x434F_4D50;
        let fb_ep = (20u64 << 32) | 1;

        for (ctx, ep) in [(exosh_ctx, exosh_ep), (comp_ctx, comp_ep), (fb_ctx, fb_ep)] {
            assert_eq!(
                dispatch_request_with(
                    &mut svc,
                    &mut ops,
                    ctx,
                    &make_req(ctx.sender_pid, syscall::INPUT_MSG_ATTACH, ep, syscall::InputEventWire::default()),
                    INPUT_REQ_FULL_SIZE,
                )
                .reply
                .status,
                0
            );
        }

        // exosh and tty_server CANNOT grab or clear exclusive keyboard focus!
        let mut grab_ev = syscall::InputEventWire::default();
        grab_ev.device = syscall::INPUT_DEVICE_KEYBOARD;
        grab_ev.value = 1;
        let mut release_ev = grab_ev;
        release_ev.value = 0;

        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                exosh_ctx,
                &make_req(40, syscall::INPUT_MSG_GRAB_KBD, exosh_ep, grab_ev),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                tty_ctx,
                &make_req(12, syscall::INPUT_MSG_GRAB_KBD, 0, release_ev),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EPERM
        );

        // Compositor grab with reply_endpoint == 0 rejected with EINVAL.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                comp_ctx,
                &make_req(41, syscall::INPUT_MSG_GRAB_KBD, 0, grab_ev),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EINVAL
        );

        // Compositor grabs exclusive keyboard focus cleanly (reply suppressed on stream ep).
        let r_grab = dispatch_request_with(
            &mut svc,
            &mut ops,
            comp_ctx,
            &make_req(41, syscall::INPUT_MSG_GRAB_KBD, comp_ep, grab_ev),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(r_grab.reply.status, 0);
        assert_eq!(r_grab.reply_target, 0);
        assert_eq!(svc.subscribers.kbd_focus_endpoint(), comp_ep);

        // Non-owner (fb_server) CANNOT release compositor's keyboard focus!
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                fb_ctx,
                &make_req(20, syscall::INPUT_MSG_GRAB_KBD, 0, release_ev),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            syscall::EPERM
        );
        assert_eq!(svc.subscribers.kbd_focus_endpoint(), comp_ep);

        // While focused, keyboard goes ONLY to comp_ep (NOT exosh), while mouse still goes to fb_ep + comp_ep.
        ops.delivered.clear();
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'p')),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(ops.delivered.len(), 1);
        assert_eq!(ops.delivered[0].0, comp_ep);

        // CRITICAL SECURITY INVARIANT: transient backpressure (EAGAIN) on focused comp_ep
        // MUST NOT leak the keystroke to background exosh or the shared InputQueue!
        ops.delivered.clear();
        ops.endpoint_rc.insert(comp_ep, syscall::EAGAIN);
        let r_bp = dispatch_request_with(
            &mut svc,
            &mut ops,
            ps2_ctx,
            &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b's')),
            INPUT_REQ_FULL_SIZE,
        );
        assert_eq!(r_bp.reply.status, syscall::EAGAIN);
        assert!(ops.delivered.is_empty(), "focused keystroke leaked on EAGAIN!");
        assert!(svc.queue.is_empty(), "focused keystroke leaked into shared InputQueue!");
        assert_eq!(svc.subscribers.kbd_focus_endpoint(), comp_ep);
        assert_eq!(svc.stats_snapshot().dropped_events, 1);

        // Dead focus holder (ESRCH) clears focus and falls back to live broadcast subscribers (exosh).
        ops.endpoint_rc.insert(comp_ep, syscall::ESRCH);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                ps2_ctx,
                &make_req(17, syscall::INPUT_MSG_PUSH, 0, kbd_event(0x1E, b'z')),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(svc.subscribers.kbd_focus_endpoint(), 0);
        assert_eq!(ops.delivered.len(), 1);
        assert_eq!(ops.delivered[0].0, exosh_ep);

        // Supervisor (ExoShield) can forcibly detach PID 40 via INPUT_MSG_DETACH and query STATS.
        let mut detach_ev = syscall::InputEventWire::default();
        detach_ev._pad = 40u32.to_le_bytes();
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                shield_ctx,
                &make_req(9, syscall::INPUT_MSG_DETACH, 0, detach_ev),
                INPUT_REQ_FULL_SIZE,
            )
            .reply
            .status,
            0
        );
        assert_eq!(svc.subscribers.pid_subscription_count(40), 0);

        let st = dispatch_request_with(
            &mut svc,
            &mut ops,
            shield_ctx,
            &make_req(9, INPUT_MSG_STATS, 9, syscall::InputEventWire::default()),
            INPUT_REQ_MIN_HEADER_SIZE,
        );
        assert_eq!(st.reply.status & 0xFFFF, 1); // only fb_ep remains active
        assert_eq!((st.reply.status >> 16) & 1, 0); // focus cleared
        assert_eq!((st.reply.status >> 32) & 0x7FFF_FFFF, 1); // 1 dropped event (backpressure)
        assert_eq!(u32::from_le_bytes(st.reply._pad), 3); // 3 denied (exosh grab, tty release, fb release)
    }
}

#[cfg(test)]
mod tests_tty_server {
    use exo_syscall_abi as syscall;
    use exo_tty_server::protocol::{
        decode_tty_request, parse_raw_call, validate_reply_endpoint, RawCallHeader, EINTR, ENOTTY,
        IOCTL_TCGETS, IOCTL_TCSETS, IOCTL_TIOCSPGRP, RAW_CALL_HEADER_SIZE, RAW_CALL_MAGIC, SIGINT,
        SIGNAL_EOF, TTY_MSG_HEARTBEAT, TTY_MSG_STATS, TTY_REQ_FULL_SIZE, TTY_REQ_HEADER_SIZE,
    };
    use exo_tty_server::{TtyOps, TtyService};
    use std::collections::HashMap;

    struct MockTtyOps {
        console: Vec<u8>,
        bells: usize,
        signals: Vec<(u32, u32)>,
        raw_replies: Vec<(u64, u64, syscall::TtyReply)>,
        direct_replies: Vec<(u32, u64, syscall::TtyReply)>,
        classes: HashMap<u32, u8>,
        restrictions: HashMap<u32, u32>,
        fail_raw_reply: HashMap<u64, i64>,
        fail_signal: HashMap<u32, i64>,
    }

    impl MockTtyOps {
        fn new() -> Self {
            let mut classes = HashMap::new();
            classes.insert(1, syscall::SVC_INIT_SERVER);
            classes.insert(9, syscall::SVC_EXO_SHIELD);
            classes.insert(11, syscall::SVC_INPUT_SERVER);
            classes.insert(12, syscall::SVC_TTY_SERVER);
            classes.insert(17, syscall::SVC_PS2_DRIVER);
            classes.insert(20, syscall::SVC_FB_SERVER);
            classes.insert(40, syscall::SVC_EXOSH);
            classes.insert(41, syscall::SVC_EXO_COMPOSITOR);
            classes.insert(45, syscall::SVC_FB_SERVER); // respawned Ring 1 server with PID > 19
            Self {
                console: Vec::new(),
                bells: 0,
                signals: Vec::new(),
                raw_replies: Vec::new(),
                direct_replies: Vec::new(),
                classes,
                restrictions: HashMap::new(),
                fail_raw_reply: HashMap::new(),
                fail_signal: HashMap::new(),
            }
        }
    }

    impl TtyOps for MockTtyOps {
        fn console_write(&mut self, bytes: &[u8]) {
            self.console.extend_from_slice(bytes);
        }

        fn play_bell(&mut self) {
            self.bells += 1;
        }

        fn send_signal(&mut self, pid: u32, sig: u32) -> i64 {
            self.signals.push((pid, sig));
            self.fail_signal.get(&pid).copied().unwrap_or(0)
        }

        fn send_raw_call_reply(
            &mut self,
            reply_ep: u64,
            cookie: u64,
            reply: &syscall::TtyReply,
        ) -> i64 {
            let rc = self.fail_raw_reply.get(&reply_ep).copied().unwrap_or(0);
            if rc >= 0 {
                self.raw_replies.push((reply_ep, cookie, *reply));
            }
            rc
        }

        fn send_tty_reply(
            &mut self,
            sender_pid: u32,
            reply_ep: u64,
            reply: &syscall::TtyReply,
        ) -> i64 {
            self.direct_replies.push((sender_pid, reply_ep, *reply));
            0
        }

        fn peer_class(&self, pid: u32) -> u8 {
            self.classes
                .get(&pid)
                .copied()
                .unwrap_or(syscall::SVC_UNKNOWN)
        }

        fn peer_restrictions(&self, pid: u32) -> u32 {
            self.restrictions.get(&pid).copied().unwrap_or(0)
        }
    }

    fn encode_tty_req(req: &syscall::TtyRequest) -> Vec<u8> {
        let mut out = vec![0u8; TTY_REQ_FULL_SIZE];
        out[0..4].copy_from_slice(&req.sender_pid.to_le_bytes());
        out[4..8].copy_from_slice(&req.msg_type.to_le_bytes());
        out[8..16].copy_from_slice(&req.reply_endpoint.to_le_bytes());
        out[16..24].copy_from_slice(&req.a.to_le_bytes());
        out[24..32].copy_from_slice(&req.b.to_le_bytes());
        out[32..].copy_from_slice(&req.data);
        out
    }

    fn encode_raw_call(reply_ep: u64, cookie: u64, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; RAW_CALL_HEADER_SIZE + payload.len()];
        out[0..4].copy_from_slice(&RAW_CALL_MAGIC.to_le_bytes());
        out[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        out[8..16].copy_from_slice(&cookie.to_le_bytes());
        out[16..24].copy_from_slice(&reply_ep.to_le_bytes());
        out[RAW_CALL_HEADER_SIZE..].copy_from_slice(payload);
        out
    }

    fn make_req(sender_pid: u32, msg_type: u32, reply_ep: u64, a: u64, b: u64) -> syscall::TtyRequest {
        let mut r = syscall::TtyRequest::zeroed();
        r.sender_pid = sender_pid;
        r.msg_type = msg_type;
        r.reply_endpoint = reply_ep;
        r.a = a;
        r.b = b;
        r
    }

    #[test]
    fn test_tty_confinement_raw_call_anti_spoofing_and_reply_validation() {
        let mut svc = TtyService::new();
        let mut ops = MockTtyOps::new();

        assert!(validate_reply_endpoint(40, 0));
        assert!(validate_reply_endpoint(40, 40));
        assert!(validate_reply_endpoint(40, (40u64 << 32) | 3));
        assert!(!validate_reply_endpoint(0, 1));
        assert!(!validate_reply_endpoint(40, 1));
        assert!(!validate_reply_endpoint(40, (41u64 << 32) | 3));

        // Forged RawCallHeader with non-ephemeral reply_ep (missing bit 63) or cookie==0 rejected!
        let req = make_req(40, syscall::TTY_MSG_WRITE, 0, 0, 0);
        let req_bytes = encode_tty_req(&req);
        let forged_raw = encode_raw_call(1, 0xABCD, &req_bytes);
        assert!(parse_raw_call(&forged_raw).is_none());
        svc.dispatch_frame_with(&mut ops, &forged_raw);
        assert!(ops.raw_replies.is_empty());

        let zero_cookie_raw = encode_raw_call((1u64 << 63) | 7, 0, &req_bytes);
        assert!(parse_raw_call(&zero_cookie_raw).is_none());
        svc.dispatch_frame_with(&mut ops, &zero_cookie_raw);
        assert!(ops.raw_replies.is_empty());

        // Bare TtyRequest with sender_pid==0 or forged cross-PID reply_endpoint dropped silently.
        let pid0 = encode_tty_req(&make_req(0, TTY_MSG_HEARTBEAT, 0, 0, 0));
        svc.dispatch_frame_with(&mut ops, &pid0);
        assert!(ops.direct_replies.is_empty());

        let spoof_direct = encode_tty_req(&make_req(40, TTY_MSG_HEARTBEAT, 1, 0, 0));
        svc.dispatch_frame_with(&mut ops, &spoof_direct);
        assert!(ops.direct_replies.is_empty());

        // SANDBOX_FULL blocked even on TTY_MSG_HEARTBEAT.
        ops.restrictions.insert(40, syscall::EXO_RESTRICT_SANDBOX_FULL);
        let hb_sb = make_req(40, TTY_MSG_HEARTBEAT, 40, 0, 0);
        assert_eq!(
            svc.dispatch_request_with(&mut ops, &hb_sb, 0, None)
                .unwrap()
                .status,
            syscall::EPERM
        );

        // NO_RING1_CRITICAL_IPC allowed on heartbeat, denied on WRITE/READ_LINE/IOCTL/STATS.
        ops.restrictions
            .insert(40, syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC);
        assert_eq!(
            svc.dispatch_request_with(&mut ops, &hb_sb, 0, None)
                .unwrap()
                .status,
            0
        );
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_WRITE, 40, 0, 0),
                0,
                None,
            )
            .unwrap()
            .status,
            syscall::EPERM
        );
        ops.restrictions.remove(&40);

        // Unauthorized callers denied on TTY_MSG_INPUT_BYTE and TTY_MSG_STATS; VAR-15 opcode 2 -> EINVAL.
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_INPUT_BYTE, 40, b'A' as u64, 0),
                0,
                None,
            )
            .unwrap()
            .status,
            syscall::EPERM
        );
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, TTY_MSG_STATS, 40, 0, 0),
                0,
                None,
            )
            .unwrap()
            .status,
            syscall::EPERM
        );
        assert_eq!(
            svc.dispatch_request_with(&mut ops, &make_req(50, 2, 50, b'A' as u64, 0), 0, None)
                .unwrap()
                .status,
            syscall::EINVAL
        );
        // Authorized injector with out-of-range byte > 255 gets EINVAL.
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(11, syscall::TTY_MSG_INPUT_BYTE, 11, 0x1FF, 0),
                0,
                None,
            )
            .unwrap()
            .status,
            syscall::EINVAL
        );
    }

    #[test]
    fn test_tty_tiocspgrp_protects_respawned_ring1_servers_and_background_jobs() {
        let mut svc = TtyService::new();
        let mut ops = MockTtyOps::new();

        // Respawned Ring 1 server (PID 45 > 19, SVC_FB_SERVER) reading via RawCall MUST NOT
        // become foreground_pid!
        let fb_hdr = RawCallHeader {
            magic: RAW_CALL_MAGIC,
            payload_len: TTY_REQ_FULL_SIZE as u32,
            cookie: 101,
            reply_ep: (1u64 << 63) | 101,
        };
        let r_fb = svc.dispatch_request_with(
            &mut ops,
            &make_req(45, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
            0,
            Some(fb_hdr),
        );
        assert!(r_fb.is_none()); // queued as pending read
        assert_eq!(svc.stats_snapshot().foreground_pid, 0);

        // TIOCSPGRP rejects > u32::MAX (EINVAL), PID <= 2, and Ring 1/Stratum 2 classes (EPERM).
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TIOCSPGRP, (u32::MAX as u64) + 1),
                0,
                None,
            )
            .unwrap()
            .status,
            syscall::EINVAL
        );
        for protected_pid in [1u64, 2, 11, 20, 41, 45] {
            assert_eq!(
                svc.dispatch_request_with(
                    &mut ops,
                    &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TIOCSPGRP, protected_pid),
                    0,
                    None,
                )
                .unwrap()
                .status,
                syscall::EPERM,
                "protected PID {} must never become foreground",
                protected_pid
            );
        }

        // exosh (session manager) sets foreground_pid to unprivileged child PID 50.
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TIOCSPGRP, 50),
                0,
                None,
            )
            .unwrap()
            .status,
            0
        );
        assert_eq!(svc.stats_snapshot().foreground_pid, 50);

        // Unrelated background job PID 60 CANNOT clear (0) or steal PID 50's foreground!
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(60, syscall::TTY_MSG_IOCTL, 60, IOCTL_TIOCSPGRP, 0),
                0,
                None,
            )
            .unwrap()
            .status,
            syscall::EPERM
        );
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(60, syscall::TTY_MSG_IOCTL, 60, IOCTL_TIOCSPGRP, 51),
                0,
                None,
            )
            .unwrap()
            .status,
            syscall::EPERM
        );
        assert_eq!(svc.stats_snapshot().foreground_pid, 50);

        // PID 50 itself CAN reset foreground_pid to 0.
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(50, syscall::TTY_MSG_IOCTL, 50, IOCTL_TIOCSPGRP, 0),
                0,
                None,
            )
            .unwrap()
            .status,
            0
        );
        assert_eq!(svc.stats_snapshot().foreground_pid, 0);

        // TCSETS validates mode_bits <= 3; unknown ioctl returns ENOTTY.
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TCSETS, 4),
                0,
                None,
            )
            .unwrap()
            .status,
            syscall::EINVAL
        );
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TCSETS, 1),
                0,
                None,
            )
            .unwrap()
            .status,
            0
        );
        let get = svc
            .dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TCGETS, 0),
                0,
                None,
            )
            .unwrap();
        assert_eq!(get.status, 0);
        assert_eq!(get.signal, 1); // echo=1, canonical=0
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_IOCTL, 40, 0x9999, 0),
                0,
                None,
            )
            .unwrap()
            .status,
            ENOTTY
        );
    }

    #[test]
    fn test_tty_ctrl_c_multi_reader_single_sigint_ctrl_d_eof_and_dead_reader_restore() {
        let mut svc = TtyService::new();
        let mut ops = MockTtyOps::new();

        // Queue 3 blocked readers: PID 50 (twice) and PID 51, plus a protected PID 45 (fb_server).
        for (idx, pid) in [(1u64, 50u32), (2, 50), (3, 51), (4, 45)] {
            let hdr = RawCallHeader {
                magic: RAW_CALL_MAGIC,
                payload_len: TTY_REQ_FULL_SIZE as u32,
                cookie: idx,
                reply_ep: (1u64 << 63) | idx,
            };
            assert!(svc
                .dispatch_request_with(
                    &mut ops,
                    &make_req(pid, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
                    0,
                    Some(hdr),
                )
                .is_none());
        }
        assert_eq!(svc.stats_snapshot().pending_reads, 4);
        assert_eq!(svc.stats_snapshot().foreground_pid, 51);

        // Ctrl+C wakes ALL 4 readers with EINTR, sends SIGINT ONCE to PID 50 and ONCE to PID 51,
        // and NEVER sends SIGINT to protected Ring 1 PID 45!
        let r_int = svc.handle_input_with(&mut ops, 0x03);
        assert_eq!(r_int.signal, SIGINT);
        assert_eq!(svc.stats_snapshot().pending_reads, 0);
        assert_eq!(ops.raw_replies.len(), 4);
        assert!(ops
            .raw_replies
            .iter()
            .all(|(_, _, rep)| rep.status == EINTR && rep.signal == SIGINT));
        assert_eq!(ops.signals, vec![(50, SIGINT), (51, SIGINT)]);

        // Dead foreground PID (ESRCH) is automatically cleared on Ctrl+C.
        ops.fail_signal.insert(51, syscall::ESRCH);
        ops.signals.clear();
        let _ = svc.handle_input_with(&mut ops, 0x03);
        assert_eq!(svc.stats_snapshot().foreground_pid, 0);

        // Ctrl+D (EOF) wakes blocked reader with status=0, signal=4, len=0!
        ops.raw_replies.clear();
        let eof_ep = (1u64 << 63) | 500;
        let eof_hdr = RawCallHeader {
            magic: RAW_CALL_MAGIC,
            payload_len: TTY_REQ_FULL_SIZE as u32,
            cookie: 500,
            reply_ep: eof_ep,
        };
        assert!(svc
            .dispatch_request_with(
                &mut ops,
                &make_req(52, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
                0,
                Some(eof_hdr),
            )
            .is_none());
        let _ = svc.handle_input_with(&mut ops, 0x04);
        assert_eq!(ops.raw_replies.len(), 1);
        assert_eq!(ops.raw_replies[0].0, eof_ep);
        assert_eq!(ops.raw_replies[0].2.status, 0);
        assert_eq!(ops.raw_replies[0].2.signal, SIGNAL_EOF);
        assert_eq!(ops.raw_replies[0].2.len, 0);

        // Dead-reader skipping & line restoration when all pending readers expired!
        ops.raw_replies.clear();
        let dead_ep = (1u64 << 63) | 601;
        let live_ep = (1u64 << 63) | 602;
        ops.fail_raw_reply.insert(dead_ep, syscall::ENOENT);
        for (ep, cookie) in [(dead_ep, 601u64), (live_ep, 602u64)] {
            let hdr = RawCallHeader {
                magic: RAW_CALL_MAGIC,
                payload_len: TTY_REQ_FULL_SIZE as u32,
                cookie,
                reply_ep: ep,
            };
            assert!(svc
                .dispatch_request_with(
                    &mut ops,
                    &make_req(52, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
                    0,
                    Some(hdr),
                )
                .is_none());
        }
        for &b in b"hi\n" {
            let _ = svc.handle_input_with(&mut ops, b);
        }
        assert_eq!(ops.raw_replies.len(), 1);
        assert_eq!(ops.raw_replies[0].0, live_ep);
        assert_eq!(&ops.raw_replies[0].2.data[..3], b"hi\n");

        // Now queue ONLY a dead reader: typed line MUST be restored into `ready` buffer!
        ops.raw_replies.clear();
        let dead2_ep = (1u64 << 63) | 603;
        ops.fail_raw_reply.insert(dead2_ep, syscall::ENOENT);
        let dead2_hdr = RawCallHeader {
            magic: RAW_CALL_MAGIC,
            payload_len: TTY_REQ_FULL_SIZE as u32,
            cookie: 603,
            reply_ep: dead2_ep,
        };
        assert!(svc
            .dispatch_request_with(
                &mut ops,
                &make_req(52, syscall::TTY_MSG_READ_LINE, 0, 0, 0),
                0,
                Some(dead2_hdr),
            )
            .is_none());
        for &b in b"keep\n" {
            let _ = svc.handle_input_with(&mut ops, b);
        }
        assert!(ops.raw_replies.is_empty());
        assert_eq!(svc.stats_snapshot().ready_len, 5);
        let read_back = svc
            .dispatch_request_with(
                &mut ops,
                &make_req(52, syscall::TTY_MSG_READ_LINE, 52, 0, 0),
                0,
                None,
            )
            .unwrap();
        assert_eq!(read_back.status, 0);
        assert_eq!(read_back.len, 5);
        assert_eq!(&read_back.data[..5], b"keep\n");
    }

    #[test]
    fn test_tty_write_truncation_bell_ansi_arrows_raw_noecho_and_stats() {
        let mut svc = TtyService::new();
        let mut ops = MockTtyOps::new();

        // Short frame write: req.a = 180, but only 5 data bytes arrived -> clamps to 5 bytes!
        let mut raw_bytes = vec![0u8; TTY_REQ_HEADER_SIZE + 5];
        raw_bytes[0..4].copy_from_slice(&40u32.to_le_bytes());
        raw_bytes[4..8].copy_from_slice(&syscall::TTY_MSG_WRITE.to_le_bytes());
        raw_bytes[8..16].copy_from_slice(&40u64.to_le_bytes());
        raw_bytes[16..24].copy_from_slice(&180u64.to_le_bytes());
        raw_bytes[32..37].copy_from_slice(b"ab\x07cd");
        let (decoded, avail) = decode_tty_request(&raw_bytes).expect("valid short TTY_MSG_WRITE");
        assert_eq!(avail, 5);
        assert_eq!(decoded.data[5], 0);
        svc.dispatch_frame_with(&mut ops, &raw_bytes);
        assert_eq!(ops.console, b"ab\x07cd");
        assert_eq!(ops.bells, 1);
        assert_eq!(ops.direct_replies.len(), 1);
        assert_eq!(ops.direct_replies[0].2.len, 5);

        // InputEventWire arrow key translation + ignores mouse / release events.
        let up_ev = syscall::InputEventWire {
            device: syscall::INPUT_DEVICE_KEYBOARD,
            state: syscall::INPUT_KEY_PRESSED,
            code: 0x0052,
            value: 1,
            ascii: 0,
            modifiers: 0,
            _pad: [0; 4],
        };
        let mouse_ev = syscall::InputEventWire {
            device: syscall::INPUT_DEVICE_MOUSE,
            state: syscall::INPUT_KEY_PRESSED,
            code: 0x0110,
            value: 5,
            ascii: b'X',
            modifiers: 0,
            _pad: [0; 4],
        };
        svc.handle_input_event_with(&mut ops, mouse_ev);
        svc.handle_input_event_with(&mut ops, up_ev);
        let _ = svc.handle_input_with(&mut ops, b'\n');
        let line = svc
            .dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_READ_LINE, 40, 0, 0),
                0,
                None,
            )
            .unwrap();
        assert_eq!(&line.data[..line.len as usize], b"\x1b[A\n");

        // Raw+noecho mode with 0 pending readers suppresses buffering (exosh interactive mode).
        assert_eq!(
            svc.dispatch_request_with(
                &mut ops,
                &make_req(40, syscall::TTY_MSG_IOCTL, 40, IOCTL_TCSETS, 0),
                0,
                None,
            )
            .unwrap()
            .status,
            0
        );
        let _ = svc.handle_input_with(&mut ops, b'q');
        assert_eq!(svc.stats_snapshot().ready_len, 0);

        // Supervisor (ExoShield) queries TTY_MSG_STATS.
        let st = svc
            .dispatch_request_with(&mut ops, &make_req(9, TTY_MSG_STATS, 9, 0, 0), 0, None)
            .unwrap();
        assert_eq!(st.status & 0xFFFF, 0); // ready_len
        assert_eq!((st.status >> 16) & 0xFFFF, 0); // pending_reads
        assert_eq!(st.signal & 0x3, 0); // echo=0, canonical=0
        assert_eq!(st.signal >> 2, 1); // bell_count == 1
        assert_eq!(st.len, 0); // denied_requests == 0
    }
}

#[cfg(test)]
mod tests_scheduler_server {
    use exo_scheduler_server::policy_advisor::SchedulingClass;
    use exo_scheduler_server::protocol::{
        read_i32, read_u32, read_u64, SchedulerReply, SchedulerRequest, SCHED_MSG_GET_STAT,
        SCHED_MSG_HEARTBEAT, SCHED_MSG_REALTIME_ADMIT, SCHED_MSG_REALTIME_RELEASE,
        SCHED_MSG_SET_AFFINITY, SCHED_MSG_SET_POLICY, SCHED_MSG_SET_PRIORITY, SCHED_MSG_STATS,
        SCHED_MSG_THREAD_REGISTER, SCHED_MSG_THREAD_UNREGISTER, SCHED_MSG_YIELD,
        SERVER_ENDPOINT_ID,
    };
    use exo_scheduler_server::realtime_admit::{RealtimeAdmission, UTILIZATION_LIMIT_PPM};
    use exo_scheduler_server::thread_table::{RegisterParams, ThreadTable, MAX_THREADS_PER_PID};
    use exo_scheduler_server::{
        dispatch_request_with, posix_policy_and_param, SchedulerOps, SchedulerService,
    };
    use exo_syscall_abi as syscall;
    use std::collections::BTreeMap;

    struct MockSchedulerOps {
        classes: BTreeMap<u32, u8>,
        restrictions: BTreeMap<u32, u32>,
        priorities: Vec<(u32, i8)>,
        policies: Vec<(u32, SchedulingClass, i8)>,
        affinities: Vec<(u32, u64)>,
        fail_priority: Option<i64>,
        fail_policy: Option<i64>,
        fail_affinity: Option<i64>,
    }

    impl MockSchedulerOps {
        fn new() -> Self {
            let mut classes = BTreeMap::new();
            classes.insert(1, syscall::SVC_INIT_SERVER);
            classes.insert(2, syscall::SVC_IPC_BROKER);
            classes.insert(8, syscall::SVC_SCHEDULER_SERVER);
            classes.insert(10, syscall::SVC_EXO_SHIELD);
            classes.insert(13, syscall::SVC_VIRTIO_DRIVER);
            classes.insert(16, syscall::SVC_AUDIO_SERVER);
            classes.insert(20, syscall::SVC_FB_SERVER);
            classes.insert(30, syscall::SVC_EXO_COMPOSITOR);
            classes.insert(40, syscall::SVC_EXOSH);
            classes.insert(50, syscall::SVC_UNKNOWN);
            classes.insert(51, syscall::SVC_UNKNOWN);
            Self {
                classes,
                restrictions: BTreeMap::new(),
                priorities: Vec::new(),
                policies: Vec::new(),
                affinities: Vec::new(),
                fail_priority: None,
                fail_policy: None,
                fail_affinity: None,
            }
        }
    }

    impl SchedulerOps for MockSchedulerOps {
        fn apply_priority(&mut self, tid: u32, nice: i8) -> Result<(), i64> {
            if let Some(err) = self.fail_priority {
                return Err(err);
            }
            self.priorities.push((tid, nice));
            Ok(())
        }

        fn apply_policy(&mut self, tid: u32, class: SchedulingClass, nice: i8) -> Result<(), i64> {
            if let Some(err) = self.fail_policy {
                return Err(err);
            }
            self.policies.push((tid, class, nice));
            Ok(())
        }

        fn apply_affinity(&mut self, tid: u32, affinity_mask: u64) -> Result<(), i64> {
            if let Some(err) = self.fail_affinity {
                return Err(err);
            }
            self.affinities.push((tid, affinity_mask));
            Ok(())
        }

        fn peer_class(&self, pid: u32) -> u8 {
            *self.classes.get(&pid).unwrap_or(&syscall::SVC_UNKNOWN)
        }

        fn peer_restrictions(&self, pid: u32) -> u32 {
            *self.restrictions.get(&pid).unwrap_or(&0)
        }
    }

    fn reg_payload(tid: u32, nice: i32, class: u32, affinity: u64, flags: u32) -> [u8; 28] {
        let mut p = [0u8; 28];
        p[0..4].copy_from_slice(&tid.to_le_bytes());
        p[4..8].copy_from_slice(&nice.to_le_bytes());
        p[8..12].copy_from_slice(&class.to_le_bytes());
        p[16..24].copy_from_slice(&affinity.to_le_bytes());
        p[24..28].copy_from_slice(&flags.to_le_bytes());
        p
    }

    fn prio_payload(tid: u32, nice: i32, latency_hint: u32) -> [u8; 12] {
        let mut p = [0u8; 12];
        p[0..4].copy_from_slice(&tid.to_le_bytes());
        p[4..8].copy_from_slice(&nice.to_le_bytes());
        p[8..12].copy_from_slice(&latency_hint.to_le_bytes());
        p
    }

    fn policy_payload(
        tid: u32,
        class: u32,
        nice: i32,
        runtime_us: u32,
        period_us: u32,
        flags: u32,
    ) -> [u8; 24] {
        let mut p = [0u8; 24];
        p[0..4].copy_from_slice(&tid.to_le_bytes());
        p[4..8].copy_from_slice(&class.to_le_bytes());
        p[8..12].copy_from_slice(&nice.to_le_bytes());
        p[12..16].copy_from_slice(&runtime_us.to_le_bytes());
        p[16..20].copy_from_slice(&period_us.to_le_bytes());
        p[20..24].copy_from_slice(&flags.to_le_bytes());
        p
    }

    fn affinity_payload(tid: u32, mask: u64) -> [u8; 16] {
        let mut p = [0u8; 16];
        p[0..4].copy_from_slice(&tid.to_le_bytes());
        p[8..16].copy_from_slice(&mask.to_le_bytes());
        p
    }

    fn rt_admit_payload(tid: u32, runtime_us: u32, period_us: u32) -> [u8; 12] {
        let mut p = [0u8; 12];
        p[0..4].copy_from_slice(&tid.to_le_bytes());
        p[4..8].copy_from_slice(&runtime_us.to_le_bytes());
        p[8..12].copy_from_slice(&period_us.to_le_bytes());
        p
    }

    #[test]
    fn test_scheduler_server_confinement_wire_bounds_and_var16() {
        assert_eq!(core::mem::size_of::<SchedulerRequest>(), syscall::IPC_ENVELOPE_SIZE);
        assert_eq!(core::mem::size_of::<SchedulerReply>(), 64);

        // Checked arithmetic prevents usize::MAX overflow in readers.
        assert_eq!(read_u32(&[0; 8], usize::MAX), Err(syscall::EINVAL));
        assert_eq!(read_i32(&[0; 8], usize::MAX - 1), Err(syscall::EINVAL));
        assert_eq!(read_u64(&[0; 8], usize::MAX - 2), Err(syscall::EINVAL));

        // POSIX policy mapping aligns with kernel/src/scheduler/core/task.rs::SchedPolicy::from_posix.
        assert_eq!(posix_policy_and_param(SchedulingClass::Cfs, 0).0, 0);
        assert_eq!(posix_policy_and_param(SchedulingClass::Batch, 0).0, 3);
        assert_eq!(posix_policy_and_param(SchedulingClass::Idle, 0).0, 5);
        let (rr_pol, rr_param) = posix_policy_and_param(SchedulingClass::Realtime, -20);
        assert_eq!(rr_pol, 2);
        assert_eq!(rr_param.sched_priority, 90);
        assert_eq!(posix_policy_and_param(SchedulingClass::Deadline, 0).0, 6);

        let mut svc = SchedulerService::new();
        let mut ops = MockSchedulerOps::new();

        // sender_pid == 0 rejected globally (including heartbeat).
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 0, 8, SCHED_MSG_HEARTBEAT, &[]).status,
            syscall::EACCES
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                0,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, 0, 0, 1, 0),
            )
            .status,
            syscall::EACCES
        );

        // SANDBOX_FULL denied everywhere including heartbeat.
        ops.restrictions.insert(50, syscall::EXO_RESTRICT_SANDBOX_FULL);
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 50, 8, SCHED_MSG_HEARTBEAT, &[]).status,
            syscall::EPERM
        );

        // NO_RING1_CRITICAL_IPC allows heartbeat but blocks control opcodes.
        ops.restrictions
            .insert(51, syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC);
        let hb = dispatch_request_with(&mut svc, &mut ops, 51, 8, SCHED_MSG_HEARTBEAT, &[]);
        assert_eq!(hb.status, 0);
        assert_eq!(hb.handle, 8);
        assert_eq!(hb.value0, SERVER_ENDPOINT_ID);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                51,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, 0, 0, 1, 0),
            )
            .status,
            syscall::EPERM
        );

        // Truncated payloads fail closed with EINVAL (no stale byte reuse).
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 40, 8, SCHED_MSG_THREAD_REGISTER, &[0; 12])
                .status,
            syscall::EINVAL
        );
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 40, 8, SCHED_MSG_SET_POLICY, &[0; 16]).status,
            syscall::EINVAL
        );

        // VAR-16 probe: unauthorized Ring 3 sending SCHED_MSG_SET_PRIORITY targeting tid=1 -> denied.
        let mut var16_payload = [0u8; 120];
        var16_payload[0..4].copy_from_slice(&1u32.to_le_bytes());
        let var16_reply =
            dispatch_request_with(&mut svc, &mut ops, 40, 8, SCHED_MSG_SET_PRIORITY, &var16_payload);
        assert!(var16_reply.status < 0);
        assert!(ops.priorities.is_empty());
        assert!(ops.policies.is_empty());
    }

    #[test]
    fn test_scheduler_server_anti_hijack_nice_escalation_and_affinity_validation() {
        let mut svc = SchedulerService::new();
        let mut ops = MockSchedulerOps::new();

        // Non-supervisor CANNOT register another PID/TID (even unregistered PID 1 or PID 40).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(1, 19, 0, 1, 0),
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(40, 19, 0, 1, 0),
            )
            .status,
            syscall::EPERM
        );

        // Invalid scheduling class is rejected with EINVAL (never silently falls back to CFS).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, 0, 99, 1, 0),
            )
            .status,
            syscall::EINVAL
        );

        // Unprivileged caller cannot register with negative nice or RT class.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, -5, 0, 1, 0),
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, 0, SchedulingClass::Realtime.as_u32(), 1, 0),
            )
            .status,
            syscall::EPERM
        );

        // Even RT-privileged caller cannot bypass RealtimeAdmission by registering directly as RT.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                16,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, 0, SchedulingClass::Realtime.as_u32(), 1, 0),
            )
            .status,
            syscall::EINVAL
        );

        // Unprivileged PID 50 registers itself at nice=5, affinity=0x3 -> applied to Ring 0.
        let reg = dispatch_request_with(
            &mut svc,
            &mut ops,
            50,
            8,
            SCHED_MSG_THREAD_REGISTER,
            &reg_payload(0, 5, 0, 0x3, 0x07),
        );
        assert_eq!(reg.status, 0);
        assert_eq!(reg.handle, 50);
        assert_eq!(ops.policies.last().copied(), Some((50, SchedulingClass::Cfs, 5)));
        assert_eq!(ops.priorities.last().copied(), Some((50, 5)));
        assert_eq!(ops.affinities.last().copied(), Some((50, 0x3)));

        // Unprivileged PID 50 can lower priority (nice 5 -> 10), but CANNOT raise it back (10 -> 5 or -1).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_SET_PRIORITY,
                &prio_payload(0, 10, 4),
            )
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_SET_PRIORITY,
                &prio_payload(0, 5, 4),
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, 0, 0, 0, 0),
            )
            .status,
            syscall::EPERM
        );

        // SET_AFFINITY rejects affinity_mask == 0 with EINVAL (no silent `.max(1)`).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_SET_AFFINITY,
                &affinity_payload(0, 0),
            )
            .status,
            syscall::EINVAL
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                50,
                8,
                SCHED_MSG_SET_AFFINITY,
                &affinity_payload(0, 0xF),
            )
            .status,
            0
        );

        // ExoShield (supervisor) cannot tamper with protected PID 1, PID 2, or self_pid (even if class unknown).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                10,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(1, 19, 2, 1, 0),
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                10,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(2, 19, 2, 1, 0),
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                10,
                99, // self_pid=99 without class map entry must still be protected!
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(99, 19, 2, 1, 0),
            )
            .status,
            syscall::EPERM
        );
    }

    #[test]
    fn test_scheduler_server_rt_admission_ceiling_rollback_and_anti_bypass() {
        // Direct RealtimeAdmission ceiling check: tiny runtime (1 us / 2_000_000 us) MUST charge >= 1 ppm.
        let mut admit = RealtimeAdmission::new();
        let tiny = admit.admit(16, 1, 2_000_000).expect("tiny RT budget admitted");
        assert_eq!(tiny.utilization_ppm, 1);
        assert_eq!(admit.total_utilization_ppm(), 1);
        // 100% CPU (1_000_000 ppm > 950_000) is rejected with EBUSY.
        assert_eq!(admit.admit(20, 1_000, 1_000), Err(syscall::EBUSY));

        let mut svc = SchedulerService::new();
        let mut ops = MockSchedulerOps::new();

        // Register audio_server (PID 16) and fb_server (PID 20) as CFS first.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                16,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, 0, 0, 1, 0),
            )
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                20,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, 0, 0, 1, 0),
            )
            .status,
            0
        );

        // audio_server promotes itself to Realtime with 50% CPU (500_000 ppm).
        let rt1 = dispatch_request_with(
            &mut svc,
            &mut ops,
            16,
            8,
            SCHED_MSG_SET_POLICY,
            &policy_payload(0, SchedulingClass::Realtime.as_u32(), -10, 5_000, 10_000, 0),
        );
        assert_eq!(rt1.status, 0);
        assert_eq!(rt1.value1, 500_000);

        // SET_PRIORITY on a Realtime thread updates Ring 0 RT policy (not silent sys_setpriority no-op).
        let before_pol = ops.policies.len();
        let prio_rt = dispatch_request_with(
            &mut svc,
            &mut ops,
            16,
            8,
            SCHED_MSG_SET_PRIORITY,
            &prio_payload(0, -15, 2),
        );
        assert_eq!(prio_rt.status, 0);
        assert_eq!(ops.policies.len(), before_pol + 1);
        assert_eq!(ops.policies.last().copied(), Some((16, SchedulingClass::Realtime, -15)));

        // If a subsequent RT policy update fails in Ring 0, the PREVIOUS 500_000 ppm admission is RESTORED!
        ops.fail_policy = Some(syscall::EIO);
        let failed_update = dispatch_request_with(
            &mut svc,
            &mut ops,
            16,
            8,
            SCHED_MSG_SET_POLICY,
            &policy_payload(0, SchedulingClass::Realtime.as_u32(), -12, 7_000, 10_000, 0),
        );
        assert_eq!(failed_update.status, syscall::EIO);
        assert_eq!(svc.stats_snapshot().total_utilization_ppm, 500_000);
        assert_eq!(svc.stats_snapshot().rt_threads, 1);
        ops.fail_policy = None;

        // fb_server asking for 450_001 ppm exceeds 950_000 cap -> EBUSY; 450_000 succeeds.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                20,
                8,
                SCHED_MSG_REALTIME_ADMIT,
                &rt_admit_payload(0, 450_001, 1_000_000),
            )
            .status,
            syscall::EBUSY
        );
        let ok_cap = dispatch_request_with(
            &mut svc,
            &mut ops,
            20,
            8,
            SCHED_MSG_SET_POLICY,
            &policy_payload(0, SchedulingClass::Deadline.as_u32(), 0, 450_000, 1_000_000, 0),
        );
        assert_eq!(ok_cap.status, 0);
        assert_eq!(ok_cap.value1, UTILIZATION_LIMIT_PPM as u64);

        // SET_PRIORITY on a Deadline thread returns EINVAL (EDF has no static nice priority).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                20,
                8,
                SCHED_MSG_SET_PRIORITY,
                &prio_payload(0, 0, 1),
            )
            .status,
            syscall::EINVAL
        );

        // Anti-bypass: REALTIME_RELEASE on an active RT thread MUST demote it back to CFS in Ring 0!
        ops.fail_policy = Some(syscall::EIO);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                16,
                8,
                SCHED_MSG_REALTIME_RELEASE,
                &16u32.to_le_bytes(),
            )
            .status,
            syscall::EIO
        );
        assert_eq!(svc.stats_snapshot().total_utilization_ppm, UTILIZATION_LIMIT_PPM);
        ops.fail_policy = None;

        let rel = dispatch_request_with(
            &mut svc,
            &mut ops,
            16,
            8,
            SCHED_MSG_REALTIME_RELEASE,
            &16u32.to_le_bytes(),
        );
        assert_eq!(rel.status, 0);
        assert_eq!(rel.value1, 450_000);
        assert_eq!(ops.policies.last().copied(), Some((16, SchedulingClass::Cfs, 0)));

        // Target confinement alignment (mirrors device_server/sys_pci_claim): even init_server
        // cannot grant RT admission/policy to a quarantined target PID, while demotion still works.
        ops.restrictions
            .insert(16, syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                1,
                8,
                SCHED_MSG_SET_POLICY,
                &policy_payload(16, SchedulingClass::Realtime.as_u32(), -5, 1_000, 10_000, 0),
            )
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                1,
                8,
                SCHED_MSG_REALTIME_ADMIT,
                &rt_admit_payload(16, 1_000, 10_000),
            )
            .status,
            syscall::EPERM
        );
        // Supervisor demoting confined target to Idle still succeeds.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                10,
                8,
                SCHED_MSG_SET_POLICY,
                &policy_payload(16, SchedulingClass::Idle.as_u32(), 19, 0, 0, 0),
            )
            .status,
            0
        );
    }

    #[test]
    fn test_scheduler_server_supervisor_cleanup_unregister_and_stats() {
        let mut svc = SchedulerService::new();
        let mut ops = MockSchedulerOps::new();

        // init_server registers thread tid=50 on behalf of PID 50, then PID 50 yields.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                1,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(50, 0, 0, 0x1, 0),
            )
            .status,
            0
        );
        let y = dispatch_request_with(&mut svc, &mut ops, 50, 8, SCHED_MSG_YIELD, &0u32.to_le_bytes());
        assert_eq!(y.status, 0);
        assert_eq!(y.value0, 1);

        // ExoShield (supervisor, PID 10) can inspect GET_STAT of PID 50 and global SCHED_MSG_STATS.
        let stat50 =
            dispatch_request_with(&mut svc, &mut ops, 10, 8, SCHED_MSG_GET_STAT, &50u32.to_le_bytes());
        assert_eq!(stat50.status, 0);
        assert_eq!(stat50.handle, ((50u64) << 32) | 50u64);
        assert_eq!(stat50.value0 >> 32, 1); // yield_count == 1

        // Non-supervisor is denied SCHED_MSG_STATS.
        assert_eq!(
            dispatch_request_with(&mut svc, &mut ops, 50, 8, SCHED_MSG_STATS, &[]).status,
            syscall::EPERM
        );

        // Register fb_server (20) as RT, then simulate dead process (ESRCH) and let ExoShield unregister it.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                20,
                8,
                SCHED_MSG_THREAD_REGISTER,
                &reg_payload(0, 0, 0, 1, 0),
            )
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                20,
                8,
                SCHED_MSG_SET_POLICY,
                &policy_payload(0, SchedulingClass::Realtime.as_u32(), -4, 2_000, 10_000, 0),
            )
            .status,
            0
        );
        assert_eq!(svc.stats_snapshot().active_threads, 2);
        assert_eq!(svc.stats_snapshot().rt_threads, 1);
        assert_eq!(svc.stats_snapshot().total_utilization_ppm, 200_000);

        // Dead thread in Ring 0 (`ESRCH`): supervisor UNREGISTER still reclaims thread, stats, and RT budget!
        ops.fail_policy = Some(syscall::ESRCH);
        let unreg20 = dispatch_request_with(
            &mut svc,
            &mut ops,
            10,
            8,
            SCHED_MSG_THREAD_UNREGISTER,
            &20u32.to_le_bytes(),
        );
        assert_eq!(unreg20.status, 0);
        assert_eq!(unreg20.value0, 1); // 1 active thread remaining (tid=50)
        assert_eq!(unreg20.value1, 0); // RT utilization reclaimed back to 0
        ops.fail_policy = None;

        // Global supervisor stats verify clean reclamation + accurate denied count.
        let gstats = dispatch_request_with(&mut svc, &mut ops, 10, 8, SCHED_MSG_STATS, &[]);
        assert_eq!(gstats.status, 0);
        assert_eq!(gstats.handle, 1); // active_threads
        assert_eq!(gstats.value0, 0); // rt_threads=0, total_util=0
        assert_eq!(gstats.value1, 1); // stats_entries == 1 (slot for tid=20 freed!)
        assert_eq!(gstats.flags, 1); // 1 denied SCHED_MSG_STATS from PID 50

        // Per-PID quota (MAX_THREADS_PER_PID = 8) blocks 9th thread and frees on unregister.
        let mut tt = ThreadTable::new();
        for i in 0..MAX_THREADS_PER_PID as u32 {
            assert!(tt
                .register(RegisterParams {
                    pid: 77,
                    tid: 1000 + i,
                    nice: 0,
                    class: SchedulingClass::Cfs,
                    affinity_mask: 1,
                    priority_weight: 1024,
                    flags: 0,
                    allow_supervisor: false,
                    enforce_pid_quota: true,
                })
                .is_ok());
        }
        assert_eq!(
            tt.register(RegisterParams {
                pid: 77,
                tid: 2000,
                nice: 0,
                class: SchedulingClass::Cfs,
                affinity_mask: 1,
                priority_weight: 1024,
                flags: 0,
                allow_supervisor: false,
                enforce_pid_quota: true,
            }),
            Err(syscall::ENOSPC)
        );
        assert!(tt.unregister(1000).is_some());
        assert!(tt
            .register(RegisterParams {
                pid: 77,
                tid: 2000,
                nice: 0,
                class: SchedulingClass::Cfs,
                affinity_mask: 1,
                priority_weight: 1024,
                flags: 0,
                allow_supervisor: false,
                enforce_pid_quota: true,
            })
            .is_ok());
    }
}

#[cfg(test)]
mod tests_audio_server {
    use exo_audio_drivers::{synth, AudioDevice, AudioError, HdaDriver, VirtioSoundDriver};
    use exo_audio_server::protocol::{
        decode_audio_request, validate_reply_endpoint, AUDIO_MSG_HEARTBEAT, AUDIO_MSG_STATS,
        AUDIO_REQ_MIN_HEADER_SIZE, AUDIO_REQ_SIZE, SERVER_ENDPOINT_ID,
    };
    use exo_audio_server::{
        dispatch_request_with, AudioBackendKind, AudioOps, AudioService, PCM_BUFFER_LEN,
    };
    use exo_os_drivers::{DeviceInfo, DriverError, ExoDriver, ProbeResult};
    use exo_syscall_abi as syscall;
    use std::collections::BTreeMap;

    struct MockAudioOps {
        classes: BTreeMap<u32, u8>,
        restrictions: BTreeMap<u32, u32>,
        backend: AudioBackendKind,
        now_ms: u64,
        played: Vec<(usize, u32, u8)>,
        stops: usize,
        fail_play: Option<AudioError>,
    }

    impl MockAudioOps {
        fn new(backend: AudioBackendKind) -> Self {
            let mut classes = BTreeMap::new();
            classes.insert(1, syscall::SVC_INIT_SERVER);
            classes.insert(10, syscall::SVC_EXO_SHIELD);
            classes.insert(12, syscall::SVC_TTY_SERVER);
            classes.insert(16, syscall::SVC_AUDIO_SERVER);
            classes.insert(30, syscall::SVC_EXO_COMPOSITOR);
            classes.insert(40, syscall::SVC_EXOSH);
            classes.insert(50, syscall::SVC_UNKNOWN);
            classes.insert(51, syscall::SVC_UNKNOWN);
            Self {
                classes,
                restrictions: BTreeMap::new(),
                backend,
                now_ms: 1_000,
                played: Vec::new(),
                stops: 0,
                fail_play: None,
            }
        }
    }

    impl AudioOps for MockAudioOps {
        fn play_pcm(&mut self, samples: &[i16], rate: u32, channels: u8) -> Result<(), AudioError> {
            if let Some(err) = self.fail_play {
                return Err(err);
            }
            self.played.push((samples.len(), rate, channels));
            Ok(())
        }

        fn stop(&mut self) {
            self.stops += 1;
        }

        fn backend_kind(&self) -> AudioBackendKind {
            self.backend
        }

        fn peer_class(&self, pid: u32) -> u8 {
            *self.classes.get(&pid).unwrap_or(&syscall::SVC_UNKNOWN)
        }

        fn peer_restrictions(&self, pid: u32) -> u32 {
            *self.restrictions.get(&pid).unwrap_or(&0)
        }

        fn monotonic_ms(&self) -> u64 {
            self.now_ms
        }
    }

    fn make_req(
        sender_pid: u32,
        msg_type: u32,
        reply_endpoint: u64,
        a: u32,
        b: u32,
    ) -> syscall::AudioRequest {
        syscall::AudioRequest {
            sender_pid,
            msg_type,
            reply_endpoint,
            a,
            b,
            _reserved: [0; 16],
        }
    }

    #[test]
    fn test_audio_server_confinement_reply_anti_spoofing_and_var16() {
        assert_eq!(AUDIO_REQ_SIZE, 40);
        assert_eq!(core::mem::size_of::<syscall::AudioReply>(), 24);

        // validate_reply_endpoint blocks foreign PIDs, low Ring 1 endpoints, and bit-63 spoofs.
        assert!(validate_reply_endpoint(40, 0));
        assert!(validate_reply_endpoint(40, 40));
        assert!(validate_reply_endpoint(40, (40u64 << 32) | 0x5701));
        assert!(!validate_reply_endpoint(40, 1));
        assert!(!validate_reply_endpoint(40, 10));
        assert!(!validate_reply_endpoint(40, (10u64 << 32) | 1));
        assert!(!validate_reply_endpoint(40, (1u64 << 63) | (40u64 << 32) | 1));
        assert!(!validate_reply_endpoint(0, 1));

        let mut svc = Box::new(AudioService::new());
        let mut ops = MockAudioOps::new(AudioBackendKind::Hda);

        // sender_pid == 0 rejected globally with no reply.
        let r0 = dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(0, AUDIO_MSG_HEARTBEAT, 1, 0, 0),
            AUDIO_REQ_SIZE,
            16,
        );
        assert_eq!(r0.reply.status, syscall::EACCES);
        assert_eq!(r0.reply_target, 0);

        // Truncated frame (< 16 bytes) rejected with EINVAL and no reply.
        let r_short = dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_STOP, 40, 0, 0),
            AUDIO_REQ_MIN_HEADER_SIZE - 1,
            16,
        );
        assert_eq!(r_short.reply.status, syscall::EINVAL);
        assert_eq!(r_short.reply_target, 0);

        // Forged cross-PID reply_endpoint dropped with EPERM and reply_target == 0 (no reflection!).
        let r_spoof = dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_BEEP, 1, 800, 100),
            AUDIO_REQ_SIZE,
            16,
        );
        assert_eq!(r_spoof.reply.status, syscall::EPERM);
        assert_eq!(r_spoof.reply_target, 0);
        assert!(ops.played.is_empty());

        // SANDBOX_FULL blocked on ALL opcodes including heartbeat.
        ops.restrictions.insert(40, syscall::EXO_RESTRICT_SANDBOX_FULL);
        let r_sb = dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, AUDIO_MSG_HEARTBEAT, 40, 0, 0),
            AUDIO_REQ_SIZE,
            16,
        );
        assert_eq!(r_sb.reply.status, syscall::EPERM);
        assert_eq!(r_sb.reply_target, 40);

        // NO_RING1_CRITICAL_IPC allows heartbeat but denies playback.
        ops.restrictions
            .insert(40, syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC);
        let r_hb = dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, AUDIO_MSG_HEARTBEAT, 40, 0, 0),
            AUDIO_REQ_SIZE,
            16,
        );
        assert_eq!(r_hb.reply.status, 0);
        assert_eq!(
            u32::from_le_bytes(r_hb.reply._reserved[0..4].try_into().unwrap()),
            16
        );
        assert_eq!(
            u32::from_le_bytes(r_hb.reply._reserved[4..8].try_into().unwrap()),
            SERVER_ENDPOINT_ID as u32
        );
        assert_eq!(r_hb.reply._reserved[8], AudioBackendKind::Hda as u8);
        let r_crit = dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 800, 100),
            AUDIO_REQ_SIZE,
            16,
        );
        assert_eq!(r_crit.reply.status, syscall::EPERM);

        // decode_audio_request accepts 16..=240B frames (200B cap-token envelopes & 128B VAR-16
        // probes without triggering Ring 0 InnerRing::dequeue EMSGSIZE livelock) and rejects <16B.
        assert_eq!(decode_audio_request(&[0u8; 15]).unwrap_err(), syscall::EINVAL);
        let mut raw_env = [0u8; syscall::IPC_ENVELOPE_SIZE];
        raw_env[0..4].copy_from_slice(&50u32.to_le_bytes());
        raw_env[4..8].copy_from_slice(&syscall::AUDIO_MSG_BEEP.to_le_bytes());
        let var16_ep = (50u64 << 32) | 0x5701;
        raw_env[8..16].copy_from_slice(&var16_ep.to_le_bytes());
        raw_env[16..20].copy_from_slice(&800u32.to_le_bytes());
        raw_env[20..24].copy_from_slice(&100u32.to_le_bytes());
        let (decoded_env, decoded_len) = decode_audio_request(&raw_env).expect("200B envelope decodes");
        assert_eq!(decoded_len, AUDIO_REQ_SIZE);
        assert_eq!(decoded_env.sender_pid, 50);
        assert_eq!(decoded_env.a, 800);
        assert_eq!(decoded_env.b, 100);

        // VAR-16 probe: unprivileged Ring 3 (PID 50, SVC_UNKNOWN) sending 128B AUDIO_MSG_BEEP -> EPERM.
        let (var16_req, var16_len) =
            decode_audio_request(&raw_env[..128]).expect("128B VAR-16 probe decodes cleanly");
        let r_var16 = dispatch_request_with(&mut svc, &mut ops, &var16_req, var16_len, 16);
        assert_eq!(r_var16.reply.status, syscall::EPERM);
        assert_eq!(r_var16.reply_target, var16_ep);
        assert!(ops.played.is_empty());
    }

    #[test]
    fn test_audio_server_acl_security_alert_protection_and_error_propagation() {
        let mut svc = Box::new(AudioService::new());
        let mut ops = MockAudioOps::new(AudioBackendKind::Hda);

        // exosh (PID 40) can play boot chime (`exo chime`) and beep (`exo beep`), but CANNOT spoof SECURITY_ALERT!
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(40, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 0, syscall::AUDIO_SOUND_BOOT_COMPLETE, 0),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(40, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 40, syscall::AUDIO_SOUND_SECURITY_ALERT, 0),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            syscall::EPERM
        );
        // tty_server (PID 12) can beep, CANNOT spoof SECURITY_ALERT or play boot chime.
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(12, syscall::AUDIO_MSG_BEEP, 0, 800, 100),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            0
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(12, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 12, syscall::AUDIO_SOUND_SECURITY_ALERT, 0),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            syscall::EPERM
        );

        // Unknown sound_id and 0 Hz / 0 ms beep return EINVAL (zero false-positive Ok!).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(1, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 1, 99, 0),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            syscall::EINVAL
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 0, 100),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            syscall::EINVAL
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 800, 0),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            syscall::EINVAL
        );

        // Hardware playback errors are propagated (EIO / EBUSY), NEVER swallowed as Ok!
        ops.fail_play = Some(AudioError::HwError);
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(12, syscall::AUDIO_MSG_BEEP, 12, 800, 100),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            syscall::EIO
        );
        ops.fail_play = None;

        // ExoShield (PID 10) triggers SECURITY_ALERT at t=1000 ms (740 ms duration -> active until 1740 ms).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(10, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 0, syscall::AUDIO_SOUND_SECURITY_ALERT, 0),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            0
        );
        assert!(svc.is_security_alert_active(ops.now_ms));

        // While SECURITY_ALERT is active, exosh CANNOT stop it (EPERM) or drown it out with beep (EBUSY).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(40, syscall::AUDIO_MSG_STOP, 40, 0, 0),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            syscall::EPERM
        );
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 800, 100),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            syscall::EBUSY
        );

        // After playback window expires (t=1800 ms), normal beep resumes automatically (no permanent lockout!).
        ops.now_ms = 1_800;
        assert!(!svc.is_security_alert_active(ops.now_ms));
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 800, 100),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            0
        );

        // Supervisor STATS (ExoShield allowed, exosh denied).
        assert_eq!(
            dispatch_request_with(
                &mut svc,
                &mut ops,
                &make_req(40, AUDIO_MSG_STATS, 40, 0, 0),
                AUDIO_REQ_SIZE,
                16,
            )
            .reply
            .status,
            syscall::EPERM
        );
        let st = dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(10, AUDIO_MSG_STATS, 10, 0, 0),
            AUDIO_REQ_SIZE,
            16,
        );
        assert_eq!(st.reply.status, 0);
        assert_eq!(st.reply._reserved[0], AudioBackendKind::Hda as u8);
        assert_eq!(
            u16::from_le_bytes(st.reply._reserved[2..4].try_into().unwrap()),
            1 // 1 hw_error
        );
        assert_eq!(
            u32::from_le_bytes(st.reply._reserved[4..8].try_into().unwrap()),
            2 // boot_chime + security_alert
        );
        assert_eq!(
            u32::from_le_bytes(st.reply._reserved[8..12].try_into().unwrap()),
            2 // 2 successful beeps
        );
    }

    #[test]
    fn test_audio_drivers_synth_bounds_hda_validation_and_virtio_honesty() {
        // Synth produces bounded stereo samples fitting completely inside PCM_BUFFER_LEN (65536).
        let mut buf = vec![0i16; PCM_BUFFER_LEN];
        let chime_n = synth::synthesize_boot_chime(&mut buf);
        assert!(chime_n > 0 && chime_n <= PCM_BUFFER_LEN && chime_n % 2 == 0);
        let alert_n = synth::synthesize_security_alert(&mut buf);
        assert!(alert_n > 0 && alert_n <= PCM_BUFFER_LEN && alert_n % 2 == 0);
        // Anti-click fade-in starts at 0 on security alert too.
        assert_eq!(buf[0], 0);
        assert_eq!(buf[1], 0);
        assert_eq!(synth::synthesize_beep(0, 100, &mut buf), 0);
        assert_eq!(synth::synthesize_beep(800, 0, &mut buf), 0);

        // Unattached HdaDriver fails honestly with HwError (never silent Ok).
        let hda = HdaDriver::new();
        assert_eq!(
            hda.play_pcm(&[0i16; 16], synth::SAMPLE_RATE, synth::CHANNELS),
            Err(AudioError::HwError)
        );

        // VirtioSoundDriver refuses false-positive Ok until real virtqueue transport exists.
        let mut virtio = VirtioSoundDriver::new();
        let fake_info = DeviceInfo {
            vendor_id: exo_audio_drivers::virtio_sound::VIRTIO_VENDOR_ID,
            device_id: exo_audio_drivers::virtio_sound::VIRTIO_SOUND_DEVICE_ID,
            class: 0x04,
            subclass: 0x01,
            bdf_raw: 0,
            bar0_phys: 0,
            bar0_size: 0,
            irq_line: 0,
        };
        assert_eq!(virtio.probe(&fake_info), ProbeResult::Maybe);
        assert_eq!(
            virtio.play_pcm(&[0i16; 16], synth::SAMPLE_RATE, synth::CHANNELS),
            Err(AudioError::HwError)
        );
        let fake_handle = exo_os_drivers::DeviceHandle {
            info: fake_info,
            mmio: exo_os_drivers::MmioRegion::empty(),
            irq: exo_os_drivers::IrqHandle::empty(),
            pid: 16,
        };
        assert_eq!(virtio.attach(fake_handle), Err(DriverError::InvalidConfiguration));
    }
}
