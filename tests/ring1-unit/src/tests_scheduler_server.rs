//! Unit tests of `scheduler_server`.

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
        classes.insert(2, syscall::SVC_MEMORY_SERVER);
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
    // Before every other one, by a policy that the kernel has: it never kept the deadlines of its former policy 6.
    let (policy, deadline) = posix_policy_and_param(SchedulingClass::Deadline, 0);
    let (_, highest) = posix_policy_and_param(SchedulingClass::Realtime, -20);
    assert_eq!((policy, deadline.sched_priority > highest.sched_priority), (2, true));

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
