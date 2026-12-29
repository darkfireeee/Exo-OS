// kernel/src/scheduler/timer/hrtimer.rs
//
// Timers of sleeping threads: one heap per CPU, sorted by expiry.
//
// A thread has at most one timer, and each heap has room for all the threads that the system
// may have: arming a timer never fails for lack of room, however many programs sleep. The
// thread block holds the place of its timer, so that cancelling does not search.

use crate::scheduler::core::preempt::IrqGuard;
use crate::scheduler::core::runqueue::max_threads;
use crate::scheduler::core::task::{TaskState, ThreadControlBlock};
use crate::scheduler::smp::topology::MAX_CPUS;
use crate::scheduler::timer::clock::monotonic_ns;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use spin::Mutex;

#[derive(Clone, Copy)]
struct Timer {
    expiry_ns: u64,
    thread: NonNull<ThreadControlBlock>,
}

/// Binary heap: the first timer to expire is at index 0.
struct Heap {
    timers: Vec<Timer>,
}

// SAFETY: the threads outlive their timers (`cancel` on exit), and the heap is behind a lock.
unsafe impl Send for Heap {}

/// What a thread block says of its timer: CPU + 1 in the high half, index in the low half.
fn place(cpu: usize, index: usize) -> u64 {
    (cpu as u64 + 1) << 32 | index as u64
}

impl Heap {
    /// Puts `timer` at `index` and tells its thread.
    fn put(&mut self, cpu: usize, index: usize, timer: Timer) {
        self.timers[index] = timer;
        // SAFETY: a thread with a timer is alive.
        unsafe { timer.thread.as_ref() }.sleep_timer().store(place(cpu, index), Ordering::Release);
    }

    /// Moves the timer at `index` to its place, up or down.
    fn settle(&mut self, cpu: usize, mut index: usize) {
        let timer = self.timers[index];
        while index > 0 && self.timers[(index - 1) / 2].expiry_ns > timer.expiry_ns {
            self.put(cpu, index, self.timers[(index - 1) / 2]);
            index = (index - 1) / 2;
        }
        loop {
            let left = 2 * index + 1;
            let Some(child) = (left..self.timers.len().min(left + 2)).min_by_key(|&i| self.timers[i].expiry_ns) else {
                break;
            };
            if self.timers[child].expiry_ns >= timer.expiry_ns {
                break;
            }
            self.put(cpu, index, self.timers[child]);
            index = child;
        }
        self.put(cpu, index, timer);
    }

    fn insert(&mut self, cpu: usize, timer: Timer) -> bool {
        if self.timers.len() == self.timers.capacity() {
            return false;
        }
        self.timers.push(timer);
        self.settle(cpu, self.timers.len() - 1);
        true
    }

    fn remove(&mut self, cpu: usize, index: usize) -> Timer {
        let timer = self.timers.swap_remove(index);
        if index < self.timers.len() {
            self.settle(cpu, index);
        }
        // SAFETY: a thread with a timer is alive.
        unsafe { timer.thread.as_ref() }.sleep_timer().store(0, Ordering::Release);
        timer
    }
}

static HEAPS: [Mutex<Heap>; MAX_CPUS] = [const { Mutex::new(Heap { timers: Vec::new() }) }; MAX_CPUS];


/// Gives their room to the heaps of `nr_cpus` CPUs. Called at boot.
pub fn init(nr_cpus: usize) {
    for heap in &HEAPS[..nr_cpus.min(MAX_CPUS)] {
        let mut heap = heap.lock();
        let room = max_threads().saturating_sub(heap.timers.len());
        heap.timers.reserve_exact(room);
    }
}

/// Wakes `thread` at `expiry_ns`, on the CPU `cpu`. False if this CPU has no timers yet.
///
/// # Safety
/// The thread has no other timer, and [`cancel`] is called before its block is freed.
pub unsafe fn arm(cpu: usize, expiry_ns: u64, thread: NonNull<ThreadControlBlock>) -> bool {
    let _irq = IrqGuard::new();
    // SAFETY: caller's contract: it is alive.
    unsafe { thread.as_ref() }.sleep_until().store(expiry_ns, Ordering::Release);
    HEAPS[cpu].lock().insert(cpu, Timer { expiry_ns, thread })
}

/// The timers of the `nr_cpus` first processors, made again from what the threads want, after a fault of the kernel that may have
/// come in the middle of a change. `all_threads` gives each of them once.
pub fn make_again(nr_cpus: usize, all_threads: impl Fn(&mut dyn FnMut(NonNull<ThreadControlBlock>))) {
    let _irq = IrqGuard::new();
    let count = nr_cpus.min(MAX_CPUS);
    HEAPS[..count].iter().for_each(|heap| heap.lock().timers.clear());
    all_threads(&mut |thread| {
        // SAFETY: those that are given are alive.
        let tcb = unsafe { thread.as_ref() };
        tcb.sleep_timer().store(0, Ordering::Release);
        let expiry_ns = tcb.sleep_until().load(Ordering::Acquire);
        if expiry_ns != 0 && tcb.state() == TaskState::Sleeping {
            let cpu = tcb.current_cpu().0 as usize;
            let cpu = if cpu < count { cpu } else { 0 };
            // There is room for all threads: see `init`.
            let _has_room = HEAPS[cpu].lock().insert(cpu, Timer { expiry_ns, thread });
        }
    });
}

/// Cancels the timer of `thread`, if it has one. When this returns, the timer is not firing.
pub fn cancel(thread: &ThreadControlBlock) {
    let _irq = IrqGuard::new();
    thread.sleep_until().store(0, Ordering::Release);
    loop {
        let seen = thread.sleep_timer().load(Ordering::Acquire);
        let Some(cpu) = (seen >> 32).checked_sub(1).map(|cpu| cpu as usize) else {
            return;
        };
        let mut heap = HEAPS[cpu].lock();
        // Under the lock, the place no longer moves.
        let now = thread.sleep_timer().load(Ordering::Acquire);
        if now >> 32 == seen >> 32 {
            heap.remove(cpu, now as u32 as usize);
            return;
        }
    }
}

/// True if the time of a thread has come on the CPU `cpu`.
pub fn has_expired(cpu: usize) -> bool {
    let _irq = IrqGuard::new();
    let now = monotonic_ns();
    HEAPS[cpu].lock().timers.first().is_some_and(|timer| timer.expiry_ns <= now)
}

/// Wakes the threads whose time has come on the CPU `cpu`. Called by its tick, alone in the kernel.
pub fn fire_expired(cpu: usize) -> usize {
    let _irq = IrqGuard::new();
    let now = monotonic_ns();
    let mut fired = 0;
    let mut heap = HEAPS[cpu].lock();
    while heap.timers.first().is_some_and(|timer| timer.expiry_ns <= now) {
        let timer = heap.remove(cpu, 0);
        // SAFETY: the thread cannot go away while the heap is locked: its exit calls `cancel`.
        unsafe { super::sleep::wake_thread(timer.thread) };
        fired += 1;
    }
    fired
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;

    fn thread() -> NonNull<ThreadControlBlock> {
        NonNull::from(Box::leak(Box::new(crate::scheduler::core::task::test_thread())))
    }

    fn place_of(thread: NonNull<ThreadControlBlock>) -> u64 {
        // SAFETY: leaked by `thread`.
        unsafe { thread.as_ref() }.sleep_timer().load(Ordering::Relaxed)
    }

    #[test]
    fn thousands_of_threads_sleep_and_wake_in_order() {
        const THREADS: u64 = 3000;
        let mut heap = Heap { timers: Vec::with_capacity(THREADS as usize) };
        let threads: Vec<_> = (0..THREADS).map(|_| thread()).collect();
        // A permutation: 1009 and 3000 have no common divisor.
        for (i, &thread) in threads.iter().enumerate() {
            assert!(heap.insert(3, Timer { expiry_ns: i as u64 * 1009 % THREADS, thread }));
        }
        assert!(!heap.insert(3, Timer { expiry_ns: 0, thread: thread() }), "no silent growth");
        // One out of three is cancelled, wherever it is.
        for (i, &thread) in threads.iter().enumerate().filter(|(i, _)| i % 3 == 0) {
            let index = place_of(thread) as u32 as usize;
            assert_eq!(heap.remove(3, index).expiry_ns, i as u64 * 1009 % THREADS);
            assert_eq!(place_of(thread), 0);
        }
        let mut last = 0;
        for left in (0..THREADS as usize * 2 / 3).rev() {
            let timer = heap.remove(3, 0);
            assert!(timer.expiry_ns >= last);
            last = timer.expiry_ns;
            assert_eq!(heap.timers.len(), left);
            if let Some(next) = heap.timers.first() {
                assert_eq!(place_of(next.thread), place(3, 0));
            }
        }
    }

    /// The heap says anything after a fault: each thread that sleeps until a time has its timer again, and nobody else has one.
    #[test]
    fn timers_are_made_again_from_the_threads() {
        const CPU: usize = 5;
        HEAPS[CPU].lock().timers.reserve_exact(64);
        let threads: Vec<_> = (0..40).map(|_| thread()).collect();
        for (i, thread) in threads.iter().enumerate() {
            // SAFETY: leaked threads, one timer each.
            let tcb = unsafe { thread.as_ref() };
            tcb.cpu_id.store(CPU as u64, Ordering::Relaxed);
            tcb.set_state(if i % 4 == 0 { TaskState::Runnable } else { TaskState::Sleeping });
            // SAFETY: as above.
            assert!(unsafe { arm(CPU, 1000 - i as u64, *thread) });
        }
        // SAFETY: as above.
        unsafe { cancel(threads[7].as_ref()) };
        let mut heap = HEAPS[CPU].lock();
        heap.timers.truncate(11);
        heap.timers.iter_mut().for_each(|timer| timer.expiry_ns = 3);
        drop(heap);
        make_again(CPU + 1, |see| threads.iter().for_each(|&thread| see(thread)));
        let mut heap = HEAPS[CPU].lock();
        for i in (0..40).rev().filter(|i| i % 4 != 0 && *i != 7) {
            assert_eq!(place_of(heap.timers[0].thread), place(CPU, 0));
            let timer = heap.remove(CPU, 0);
            assert!((timer.thread, timer.expiry_ns) == (threads[i], 1000 - i as u64));
        }
        assert!(heap.timers.is_empty() && place_of(threads[7]) == 0 && place_of(threads[4]) == 0);
    }

    #[test]
    fn a_cancelled_timer_is_gone_and_cancelling_twice_is_harmless() {
        const CPU: usize = MAX_CPUS - 1;
        HEAPS[CPU].lock().timers.reserve_exact(4);
        let (a, b) = (thread(), thread());
        // SAFETY: leaked threads, one timer each.
        unsafe {
            assert!(arm(CPU, u64::MAX, a) && arm(CPU, u64::MAX - 1, b));
            cancel(a.as_ref());
            cancel(a.as_ref());
            assert_eq!(HEAPS[CPU].lock().timers.len(), 1);
            assert_eq!(place_of(b), place(CPU, 0));
            cancel(b.as_ref());
        }
        assert!(HEAPS[CPU].lock().timers.is_empty());
        assert!(!has_expired(CPU));
        assert_eq!(fire_expired(CPU), 0);
    }
}
