//! What the server asks of the kernel. The tests have their own.

use exo_syscall_abi as syscall;
use super::policy_advisor::SchedulingClass;

/// POSIX `struct sched_param` ABI shared with Ring 0 `sys_sched_setscheduler`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedParam {
    pub sched_priority: i32,
}

/// Converts a logical `SchedulingClass` and clamped `nice` into Ring 0 POSIX `SCHED_*`
/// constants (`kernel/src/scheduler/core/task.rs::SchedPolicy::from_posix`).
#[inline]
pub fn posix_policy_and_param(class: SchedulingClass, nice: i8) -> (u32, SchedParam) {
    match class {
        SchedulingClass::Cfs => (0, SchedParam { sched_priority: 0 }),
        SchedulingClass::Batch => (3, SchedParam { sched_priority: 0 }),
        SchedulingClass::Idle => (5, SchedParam { sched_priority: 0 }),
        SchedulingClass::Realtime => {
            let rt_prio = (50i32 - (nice as i32) * 2).clamp(1, 98);
            (2, SchedParam { sched_priority: rt_prio })
        }
        // The server has admitted the time that it needs (`realtime_admit.rs`): it goes before every `Realtime` one.
        SchedulingClass::Deadline => (2, SchedParam { sched_priority: 99 }),
    }
}

/// Kernel/IPC side-effect abstraction so `SchedulerService` is 100% testable on host.
pub trait SchedulerOps {
    fn apply_priority(&mut self, tid: u32, nice: i8) -> Result<(), i64>;
    fn apply_policy(&mut self, tid: u32, class: SchedulingClass, nice: i8) -> Result<(), i64>;
    fn apply_affinity(&mut self, tid: u32, affinity_mask: u64) -> Result<(), i64>;
    fn peer_class(&self, pid: u32) -> u8;
    fn peer_restrictions(&self, pid: u32) -> u32;
}

/// Production Ring 0 syscall implementation of [`SchedulerOps`].
pub struct KernelSchedulerOps;

impl SchedulerOps for KernelSchedulerOps {
    fn apply_priority(&mut self, tid: u32, nice: i8) -> Result<(), i64> {
        // SAFETY: standard POSIX ABI `setpriority(PRIO_PROCESS=0, tid, nice)` with scalar arguments.
        let rc = unsafe {
            syscall::syscall3(
                syscall::SYS_SETPRIORITY,
                0,
                tid as u64,
                (nice as i64) as u64,
            )
        };
        if rc < 0 {
            Err(rc)
        } else {
            Ok(())
        }
    }

    fn apply_policy(&mut self, tid: u32, class: SchedulingClass, nice: i8) -> Result<(), i64> {
        let (posix_policy, param) = posix_policy_and_param(class, nice);
        // SAFETY: `param` points to a valid `#[repr(C)] SchedParam` alive for the syscall.
        let rc = unsafe {
            syscall::syscall3(
                syscall::SYS_SCHED_SETSCHEDULER,
                tid as u64,
                posix_policy as u64,
                &param as *const SchedParam as u64,
            )
        };
        if rc < 0 {
            Err(rc)
        } else {
            Ok(())
        }
    }

    fn apply_affinity(&mut self, tid: u32, affinity_mask: u64) -> Result<(), i64> {
        let mask = affinity_mask;
        // SAFETY: `&mask` points to a valid `u64` alive for the duration of `SYS_SCHED_SETAFFINITY`.
        let rc = unsafe {
            syscall::syscall3(
                syscall::SYS_SCHED_SETAFFINITY,
                tid as u64,
                core::mem::size_of::<u64>() as u64,
                &mask as *const u64 as u64,
            )
        };
        if rc < 0 {
            Err(rc)
        } else {
            Ok(())
        }
    }

    fn peer_class(&self, pid: u32) -> u8 {
        syscall::peer_service_class(pid)
    }

    fn peer_restrictions(&self, pid: u32) -> u32 {
        syscall::peer_restrictions(pid)
    }
}

/// Returns `true` iff `(sender_pid, sender_class)` is `init_server` (highest Stratum 1 authority).
#[inline]
pub const fn is_init_authority(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1 || sender_class == syscall::SVC_INIT_SERVER
}

/// Returns `true` iff `(sender_pid, sender_class)` is a Stratum 1 supervisor (`init_server` / `exo_shield`).
#[inline]
pub const fn is_supervisor(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER | syscall::SVC_EXO_SHIELD
        )
}

/// Returns `true` iff `(pid, class)` is a core control-plane service protected from
/// scheduling tampering by non-init peers (including this server's own `self_pid`).
#[inline]
pub const fn is_protected_pid(pid: u32, class: u8, self_pid: u32) -> bool {
    pid <= 1
        || (self_pid != 0 && pid == self_pid)
        || matches!(
            class,
            syscall::SVC_INIT_SERVER
                | syscall::SVC_MEMORY_SERVER
                | syscall::SVC_VFS_SERVER
                | syscall::SVC_CRYPTO_SERVER
                | syscall::SVC_SCHEDULER_SERVER
                | syscall::SVC_EXO_SHIELD
        )
}

/// Returns `true` iff `restrictions` marks a target PID as confined/quarantined and
/// therefore ineligible for real-time (`Realtime` / `Deadline`) admission.
#[inline]
pub const fn is_target_confined(restrictions: u32) -> bool {
    (restrictions
        & (syscall::EXO_RESTRICT_SANDBOX_FULL | syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC))
        != 0
}

/// Kernel-attested `ServiceClass` privilege check for real-time policies and negative `nice`.
#[inline]
pub const fn is_rt_privileged(sender_pid: u32, sender_class: u8, owner_pid: u32) -> bool {
    if sender_pid == 1 {
        return true;
    }
    if matches!(
        sender_class,
        syscall::SVC_INIT_SERVER
            | syscall::SVC_EXO_SHIELD
            | syscall::SVC_SCHEDULER_SERVER
            | syscall::SVC_VIRTIO_DRIVER
    ) {
        return true;
    }
    sender_pid == owner_pid
        && matches!(
            sender_class,
            syscall::SVC_AUDIO_SERVER | syscall::SVC_FB_SERVER | syscall::SVC_EXO_COMPOSITOR
        )
}
