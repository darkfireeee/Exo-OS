//! # syscall/table/ipc/system_ops.rs — Handlers for kernel logs, process list, perf, and Phoenix

use core::sync::atomic::Ordering;

use crate::syscall::table::common::*;
use crate::process::core::pcb::ProcessControlBlock;
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::syscall::numbers::*;
use crate::syscall::validation::{copy_to_user, check_user_buffer};

/// `exo_log(buf_ptr, len, level)` — direct log to kernel ring buffer in 256-byte chunks.
pub fn sys_exo_log(buf_ptr: u64, len: u64, _level: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXO_LOG);
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    let class = crate::security::service_class_of(Pid(caller_pid));
    // The console of the user goes through this server.
    let write = if class == crate::security::ServiceClass::TtyServer {
        crate::arch::x86_64::terminal::debug_write_private
    } else {
        crate::arch::x86_64::terminal::debug_write
    };
    if caller_pid > 1 {
        let is_service = class != crate::security::ServiceClass::Unknown;
        let is_root = PROCESS_REGISTRY
            .find_by_pid(Pid(caller_pid))
            .map(|pcb| pcb.is_root())
            .unwrap_or(false);
        if !is_service && !is_root {
            return EPERM;
        }
    }
    let log_len = (len as usize).min(4096);
    if log_len == 0 {
        return 0;
    }
    if let Err(e) = check_user_buffer(buf_ptr, log_len, 4096) {
        return e.to_errno();
    }
    let mut kbuf = [0u8; 256];
    let mut offset = 0usize;
    while offset < log_len {
        let chunk = (log_len - offset).min(kbuf.len());
        if crate::syscall::validation::copy_from_user(
            kbuf.as_mut_ptr(),
            (buf_ptr + offset as u64) as *const u8,
            chunk,
        )
        .is_err()
        {
            return EFAULT;
        }
        write(&kbuf[..chunk]);
        offset += chunk;
    }
    0
}

const EXO_PROCESS_NAME_LEN: usize = 16;
const EXO_PROCESS_LIST_MAX: usize = 4096;

#[repr(C)]
#[derive(Clone, Copy)]
struct ExoProcessInfo {
    pid: u32,
    ppid: u32,
    state: u32,
    threads: u32,
    name: [u8; EXO_PROCESS_NAME_LEN],
    utime_ns: u64,
    stime_ns: u64,
}

/// Denies inspection syscalls when the calling process is under `SANDBOX_FULL`.
fn ensure_not_full_sandbox() -> Result<(), i64> {
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid != 0
        && (crate::security::zero_trust::process_restrictions(caller_pid)
            & crate::security::zero_trust::context::restriction_flags::SANDBOX_FULL)
            != 0
    {
        return Err(EPERM);
    }
    Ok(())
}

/// Whom a program sees: those of its own user. When a server works, and for how long, tells what others do with it. The
/// services of the system see everybody: among them the shell of the console and the desktop, that show the list to people.
fn sees_everybody(caller: Pid) -> bool {
    crate::syscall::fs_bridge::caller_has_root_creds(caller.0)
        || crate::security::service_class_of(caller) != crate::security::ServiceClass::Unknown
}

/// `exo_process_list(buf, capacity, entry_size)` — snapshot of the PCB registry.
pub fn sys_exo_process_list(
    buf_ptr: u64,
    capacity: u64,
    entry_size: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_PROCESS_LIST);
    if let Err(errno) = ensure_not_full_sandbox() {
        return errno;
    }
    let expected = core::mem::size_of::<ExoProcessInfo>();
    if entry_size != expected as u64 {
        return EINVAL;
    }
    let caller = Pid(crate::syscall::fast_path::syscall_current_pid());
    let user_of = |pcb: &ProcessControlBlock| pcb.creds.lock().uid;
    let own = PROCESS_REGISTRY.find_by_pid(caller).map(|pcb| user_of(&pcb));
    let everybody = sees_everybody(caller);
    let is_shown = |pcb: &ProcessControlBlock| everybody || own == Some(user_of(pcb));
    if capacity == 0 {
        let mut count = 0;
        PROCESS_REGISTRY.for_each(|pcb| count += i64::from(is_shown(pcb)));
        return count;
    }
    if capacity > EXO_PROCESS_LIST_MAX as u64 {
        return E2BIG;
    }
    let capacity = capacity as usize;
    let total_len = match capacity.checked_mul(expected) {
        Some(len) => len,
        None => return E2BIG,
    };
    if check_user_buffer(buf_ptr, total_len, EXO_PROCESS_LIST_MAX * expected).is_err() {
        return EFAULT;
    }

    let mut written = 0usize;
    let mut fault = false;
    PROCESS_REGISTRY.for_each(|pcb| {
        if written >= capacity || fault || !is_shown(pcb) {
            return;
        }
        let entry = ExoProcessInfo {
            pid: pcb.pid.0,
            ppid: pcb.shown_ppid().0,
            state: pcb.state.load(Ordering::Acquire),
            threads: pcb.thread_count.load(Ordering::Acquire),
            name: pcb.name_snapshot(),
            utime_ns: pcb.time_used_ns(),
            // That of the kernel for this process is not counted apart.
            stime_ns: 0,
        };
        let dst = (buf_ptr as *mut u8).wrapping_add(written * expected);
        let src = &entry as *const ExoProcessInfo as *const u8;
        if copy_to_user(dst, src, expected).is_err() {
            fault = true;
        } else {
            written += 1;
        }
    });

    if fault {
        EFAULT
    } else {
        written as i64
    }
}

#[inline]
fn perf_value(value: u64) -> i64 {
    core::cmp::min(value, i64::MAX as u64) as i64
}

/// `exo_perf_read(metric, index)` — read bounded kernel counters.
pub fn sys_exo_perf_read(metric: u64, index: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXO_PERF_READ);
    if let Err(errno) = ensure_not_full_sandbox() {
        return errno;
    }
    match metric {
        EXO_PERF_SYSCALL_COUNT => {
            if index >= SYSCALL_TABLE_SIZE as u64 {
                EINVAL
            } else {
                perf_value(syscall_table_stat(index as usize))
            }
        }
        EXO_PERF_DISPATCH_TOTAL => perf_value(crate::syscall::dispatch_stats().total),
        EXO_PERF_DISPATCH_FAST_PATH => perf_value(crate::syscall::dispatch_stats().fast_path),
        EXO_PERF_DISPATCH_SLOW_PATH => perf_value(crate::syscall::dispatch_stats().slow_path),
        EXO_PERF_DISPATCH_ENOSYS => perf_value(crate::syscall::dispatch_stats().enosys),
        _ => ipc_metric(metric).map_or(EINVAL, perf_value),
    }
}

/// The counters of messages and futexes that `exo_perf_read` shows.
fn ipc_metric(metric: u64) -> Option<u64> {
    use crate::memory::utils::futex_table::FUTEX_STATS;
    let ipc = crate::ipc::ipc_stats_snapshot();
    Some(match metric {
        EXO_PERF_IPC_MESSAGES_SENT => ipc.messages_sent(),
        EXO_PERF_IPC_MESSAGES_RECEIVED => ipc.messages_received(),
        EXO_PERF_IPC_MESSAGES_DROPPED => ipc.messages_dropped(),
        EXO_PERF_IPC_RPC_CALLS => ipc.rpc_calls(),
        EXO_PERF_IPC_RPC_TIMEOUTS => ipc.rpc_timeouts(),
        EXO_PERF_IPC_FUTEX_WAITS => FUTEX_STATS.wait_calls.load(Ordering::Relaxed),
        EXO_PERF_IPC_FUTEX_WAKES => FUTEX_STATS.wake_calls.load(Ordering::Relaxed),
        _ => return None,
    })
}

fn caller_is_privileged_perf_controller() -> bool {
    let caller = current_pid_u32();
    caller <= 1 || crate::security::can_inject_src_pid(Pid(caller))
}

pub fn sys_exo_perf_enable(_a1: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXO_PERF_ENABLE);
    // FIX-25: Restrict PMU/perf control strictly to kernel/init/attested root Ring 1 services.
    if !caller_is_privileged_perf_controller() {
        return EPERM;
    }
    0
}

pub fn sys_exo_perf_disable(_a1: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXO_PERF_DISABLE);
    if !caller_is_privileged_perf_controller() {
        return EPERM;
    }
    0
}

/// `exo_phoenix_state_set(state)` — synchronizes a root Phoenix transition.
pub fn sys_exo_phoenix_state_set(
    state: u64,
    _a2: u64,
    _a3: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_PHOENIX_STATE_SET);
    if state > u8::MAX as u64 {
        return EINVAL;
    }
    if !matches!(state as u8, 1 | 9 | 10) {
        return EINVAL;
    }
    let caller = current_pid_u32();
    if caller != 1 && crate::security::service_class_of(Pid(caller)) != crate::security::ServiceClass::NetworkServer {
        return EPERM;
    }
    if crate::exophoenix::try_set_state_raw(state as u8) {
        0
    } else {
        EINVAL
    }
}

/// `exo_phoenix_state_get()` — returns current Phoenix state.
pub fn sys_exo_phoenix_state_get(
    _a1: u64,
    _a2: u64,
    _a3: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_PHOENIX_STATE_GET);
    crate::exophoenix::state() as u8 as i64
}

/// `sys_phoenix_force(reason, out_ptr, out_len)` (`SYS_PHOENIX_FORCE = 523`, Spec §6.2).
///
/// Triggers a real O(1) 3-Strata ExoPhoenix switch cycle with serialized TSC milestones `t0..t6`,
/// Golden RAM Mirror verification, `crypto_server` CSPRNG reseed, SSR v7 `+0xC000` persistence,
/// `ExoLedger` audit entry, and `[EXO_PHOENIX_SLA]` serial emission.
pub fn sys_phoenix_force(
    reason: u64,
    out_ptr: u64,
    out_len: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_PHOENIX_FORCE);
    if let Err(errno) = ensure_not_full_sandbox() {
        return errno;
    }

    let caller = current_pid_u32();
    if caller > 1 {
        let restrictions = crate::security::zero_trust::process_restrictions(caller);
        if (restrictions & crate::security::zero_trust::restriction_flags::NO_RING1_CRITICAL_IPC)
            != 0
        {
            return EPERM;
        }
        let class = crate::security::service_class_of(Pid(caller));
        let privileged_class = matches!(
            class,
            crate::security::ServiceClass::InitServer
                | crate::security::ServiceClass::ExoShield
        );
        let is_root = PROCESS_REGISTRY
            .find_by_pid(Pid(caller))
            .map(|pcb| pcb.is_root())
            .unwrap_or(false);
        if !privileged_class && !is_root {
            return EPERM;
        }
    }

    let reason_u32 = if reason == 0 {
        exo_phoenix_ssr::metrics::PHOENIX_REASON_FORCE_SYSCALL
    } else {
        reason as u32
    };

    let record = match crate::exophoenix::handoff::force_phoenix_switch_cycle(reason_u32) {
        Ok(rec) => rec,
        Err(_) => return -5, // EIO
    };

    if out_ptr != 0 {
        let rec_size = core::mem::size_of::<exo_phoenix_ssr::metrics::PhoenixTimingRecord>();
        if out_len != 0 && (out_len as usize) < rec_size {
            return EINVAL;
        }
        if check_user_buffer(out_ptr, rec_size, rec_size).is_err() {
            return EFAULT;
        }
        let src = &record as *const exo_phoenix_ssr::metrics::PhoenixTimingRecord as *const u8;
        if copy_to_user(out_ptr as *mut u8, src, rec_size).is_err() {
            return EFAULT;
        }
    }

    0
}

/// `volume_set(number, window, size)`: see `fs_bridge::removable`.
pub fn sys_volume_set(number: u64, window: u64, size: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_VOLUME_SET);
    let pid = crate::syscall::fast_path::syscall_current_pid();
    crate::syscall::fs_bridge::removable::volume_set(number, window, size, pid).unwrap_or_else(|error| error.to_errno())
}

/// `sys_exophoenix_test(subcmd, arg0, arg1, arg2)` (`SYS_EXOPHOENIX_TEST = 524`).
///
/// - `subcmd == 0`: read latest `PhoenixTimingRecord` from SSR v7 `+0xC000` into `(arg0, arg1)`.
/// - `subcmd == 1`: verify `ExoLedger` BLAKE3 cryptographic hash chain across P0 + ring buffer.
/// - `subcmd == 9..=18`: destructive qualification fault injectors — **strictly gated by
///   `#[cfg(feature = "phoenix-fault-injection")]` + `CAP_PHOENIX_FAULT_INJECT`** (returns `-ENOSYS`
///   when compiled without `phoenix-fault-injection`, guaranteeing 0 hooks in `EXO_PROFILE=pure`).
pub fn sys_exophoenix_test(
    subcmd: u64,
    arg0: u64,
    arg1: u64,
    arg2: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXOPHOENIX_TEST);
    if let Err(errno) = ensure_not_full_sandbox() {
        return errno;
    }

    match subcmd {
        0 => {
            let rec_size = core::mem::size_of::<exo_phoenix_ssr::metrics::PhoenixTimingRecord>();
            if arg0 == 0 {
                return rec_size as i64;
            }
            if arg1 != 0 && (arg1 as usize) < rec_size {
                return EINVAL;
            }
            if check_user_buffer(arg0, rec_size, rec_size).is_err() {
                return EFAULT;
            }
            let record = crate::exophoenix::ssr::read_timing_record();
            let src = &record as *const exo_phoenix_ssr::metrics::PhoenixTimingRecord as *const u8;
            if copy_to_user(arg0 as *mut u8, src, rec_size).is_err() {
                return EFAULT;
            }
            rec_size as i64
        }
        1 => match crate::security::exoledger::verify_chain_integrity() {
            Ok(verified_entries) => verified_entries as i64,
            Err(_) => -5, // EIO: chain integrity violated
        },
        #[cfg(feature = "phoenix-fault-injection")]
        9..=19 => {
            let caller = current_pid_u32();
            crate::exophoenix::fault_inject::dispatch_fault_injection(
                caller, subcmd, arg0, arg1, arg2,
            )
        }
        #[cfg(not(feature = "phoenix-fault-injection"))]
        9..=19 => {
            let _ = arg2;
            ENOSYS
        }
        _ => EINVAL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_futex_call_shows_in_its_metric() {
        let before = ipc_metric(EXO_PERF_IPC_FUTEX_WAKES).expect("a metric");
        crate::memory::utils::futex_table::FUTEX_STATS.wake_calls.fetch_add(1, Ordering::Relaxed);
        assert_eq!(ipc_metric(EXO_PERF_IPC_FUTEX_WAKES), Some(before + 1));
        assert_eq!(ipc_metric(u64::MAX), None);
    }
}
