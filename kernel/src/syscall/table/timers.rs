//! # syscall/table/timers.rs — Timers, waits for a signal, and setting the clock

use super::common::{current_pid_u32, stat_inc, SyscallHandler};
use crate::process::alarms::{self, Left, REAL_TIMER};
use crate::process::core::{pcb::ProcessControlBlock, pid::Pid, registry::PROCESS_REGISTRY, tcb::ProcessThread};
use crate::process::signal::{delivery::MAX_SIGNAL_NUMBER, wait};
use crate::scheduler::timer::{clock, monotonic_ns};
use crate::syscall::fast_path::Timespec;
use crate::syscall::fs_bridge;
use crate::syscall::numbers::*;
use crate::syscall::validation::{read_user_typed, write_user_typed};

/// The handlers of this file, `None` for any other call.
pub fn handler(nr: u64) -> Option<SyscallHandler> {
    Some(match nr {
        SYS_TIMERFD_CREATE => sys_timerfd_create,
        SYS_TIMERFD_SETTIME => sys_timerfd_settime,
        SYS_TIMERFD_GETTIME => sys_timerfd_gettime,
        SYS_TIMER_CREATE => sys_timer_create,
        SYS_TIMER_SETTIME => sys_timer_settime,
        SYS_TIMER_GETTIME => sys_timer_gettime,
        SYS_TIMER_GETOVERRUN => sys_timer_getoverrun,
        SYS_TIMER_DELETE => sys_timer_delete,
        SYS_ALARM => sys_alarm,
        SYS_SETITIMER => sys_setitimer,
        SYS_GETITIMER => sys_getitimer,
        SYS_PAUSE => sys_pause,
        SYS_RT_SIGSUSPEND => sys_rt_sigsuspend,
        SYS_RT_SIGPENDING => sys_rt_sigpending,
        SYS_RT_SIGTIMEDWAIT => sys_rt_sigtimedwait,
        SYS_SIGNALFD => sys_signalfd,
        SYS_SIGNALFD4 => sys_signalfd4,
        SYS_PIDFD_OPEN => sys_pidfd_open,
        SYS_PIDFD_SEND_SIGNAL => sys_pidfd_send_signal,
        SYS_CLOCK_SETTIME => sys_clock_settime,
        SYS_SETTIMEOFDAY => sys_settimeofday,
        _ => return None,
    })
}

const CLOCK_REALTIME: u64 = 0;
const CLOCK_MONOTONIC: u64 = 1;
const CLOCK_BOOTTIME: u64 = 7;
const ABSOLUTE: u64 = 1;
const SECOND: u64 = 1_000_000_000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Itimerspec {
    interval: Timespec,
    value: Timespec,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timeval {
    seconds: i64,
    microseconds: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Itimerval {
    interval: Timeval,
    value: Timeval,
}

fn nanoseconds(time: Timespec) -> Result<u64, i64> {
    if time.tv_sec < 0 || !(0..SECOND as i64).contains(&time.tv_nsec) {
        return Err(EINVAL);
    }
    Ok((time.tv_sec as u64).saturating_mul(SECOND).saturating_add(time.tv_nsec as u64))
}

fn timespec(ns: u64) -> Timespec {
    Timespec { tv_sec: (ns / SECOND) as i64, tv_nsec: (ns % SECOND) as i64 }
}

fn read<T: Copy>(from: u64) -> Result<T, i64> {
    read_user_typed::<T>(from).map_err(|e| e.to_errno())
}

/// Writes the former state of a timer, if the program asked for it.
fn write_former(to: u64, left: Left) -> Result<(), i64> {
    if to == 0 {
        return Ok(());
    }
    write_user_typed(to, Itimerspec { interval: timespec(left.interval), value: timespec(left.first) }).map_err(|e| e.to_errno())
}

fn answer(result: Result<i64, i64>) -> i64 {
    result.unwrap_or_else(|errno| errno)
}

fn check_clock(clock: u64) -> Result<(), i64> {
    matches!(clock, CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME).then_some(()).ok_or(EINVAL)
}

/// Time of the first turn on the monotonic clock, 0 to stop the timer.
fn first_turn(spec: &Itimerspec, absolute: bool, realtime: bool) -> Result<(u64, u64), i64> {
    let (value, interval) = (nanoseconds(spec.value)?, nanoseconds(spec.interval)?);
    let next = match (value, absolute) {
        (0, _) => 0,
        (_, false) => monotonic_ns().saturating_add(value),
        (_, true) if realtime => value.saturating_sub(clock::realtime_offset_ns()).max(1),
        (_, true) => value,
    };
    Ok((next, interval))
}

fn process() -> Result<&'static ProcessControlBlock, i64> {
    PROCESS_REGISTRY.find_by_pid(Pid(current_pid_u32())).ok_or(ESRCH)
}

pub(super) fn thread() -> Result<&'static ProcessThread, i64> {
    let raw = crate::scheduler::core::switch::current_thread_raw();
    if raw.is_null() {
        return Err(ESRCH);
    }
    // SAFETY: the block of the running thread.
    let tid = unsafe { (*raw).tid };
    let thread = process()?.find_thread_by_tid(crate::process::core::pid::Tid(tid as u32));
    // SAFETY: the running thread is alive until the end of the call.
    unsafe { thread.as_ref() }.ok_or(ESRCH)
}

// ── timerfd ─────────────────────────────────────────────────────────────────

/// Clocks of the `timerfd` are all converted when the timer starts: only the monotonic one is kept.
pub fn sys_timerfd_create(clock: u64, flags: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_TIMERFD_CREATE);
    if let Err(errno) = check_clock(clock) {
        return errno;
    }
    fs_bridge::bridge_result(fs_bridge::fs_timerfd_create(flags as u32, clock == CLOCK_REALTIME, current_pid_u32()))
}

pub fn sys_timerfd_settime(fd: u64, flags: u64, new: u64, old: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_TIMERFD_SETTIME);
    answer((|| {
        if flags & !ABSOLUTE != 0 {
            return Err(EINVAL);
        }
        let pid = current_pid_u32();
        let spec: Itimerspec = read(new)?;
        let realtime = fs_bridge::timerfd_is_realtime(fd as u32, pid).map_err(|e| e.to_errno())?;
        let (next, interval) = first_turn(&spec, flags & ABSOLUTE != 0, realtime)?;
        let (first, interval) = fs_bridge::fs_timerfd_settime(fd as u32, next, interval, pid).map_err(|e| e.to_errno())?;
        write_former(old, Left { first, interval }).map(|()| 0)
    })())
}

pub fn sys_timerfd_gettime(fd: u64, out: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_TIMERFD_GETTIME);
    answer((|| {
        let (first, interval) = fs_bridge::fs_timerfd_gettime(fd as u32, current_pid_u32()).map_err(|e| e.to_errno())?;
        if out == 0 {
            return Err(EFAULT);
        }
        write_former(out, Left { first, interval }).map(|()| 0)
    })())
}

// ── POSIX timers ────────────────────────────────────────────────────────────

pub fn sys_timer_create(clock: u64, event: u64, out: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_TIMER_CREATE);
    const SIGEV_SIGNAL: u32 = 0;
    const SIGEV_NONE: u32 = 1;
    const SIGALRM: u32 = crate::process::signal::default::Signal::SIGALRM as u32;
    answer((|| {
        check_clock(clock)?;
        // `struct sigevent`: the value, then the signal, then who is told.
        let [_, _, signal, how] = if event == 0 { [0, 0, SIGALRM, SIGEV_SIGNAL] } else { read::<[u32; 4]>(event)? };
        let signal = match how {
            SIGEV_NONE => 0,
            SIGEV_SIGNAL if (1..=u32::from(MAX_SIGNAL_NUMBER)).contains(&signal) => signal as u8,
            _ => return Err(EINVAL),
        };
        let pid = current_pid_u32();
        let id = alarms::create(pid, signal).ok_or(EAGAIN)?;
        write_user_typed(out, id).map_err(|e| {
            alarms::delete(pid, id);
            e.to_errno()
        })?;
        Ok(0)
    })())
}

pub fn sys_timer_settime(id: u64, flags: u64, new: u64, old: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_TIMER_SETTIME);
    answer((|| {
        let spec: Itimerspec = read(new)?;
        let (next, interval) = first_turn(&spec, flags & ABSOLUTE != 0, false)?;
        let id = i32::try_from(id).map_err(|_| EINVAL)?;
        let former = alarms::set(current_pid_u32(), id, next, interval).ok_or(EINVAL)?;
        write_former(old, former).map(|()| 0)
    })())
}

pub fn sys_timer_gettime(id: u64, out: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_TIMER_GETTIME);
    answer((|| {
        let id = i32::try_from(id).map_err(|_| EINVAL)?;
        let left = alarms::get(current_pid_u32(), id).ok_or(EINVAL)?;
        if out == 0 {
            return Err(EFAULT);
        }
        write_former(out, left).map(|()| 0)
    })())
}

pub fn sys_timer_getoverrun(id: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_TIMER_GETOVERRUN);
    let missed = i32::try_from(id).ok().and_then(|id| alarms::missed(current_pid_u32(), id));
    missed.map_or(EINVAL, |missed| i64::from(missed.min(i32::MAX as u32)))
}

pub fn sys_timer_delete(id: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_TIMER_DELETE);
    let deleted = i32::try_from(id).is_ok_and(|id| alarms::delete(current_pid_u32(), id));
    if deleted { 0 } else { EINVAL }
}

// ── alarm and setitimer ─────────────────────────────────────────────────────

/// Seconds left before the former alarm, rounded up.
pub fn sys_alarm(seconds: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_ALARM);
    let seconds = u64::from(seconds as u32);
    let next = if seconds == 0 { 0 } else { monotonic_ns().saturating_add(seconds * SECOND) };
    alarms::set(current_pid_u32(), REAL_TIMER, next, 0).map_or(ENOMEM, |left| left.first.div_ceil(SECOND) as i64)
}

fn itimerval(left: Left) -> Itimerval {
    let time = |ns: u64| Timeval { seconds: (ns / SECOND) as i64, microseconds: (ns % SECOND).div_ceil(1000).min(999_999) as i64 };
    Itimerval { interval: time(left.interval), value: time(left.first) }
}

/// Only `ITIMER_REAL`: the time spent by a program is not measured.
pub fn sys_setitimer(which: u64, new: u64, old: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_SETITIMER);
    answer((|| {
        if which != 0 {
            return Err(EINVAL);
        }
        let time = |t: Timeval| nanoseconds(Timespec { tv_sec: t.seconds, tv_nsec: t.microseconds.checked_mul(1000).ok_or(EINVAL)? });
        let spec: Itimerval = if new == 0 { Itimerval::default() } else { read(new)? };
        let (value, interval) = (time(spec.value)?, time(spec.interval)?);
        let next = if value == 0 { 0 } else { monotonic_ns().saturating_add(value) };
        let former = alarms::set(current_pid_u32(), REAL_TIMER, next, interval).ok_or(ENOMEM)?;
        if old != 0 {
            write_user_typed(old, itimerval(former)).map_err(|e| e.to_errno())?;
        }
        Ok(0)
    })())
}

pub fn sys_getitimer(which: u64, out: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_GETITIMER);
    if which != 0 {
        return EINVAL;
    }
    let left = alarms::get(current_pid_u32(), REAL_TIMER).unwrap_or_default();
    write_user_typed(out, itimerval(left)).map_or_else(|e| e.to_errno(), |()| 0)
}

// ── Waiting for a signal ────────────────────────────────────────────────────

fn check_set_size(size: u64) -> Result<(), i64> {
    if size == 8 { Ok(()) } else { Err(EINVAL) }
}

pub fn sys_pause(_a1: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_PAUSE);
    answer(thread().map(|thread| {
        wait::wait_for_delivery(thread);
        EINTR
    }))
}

pub fn sys_rt_sigsuspend(mask: u64, size: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_RT_SIGSUSPEND);
    answer((|| {
        check_set_size(size)?;
        let (mask, thread) = (read::<u64>(mask)?, thread()?);
        let _mask = wait::TemporaryMask::enter(thread, mask);
        wait::wait_for_delivery(thread);
        Ok(EINTR)
    })())
}

pub fn sys_rt_sigpending(out: u64, size: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_RT_SIGPENDING);
    answer((|| {
        check_set_size(size)?;
        let blocked = thread()?.sched_tcb.signal_mask.load(core::sync::atomic::Ordering::Acquire);
        write_user_typed(out, wait::pending(process()?) & blocked).map_err(|e| e.to_errno())?;
        Ok(0)
    })())
}

pub fn sys_rt_sigtimedwait(set: u64, info: u64, timeout: u64, size: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_RT_SIGTIMEDWAIT);
    answer((|| {
        check_set_size(size)?;
        let wanted: u64 = read(set)?;
        let deadline = match timeout {
            0 => None,
            _ => Some(monotonic_ns().saturating_add(nanoseconds(read(timeout)?)?)),
        };
        let about = wait::wait_for(process()?, wanted, deadline).map_err(|end| match end {
            wait::WaitEnd::TimedOut => EAGAIN,
            wait::WaitEnd::Interrupted => EINTR,
        })?;
        if info != 0 {
            write_user_typed(info, crate::process::signal::handler::SigInfoC::from_queue(&about)).map_err(|e| e.to_errno())?;
        }
        Ok(about.signo.into())
    })())
}

/// `signalfd4(fd, mask, size, flags)`; `signalfd` is the same without flags.
pub fn sys_signalfd4(fd: u64, mask: u64, size: u64, flags: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_SIGNALFD4);
    answer((|| {
        check_set_size(size)?;
        let mask: u64 = read(mask)?;
        fs_bridge::fs_signalfd(fd as i32, mask, flags as u32, current_pid_u32()).map_err(|e| e.to_errno())
    })())
}

pub fn sys_signalfd(fd: u64, mask: u64, size: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    sys_signalfd4(fd, mask, size, 0, 0, 0)
}

// ── pidfd ───────────────────────────────────────────────────────────────────

pub fn sys_pidfd_open(target: u64, flags: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_PIDFD_OPEN);
    match u32::try_from(target) {
        Ok(target) if target != 0 && target <= i32::MAX as u32 => {
            fs_bridge::bridge_result(fs_bridge::fs_pidfd_open(target, flags as u32, current_pid_u32()))
        }
        _ => EINVAL,
    }
}

/// Same rights as `kill`, but never reaches another process that got the same number.
pub fn sys_pidfd_send_signal(fd: u64, signal: u64, info: u64, flags: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_PIDFD_SEND_SIGNAL);
    if info != 0 || flags != 0 {
        return EINVAL;
    }
    match fs_bridge::fs_pidfd_target(fd as u32, current_pid_u32()) {
        Ok(target) => crate::syscall::handlers::signal::sys_kill(target.into(), signal, 0, 0, 0, 0),
        Err(e) => e.to_errno(),
    }
}

// ── Setting the clock ───────────────────────────────────────────────────────

/// Sets the time for everybody, and the clock of the machine for the next start: `root`, and the server that asks the
/// time servers.
fn set_clock(ns: u64) -> i64 {
    use crate::security::{service_class_of, ServiceClass};
    let caller = current_pid_u32();
    let keeps_time = service_class_of(crate::process::core::pid::Pid(caller)) == ServiceClass::NetPolicyServer;
    if !keeps_time && !fs_bridge::caller_has_root_creds(caller) {
        return EPERM;
    }
    // SAFETY: the clock has its own lock.
    unsafe { clock::set_realtime_from_epoch(ns) };
    #[cfg(target_os = "none")]
    crate::arch::x86_64::time::rtc::follow(ns / 1_000_000_000);
    0
}

pub fn sys_clock_settime(clock: u64, time: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_CLOCK_SETTIME);
    if clock != CLOCK_REALTIME {
        return EINVAL;
    }
    answer(read(time).and_then(nanoseconds).map(set_clock))
}

pub fn sys_settimeofday(time: u64, _zone: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_SETTIMEOFDAY);
    answer((|| {
        let time: Timeval = read(time)?;
        let ns = time.microseconds.checked_mul(1000).ok_or(EINVAL)?;
        nanoseconds(Timespec { tv_sec: time.seconds, tv_nsec: ns }).map(set_clock)
    })())
}
