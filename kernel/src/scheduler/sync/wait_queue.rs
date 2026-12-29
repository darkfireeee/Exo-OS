//! Threads that wait in the kernel until something has happened.
//!
//! The place of each one is on its own kernel stack, and the thread takes it away itself, whatever has woken it: what it
//! waits for, a signal, or the order to end. So no table can be full, and nothing is left of a thread that is gone.

use super::held::HeldLock;
use super::spinlock::SpinLock;
use crate::scheduler::core::task::{CpuId, TaskState, ThreadControlBlock};
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::Ordering;

struct Place {
    queue: *const WaitQueue,
    thread: NonNull<ThreadControlBlock>,
    next: *mut Place,
    previous: *mut Place,
    is_in_line: bool,
}

struct Line {
    first: *mut Place,
    last: *mut Place,
}

// SAFETY: the places are only reached with the lock of the queue.
unsafe impl Send for Line {}

impl Line {
    /// # Safety
    /// `place` stays where it is until it has left the line.
    unsafe fn join(&mut self, place: *mut Place) {
        // SAFETY: contract of this function; those of the line are alive.
        unsafe {
            (*place).previous = self.last;
            (*place).is_in_line = true;
            match self.last.as_mut() {
                Some(last) => last.next = place,
                None => self.first = place,
            }
        }
        self.last = place;
    }

    /// # Safety
    /// `place` is alive, in this line or in none.
    unsafe fn leave(&mut self, place: *mut Place) {
        // SAFETY: contract of this function; those of the line are alive.
        unsafe {
            if !core::mem::take(&mut (*place).is_in_line) {
                return;
            }
            let (next, previous) = ((*place).next, (*place).previous);
            match previous.as_mut() {
                Some(previous) => previous.next = next,
                None => self.first = next,
            }
            match next.as_mut() {
                Some(next) => next.previous = previous,
                None => self.last = previous,
            }
        }
    }
}

pub struct WaitQueue(SpinLock<Line>);

/// # Safety
/// `place` is that of the current thread, that will not come back to `wait`.
unsafe fn leave_the_line(place: *const (), _entry: u64) -> bool {
    let place = place.cast::<Place>().cast_mut();
    // SAFETY: caller's contract. The queue is alive: this thread was waiting there.
    unsafe { (*(*place).queue).0.lock().leave(place) };
    false
}

impl WaitQueue {
    pub const fn new() -> Self {
        Self(SpinLock::new(Line { first: null_mut(), last: null_mut() }))
    }

    /// Wakes those that `is_told` chooses, in the order in which they came. How many there were.
    pub fn notify(&self, is_told: impl Fn(&ThreadControlBlock) -> bool) -> usize {
        let mut line = self.0.lock();
        let (mut place, mut woken) = (line.first, 0);
        // SAFETY: a thread cannot leave `wait` without this lock: those of the line, their places and their stacks are
        // alive. No run queue is locked here.
        while let Some(this) = unsafe { place.as_ref() } {
            let (here, thread) = (place, this.thread);
            place = this.next;
            // SAFETY: as above.
            unsafe {
                if is_told(thread.as_ref()) {
                    line.leave(here);
                    crate::scheduler::timer::sleep::wake_thread(thread);
                    woken += 1;
                }
            }
        }
        woken
    }

    pub fn notify_all(&self) -> usize {
        self.notify(|_| true)
    }

    /// Sleeps until `notify` or a signal, unless `is_over` already: it is asked once the thread can be woken, so what
    /// happens after the answer is not missed. `false` if a signal is there.
    ///
    /// # Safety
    /// `thread` is the calling thread, which may sleep: it has no lock that somebody else could need.
    pub unsafe fn wait(&self, thread: NonNull<ThreadControlBlock>, is_over: impl FnOnce() -> bool) -> bool {
        crate::scheduler::core::preempt::assert_preempt_enabled();
        let mut place = Place { queue: self, thread, next: null_mut(), previous: null_mut(), is_in_line: false };
        let place = &raw mut place;
        // If what this thread does is given up, its place goes with its stack.
        let _known = HeldLock::new(place.cast_const().cast(), leave_the_line);
        // SAFETY: the thread that calls is alive.
        let tcb = unsafe { &mut *thread.as_ptr() };
        let cpu = CpuId(tcb.cpu_id.load(Ordering::Relaxed) as u32);
        tcb.set_state(TaskState::Sleeping);
        // SAFETY: the place leaves the line before this function ends.
        unsafe { self.0.lock().join(place) };
        if is_over() || tcb.has_signal_pending() {
            // SAFETY: it runs here. Whoever has woken it meanwhile has put it in a run queue: this takes it out.
            unsafe { crate::scheduler::core::switch::finish_preblock_wake(cpu, tcb) };
        } else {
            // SAFETY: contract of this function.
            unsafe { crate::scheduler::core::switch::schedule_block(cpu, tcb) };
        }
        // SAFETY: still alive, in this line or in none.
        unsafe { self.0.lock().leave(place) };
        !tcb.has_signal_pending()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::core::task::test_thread;

    fn names(line: &Line) -> std::vec::Vec<u64> {
        let (mut names, mut place) = (std::vec::Vec::new(), line.first);
        // SAFETY: the places of the test are alive.
        while let Some(this) = unsafe { place.as_ref() } {
            // SAFETY: as above.
            names.push(unsafe { this.thread.as_ref() }.tid);
            place = this.next;
        }
        names
    }

    #[test]
    fn places_leave_from_anywhere_and_only_once() {
        let mut threads: std::vec::Vec<_> = (0..5).map(|_| std::boxed::Box::new(test_thread())).collect();
        threads.iter_mut().zip(1..).for_each(|(thread, tid)| thread.tid = tid);
        let mut places: std::vec::Vec<_> = threads
            .iter_mut()
            .map(|thread| Place { queue: core::ptr::null(), thread: NonNull::from(&mut **thread), next: null_mut(), previous: null_mut(), is_in_line: false })
            .collect();
        let places = places.as_mut_ptr();
        let mut line = Line { first: null_mut(), last: null_mut() };
        // SAFETY: the places outlive the line.
        unsafe {
            (0..5).for_each(|i| line.join(places.add(i)));
            assert_eq!(names(&line), [1, 2, 3, 4, 5]);
            for (i, left) in [(2, &[1u64, 2, 4, 5][..]), (2, &[1, 2, 4, 5]), (0, &[2, 4, 5]), (4, &[2, 4])] {
                line.leave(places.add(i));
                assert_eq!(names(&line), left);
            }
            (*places).next = null_mut();
            line.join(places);
            assert_eq!(names(&line), [2, 4, 1]);
            [1, 3, 0].into_iter().for_each(|i| line.leave(places.add(i)));
        }
        assert!(names(&line).is_empty() && line.last.is_null());
    }
}
