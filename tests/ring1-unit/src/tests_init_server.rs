//! Unit tests of `init_server`.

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
