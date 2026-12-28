//! Unit tests of the queues.

use crate::scheduler::policies::cfs::CFS_WAKEUP_PREEMPT_NS;
use super::super::task::{CpuId, SchedPolicy, TaskState, ThreadControlBlock};
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use super::access::max_threads;
use super::fair::{CFS_TARGET_LATENCY_MS, NEW_THREAD_DEBIT_NS};
use super::queue::PerCpuRunQueue;
use super::super::task::test_thread;
use alloc::boxed::Box;

/// Every thread that may exist finds its place, whatever its policy, and comes out once.
#[test]
fn no_thread_is_lost_when_all_of_them_are_ready() {
    for policy in [SchedPolicy::Normal, SchedPolicy::RoundRobin] {
        let mut queue = PerCpuRunQueue::new(CpuId(0));
        let threads: Vec<_> = (0..max_threads())
            .map(|i| {
                let mut thread = Box::new(test_thread());
                thread.policy = policy;
                if policy == SchedPolicy::RoundRobin {
                    thread.priority = super::super::task::Priority(i as u8 % 100);
                }
                thread.vruntime.store((i as u64 * 7919) % 1000, Ordering::Relaxed);
                thread.set_state(TaskState::Runnable);
                NonNull::from(Box::leak(thread))
            })
            .collect();
        for &thread in &threads {
            assert!(queue.enqueue(thread));
            assert!(!queue.enqueue(thread), "queued twice");
        }
        assert_eq!(queue.nr_running_usize(), threads.len());
        assert!(threads.iter().step_by(97).all(|&thread| queue.has(thread)));
        assert!(queue.remove(threads[500]) && !queue.remove(threads[500]));
        assert!(!queue.has(threads[500]) && queue.has(threads[501]));
        // SAFETY: leaked above.
        let queued = |t: &NonNull<ThreadControlBlock>| unsafe { t.as_ref() }.is_queued();
        for _ in 1..threads.len() {
            assert!(!queued(&match policy {
                SchedPolicy::Normal => queue.cfs.dequeue_min().unwrap(),
                _ => queue.dequeue_highest_rt().unwrap(),
            }));
        }
        assert!(queue.cfs.tasks.is_empty() && queue.rt.count == 0);
        assert!(!threads.iter().any(queued));
    }
}

const MS: u64 = 1_000_000;

fn thread_that_has_run(ns: u64) -> &'static ThreadControlBlock {
    let thread = Box::leak(Box::new(test_thread()));
    thread.vruntime.store(ns, Ordering::Relaxed);
    thread.set_state(TaskState::Runnable);
    thread
}

fn time_of(thread: &ThreadControlBlock) -> u64 {
    thread.vruntime.load(Ordering::Relaxed)
}

/// Each processor counts the time from its own start: what a program has used on one says nothing
/// on another.
#[test]
fn a_child_of_an_old_program_does_not_wait_for_the_others_to_get_as_old() {
    let mut queue = PerCpuRunQueue::new(CpuId(1));
    let young = thread_that_has_run(5 * MS);
    let child = thread_that_has_run(3_600_000 * MS);
    assert!(queue.enqueue(young.into()) && queue.enqueue_new(child.into(), None));
    assert_eq!(queue.cfs.dequeue_min(), Some(young.into()));
    assert!(time_of(child) <= 5 * MS + 2 * NEW_THREAD_DEBIT_NS, "{}", time_of(child));
    // On the processor of its parent, it starts after it.
    let parent = thread_that_has_run(9 * MS);
    let child = thread_that_has_run(0);
    assert!(queue.enqueue_new(child.into(), Some(parent)));
    assert!(time_of(child) > time_of(parent));
}

/// Its record says in which queue a thread waits, before its first turn too: this is where it is looked for, and the clock of
/// this processor is the one that its turn is counted from if it goes to another one.
#[test]
fn a_thread_that_waits_knows_where() {
    use super::super::task::Priority;
    for (policy, priority) in [(SchedPolicy::Normal, Priority::NORMAL_DEFAULT), (SchedPolicy::RoundRobin, Priority(9))] {
        let mut queue = PerCpuRunQueue::new(CpuId(3));
        let [new, other] = [(); 2].map(|()| {
            let mut thread = Box::new(test_thread());
            (thread.policy, thread.priority) = (policy, priority);
            thread.set_state(TaskState::Runnable);
            &*Box::leak(thread)
        });
        assert_eq!(new.current_cpu(), CpuId(0));
        assert!(queue.enqueue_new(new.into(), None) && queue.enqueue(other.into()));
        assert_eq!((new.current_cpu(), other.current_cpu()), (CpuId(3), CpuId(3)), "{policy:?}");
    }
}

#[test]
fn a_new_program_shares_with_one_that_has_been_alone_for_long() {
    let mut queue = PerCpuRunQueue::new(CpuId(1));
    let old = thread_that_has_run(MS);
    assert!(queue.enqueue(old.into()));
    assert_eq!(queue.cfs.dequeue_min(), Some(old.into()));
    old.vruntime.store(3_600_000 * MS, Ordering::Relaxed);
    queue.follow_running(old);
    for new in [thread_that_has_run(0), thread_that_has_run(MS)] {
        assert!(queue.enqueue(new.into()));
        assert!(time_of(old) - time_of(new) <= CFS_TARGET_LATENCY_MS * MS, "{}", time_of(new));
    }
    // The clock never goes back, and never passes somebody who waits.
    queue.follow_running(thread_that_has_run(MS));
    queue.follow_running(thread_that_has_run(9_000_000 * MS));
    let last = thread_that_has_run(0);
    assert!(queue.enqueue(last.into()));
    assert!(time_of(last).abs_diff(time_of(old)) <= CFS_TARGET_LATENCY_MS * MS);
}

#[test]
fn one_that_wakes_runs_next_unless_it_has_had_more() {
    let mut queue = PerCpuRunQueue::new(CpuId(1));
    let endless = [thread_that_has_run(10 * MS), thread_that_has_run(11 * MS)];
    assert!(endless.iter().all(|&thread| queue.enqueue(thread.into())));
    // It has just been answered, and has had a little more than the others.
    let answered = thread_that_has_run(10 * MS + CFS_WAKEUP_PREEMPT_NS);
    assert!(queue.enqueue_woken(answered.into()));
    assert_eq!(queue.cfs.dequeue_min(), Some(answered.into()));
    // The clock is still that of those who wait.
    assert_eq!(queue.cfs.min_vruntime.load(Ordering::Relaxed), 10 * MS);
    // It does this again and again: no more than a millisecond ahead.
    answered.advance_vruntime(1, answered.priority.cfs_weight());
    assert!(queue.enqueue_woken(answered.into()));
    for next in [endless[0], endless[1], answered] {
        assert_eq!(queue.cfs.dequeue_min(), Some(next.into()));
    }
    // Two of them at once: the one that does little is not kept behind the one that never stops.
    let (greedy, quiet) = (thread_that_has_run(11 * MS), thread_that_has_run(10 * MS + 5));
    for order in [[quiet, greedy], [greedy, quiet]] {
        assert!(queue.enqueue(endless[0].into()) && order.iter().all(|&thread| queue.enqueue_woken(thread.into())));
        assert_eq!(queue.cfs.dequeue_min(), Some(quiet.into()));
        for next in [endless[0], greedy] {
            assert_eq!(queue.cfs.dequeue_min(), Some(next.into()));
        }
    }
    // One that leaves the queue is not looked for any more.
    let gone = thread_that_has_run(0);
    assert!(queue.enqueue(endless[0].into()) && queue.enqueue_woken(gone.into()) && queue.remove(gone.into()));
    assert_eq!((queue.cfs.woken, queue.cfs.dequeue_min()), (None, Some(endless[0].into())));
    assert_eq!(queue.cfs.dequeue_min(), None);
}

/// Whoever wakes first must not get more than the others: they would wait behind it for nothing.
#[test]
fn those_that_have_slept_all_get_the_same_advance() {
    let mut queue = PerCpuRunQueue::new(CpuId(1));
    let running = thread_that_has_run(3_600_000 * MS);
    queue.follow_running(running);
    let sleepers = [0; 5].map(thread_that_has_run);
    for sleeper in sleepers {
        assert!(queue.enqueue_woken(sleeper.into()));
    }
    assert!(sleepers.iter().all(|sleeper| time_of(sleeper) == time_of(sleepers[0])));
    assert_eq!(time_of(running) - time_of(sleepers[0]), CFS_TARGET_LATENCY_MS * MS / 2);
}

/// A program asks and is answered without end, another one only computes: both have the same time.
#[test]
fn waking_all_the_time_gives_no_more_time() {
    const QUESTION: u64 = 10_000;
    let mut queue = PerCpuRunQueue::new(CpuId(1));
    let (asks, computes) = (thread_that_has_run(0), thread_that_has_run(0));
    assert!(queue.enqueue(asks.into()) && queue.enqueue(computes.into()));
    let (mut asked, mut computed) = (0, 0);
    while asked + computed < 1000 * MS {
        if queue.cfs.dequeue_min() == Some(computes.into()) {
            computes.advance_vruntime(MS, computes.priority.cfs_weight());
            computed += MS;
            assert!(queue.enqueue(computes.into()));
        } else {
            asks.advance_vruntime(QUESTION, asks.priority.cfs_weight());
            asked += QUESTION;
            assert!(queue.enqueue_woken(asks.into()));
        }
    }
    assert!(computed.abs_diff(asked) < 10 * MS, "{computed} ns against {asked}");
}

#[test]
fn only_a_program_that_waits_and_may_move_is_taken() {
    let mut queue = PerCpuRunQueue::new(CpuId(1));
    let programs = [1, 2, 3, 4].map(|ms| thread_that_has_run(ms * MS));
    for (thread, cpus) in programs.iter().zip([0b1111, 0b1111, 0b0010, 0b1111u64]) {
        thread.cpu_affinity.store(cpus, Ordering::Relaxed);
        assert!(queue.enqueue((*thread).into()));
    }
    // As it falls asleep, and is woken before it has left.
    queue.current = Some(programs[3].into());
    assert_eq!(queue.take_for(CpuId(2)), Some(programs[1].into()));
    assert_eq!(queue.take_for(CpuId(2)), Some(programs[0].into()));
    assert_eq!((queue.take_for(CpuId(2)), queue.nr_running_usize()), (None, 2));
    assert!(!programs[1].is_queued() && programs[2].is_queued());
}

fn give(thread: &ThreadControlBlock, policy: SchedPolicy) {
    // SAFETY: a thread of the test, that nobody else uses.
    unsafe { (*core::ptr::from_ref(thread).cast_mut()).policy = policy };
}

/// `SCHED_IDLE` is for what nobody waits for: it comes last, but it comes. It was refused, and never ran again.
#[test]
fn a_thread_that_wants_what_is_left_still_has_its_turn() {
    let mut queue = PerCpuRunQueue::new(CpuId(1));
    let last = thread_that_has_run(MS);
    give(last, SchedPolicy::Idle);
    assert!(queue.enqueue(last.into()));
    assert_eq!((queue.pick_next(), queue.nr_running_usize()), (Some(last.into()), 0));
    // Beside one that never stops, for two seconds.
    let busy = thread_that_has_run(MS);
    assert!(queue.enqueue_woken(last.into()) && queue.enqueue(busy.into()));
    let mut had = 0;
    for _ in 0..2000 {
        let Some(next) = queue.pick_next() else { panic!("nobody") };
        // SAFETY: leaked above.
        let next = unsafe { next.as_ref() };
        next.advance_vruntime(MS, next.weight());
        had += u64::from(core::ptr::eq(next, last));
        assert!(queue.enqueue(next.into()));
    }
    assert!((1..=20).contains(&had), "{had} ms of 2000");
    // It does not pass before the others when it wakes, however little it has had.
    assert!(queue.remove(last.into()) && queue.enqueue_woken(last.into()));
    assert_eq!(queue.cfs.woken, None);
}

/// The one of a processor is found by it, and is in no queue.
#[test]
fn the_idle_thread_never_waits_with_the_others() {
    let mut queue = PerCpuRunQueue::new(CpuId(1));
    let idle = thread_that_has_run(0);
    queue.set_idle_thread(idle.into());
    assert!(!queue.enqueue(idle.into()));
    assert_eq!((queue.nr_running_usize(), queue.pick_next()), (0, Some(idle.into())));
}
