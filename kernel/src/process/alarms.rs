//! alarms.rs — Timers that send a signal: `alarm`, `setitimer` and the POSIX timers.
//!
//! One list for all the processes, and one kernel thread that sleeps until the next one is due.
//! Late or very short timers do not pile up: the turns that were missed are only counted.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::process::core::pid::Pid;
use crate::process::lifecycle::create::{create_kthread, KthreadParams};
use crate::process::signal::{default::Signal, delivery::send_signal_number_to_pid};
use crate::scheduler::core::switch::current_thread_raw;
use crate::scheduler::core::task::Priority;
use crate::scheduler::sync::spinlock::SpinLock;
use crate::scheduler::timer::{monotonic_ns, sleep};

/// `id` of the timer of `alarm` and `setitimer(ITIMER_REAL)`.
pub const REAL_TIMER: i32 = -1;
/// POSIX timers of one process.
const MAX_TIMERS: usize = 64;
/// Shortest time between two rounds of the thread.
const ROUND_NS: u64 = 1_000_000;

#[derive(Clone, Copy)]
struct Alarm {
    pid: u32,
    id: i32,
    /// 0: nothing is sent.
    signal: u8,
    /// Time of the next signal, 0 if the timer is stopped.
    next: u64,
    /// 0: only once.
    interval: u64,
    missed: u32,
}

impl Alarm {
    /// If the timer is due, sets up its next turn.
    fn ring(&mut self, now: u64) -> bool {
        if self.next == 0 || self.next > now {
            return false;
        }
        let turns = (now - self.next).checked_div(self.interval).unwrap_or(0);
        self.missed = u32::try_from(turns).unwrap_or(u32::MAX);
        self.next = if self.interval == 0 { 0 } else { self.next.saturating_add(turns * self.interval).saturating_add(self.interval) };
        true
    }
}

static ALARMS: SpinLock<Vec<Alarm>> = SpinLock::new(Vec::new());
static WORKER: AtomicU64 = AtomicU64::new(0);

/// What is left before the next signal, and the interval, in nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Left {
    pub first: u64,
    pub interval: u64,
}

fn left(alarm: &Alarm) -> Left {
    let first = if alarm.next == 0 { 0 } else { alarm.next.saturating_sub(monotonic_ns()).max(1) };
    Left { first, interval: alarm.interval }
}

/// Creates a stopped timer and returns its number. `None`: too many.
pub fn create(pid: u32, signal: u8) -> Option<i32> {
    let mut alarms = ALARMS.lock();
    let taken = |id: i32| alarms.iter().any(|a| a.pid == pid && a.id == id);
    let id = (0..MAX_TIMERS as i32).find(|&id| !taken(id))?;
    alarms.try_reserve(1).ok()?;
    alarms.push(Alarm { pid, id, signal, next: 0, interval: 0, missed: 0 });
    Some(id)
}

/// Starts a timer at `next` on the monotonic clock, or stops it with 0. Returns its former
/// state, or `None` if it does not exist.
pub fn set(pid: u32, id: i32, next: u64, interval: u64) -> Option<Left> {
    let mut alarms = ALARMS.lock();
    let found = alarms.iter().position(|a| a.pid == pid && a.id == id);
    let at = match found {
        Some(at) => at,
        None if id == REAL_TIMER => {
            alarms.try_reserve(1).ok()?;
            alarms.push(Alarm { pid, id, signal: Signal::SIGALRM.number(), next: 0, interval: 0, missed: 0 });
            alarms.len() - 1
        }
        None => return None,
    };
    let before = left(&alarms[at]);
    alarms[at] = Alarm { next, interval, missed: 0, ..alarms[at] };
    drop(alarms);
    let worker = WORKER.load(Ordering::Acquire);
    if next != 0 && worker != 0 {
        sleep::wake_sleeping_tcb(worker);
    }
    Some(before)
}

fn find<T>(pid: u32, id: i32, read: impl FnOnce(&Alarm) -> T) -> Option<T> {
    ALARMS.lock().iter().find(|a| a.pid == pid && a.id == id).map(read)
}

pub fn get(pid: u32, id: i32) -> Option<Left> {
    find(pid, id, left)
}

pub fn missed(pid: u32, id: i32) -> Option<u32> {
    find(pid, id, |alarm| alarm.missed)
}

/// Those of this process, for the kernel that comes after this one: the clock goes on as it was.
pub fn to_be_kept(pid: u32) -> Vec<[u64; 5]> {
    let words = |a: &Alarm| [u64::from(a.id.cast_unsigned()), a.signal.into(), a.next, a.interval, a.missed.into()];
    ALARMS.lock().iter().filter(|alarm| alarm.pid == pid).map(words).collect()
}

/// `false` if there is no memory for them.
pub fn take_back(pid: u32, kept: &[[u64; 5]]) -> bool {
    let mut alarms = ALARMS.lock();
    if alarms.try_reserve(kept.len()).is_err() {
        return false;
    }
    alarms.extend(kept.iter().map(|&[id, signal, next, interval, missed]| {
        Alarm { pid, id: (id as u32).cast_signed(), signal: signal as u8, next, interval, missed: missed as u32 }
    }));
    drop(alarms);
    let worker = WORKER.load(Ordering::Acquire);
    if worker != 0 && !kept.is_empty() {
        sleep::wake_sleeping_tcb(worker);
    }
    true
}

pub fn delete(pid: u32, id: i32) -> bool {
    let mut alarms = ALARMS.lock();
    let at = alarms.iter().position(|a| a.pid == pid && a.id == id);
    at.map(|at| alarms.swap_remove(at)).is_some()
}

/// Called when a process ends (`all`), or starts another program: only `alarm` goes on then.
pub fn forget(pid: u32, all: bool) {
    ALARMS.lock().retain(|a| a.pid != pid || !all && a.id == REAL_TIMER);
}

/// Sends what is due, and returns the time of the next signal.
fn round(now: u64) -> u64 {
    loop {
        let mut due = [(0u32, 0u8); 32];
        let mut count = 0;
        let mut next = u64::MAX;
        for alarm in ALARMS.lock().iter_mut() {
            if count < due.len() && alarm.ring(now) {
                due[count] = (alarm.pid, alarm.signal);
                count += 1;
            }
            if alarm.next != 0 {
                next = next.min(alarm.next);
            }
        }
        for &(pid, signal) in due[..count].iter().filter(|due| due.1 != 0) {
            // The process may have just ended.
            let _ = send_signal_number_to_pid(Pid(pid), signal);
        }
        if count < due.len() {
            return next;
        }
    }
}

fn work(_: usize) -> ! {
    WORKER.store(current_thread_raw() as u64, Ordering::Release);
    loop {
        let now = monotonic_ns();
        let next = round(now).min(now + 60_000_000_000);
        // A timer set meanwhile is seen here, or wakes this thread.
        let sooner = || ALARMS.lock().iter().any(|a| a.next != 0 && a.next < next);
        sleep::sleep_until_ns_if(next.max(now + ROUND_NS), || !sooner());
    }
}

/// Starts the thread. Called once at boot.
pub fn start() {
    let _ = create_kthread(&KthreadParams {
        entry: work,
        arg: 0,
        target_cpu: 0,
        priority: Priority::NORMAL_DEFAULT,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missed_turns_are_counted_and_not_sent_one_by_one() {
        let mut alarm = Alarm { pid: 1, id: 0, signal: 14, next: 100, interval: 10, missed: 0 };
        assert!(!alarm.ring(99));
        assert!(alarm.ring(100) && alarm.next == 110 && alarm.missed == 0);
        assert!(alarm.ring(145) && alarm.next == 150 && alarm.missed == 3);
        assert!(!alarm.ring(149));
        // The shortest interval, after a very long time: no overflow, and it does not ring twice.
        let mut alarm = Alarm { next: 1, interval: 1, ..alarm };
        assert!(alarm.ring(u64::MAX - 1) && !alarm.ring(u64::MAX - 1));
        // Only once.
        let mut once = Alarm { next: 5, interval: 0, ..alarm };
        assert!(once.ring(7) && once.next == 0 && !once.ring(8));
    }

    #[test]
    fn timers_belong_to_their_process() {
        let id = create(900_001, 10).expect("timer");
        assert!(set(900_002, id, 5, 0).is_none() && !delete(900_002, id) && get(900_002, id).is_none());
        assert_eq!(set(900_001, id, monotonic_ns() + 1_000_000_000_000, 7), Some(Left::default()));
        assert_eq!(get(900_001, id).map(|left| left.interval), Some(7));
        set(900_001, REAL_TIMER, u64::MAX, 0).expect("alarm");
        while create(900_001, 10).is_some() {}
        assert_eq!(ALARMS.lock().iter().filter(|a| a.pid == 900_001).count(), MAX_TIMERS + 1);
        // Another program: its timers are not those of the former one.
        forget(900_001, false);
        assert!(get(900_001, REAL_TIMER).is_some() && get(900_001, id).is_none());
        forget(900_001, true);
        assert!(get(900_001, REAL_TIMER).is_none());
    }
}
