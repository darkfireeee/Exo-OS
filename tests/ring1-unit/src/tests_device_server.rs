//! Unit tests of `device_server`.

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
