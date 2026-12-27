//! # scheduler/smp/placement.rs — Which processor runs a program
//!
//! A new thread goes to the least busy processor, even beside others of its program. It changes when this helps, and
//! never while it runs:
//!
//! - as it wakes, if somebody else has its processor and another one does nothing ([`wake`]);
//! - as it waits, if a processor has nothing left to do, or two tasks fewer ([`take_from_the_busiest`]);
//! - if it may not stay where it is ([`obey_affinity`]).
//!
//! The servers start on the first processor, with the devices and the threads of the kernel: they
//! talk to each other all the time. A server that sleeps goes to the processor of the program that asks it
//! something ([`bring_here`]): this one sleeps until the answer, and its processor would do nothing. Waking another
//! one costs more than most answers.
//!
//! All of this happens under the lock of the kernel: a thread that does not run is completely put away, and nobody
//! else moves it.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};

use super::affinity::CpuSet;
use super::topology::nr_cpus;
use crate::arch::x86_64::smp::ready::is_ready;
use crate::scheduler::core::runqueue::run_queue;
use crate::scheduler::core::switch::{notify_cpu_reschedule, CURRENT_THREAD_PER_CPU};
use crate::scheduler::core::task::{CpuId, TaskState, ThreadControlBlock};

/// Processor of the servers, of the interrupts of devices and of the threads of the kernel.
pub const FIRST: CpuId = CpuId(0);

/// The processor chosen last: among equals, the next one is taken.
static LAST: AtomicU32 = AtomicU32::new(0);

/// Chooses the processor of a new process or thread, started by a thread that runs on `parent`. `allowed`: where it
/// may run.
///
/// # Safety
/// The run queues are ready, and the caller has the lock of the kernel.
pub unsafe fn for_new_thread(is_server: bool, parent: CpuId, allowed: &CpuSet) -> CpuId {
    let count = nr_cpus() as u32;
    if is_server || count <= 1 {
        return FIRST;
    }
    let chosen = least_busy(count, LAST.load(Ordering::Relaxed), parent.0, |cpu| {
        // SAFETY: `least_busy` only gives numbers below `count`.
        (is_ready(cpu) && allowed.contains(CpuId(cpu))).then(|| unsafe { tasks_ready(cpu) })
    });
    LAST.store(chosen, Ordering::Relaxed);
    CpuId(chosen)
}

/// Where the children and the threads of a program may run: where it may itself, except for those of the servers.
pub fn inherited(parent: &ThreadControlBlock, is_child_of_init: bool) -> CpuSet {
    if is_child_of_init { CpuSet::ALL } else { parent.cpu_affinity_mask() }
}

fn runs_somewhere(thread: NonNull<ThreadControlBlock>) -> bool {
    CURRENT_THREAD_PER_CPU.iter().take(nr_cpus()).any(|current| current.load(Ordering::Acquire) == thread.as_ptr() as usize)
}

fn is_ordinary(thread: &ThreadControlBlock) -> bool {
    !thread.is_kthread() && !thread.is_idle() && thread.policy.is_fair()
}

/// Gives another processor to a thread that is in no queue, and does not run.
///
/// # Safety
/// It is alive, both processors run tasks, no queue is locked, and the caller has the lock of the kernel.
unsafe fn give(thread: &ThreadControlBlock, to: CpuId) {
    let from = thread.current_cpu();
    if from != to {
        // SAFETY: contract of this function. Each queue is locked until the end of its line.
        let former_clock = unsafe { run_queue(from) }.clock();
        // SAFETY: as above.
        let clock = unsafe { run_queue(to) }.clock();
        thread.vruntime.store(on_another_clock(thread.vruntime.load(Ordering::Acquire), former_clock, clock), Ordering::Release);
        thread.assign_cpu(to);
    }
}

/// Chooses the processor of a thread that is about to be ready, and gives it to it.
///
/// # Safety
/// It is alive, no queue is locked, and the caller has the lock of the kernel.
pub unsafe fn wake(thread: NonNull<ThreadControlBlock>) {
    // SAFETY: contract of this function.
    let tcb = unsafe { thread.as_ref() };
    let count = nr_cpus() as u32;
    if count <= 1 || tcb.state() != TaskState::Sleeping || tcb.is_queued() || !is_ordinary(tcb) || runs_somewhere(thread) {
        return;
    }
    let former = tcb.current_cpu().0;
    let may_run = |cpu: u32| is_ready(cpu) && tcb.allowed_on(CpuId(cpu));
    // SAFETY: only asked for processors that are ready.
    let chosen = processor_to_wake_on(count, former, may_run, |cpu| unsafe { is_free(cpu) }, |cpu| unsafe { tasks_ready(cpu) });
    if chosen != former {
        // SAFETY: the thread sleeps, is in no queue and does not run; the new processor is ready.
        unsafe { give(tcb, CpuId(chosen)) };
    }
}

/// The one that it had, unless somebody else uses it and another one is free.
fn processor_to_wake_on(
    count: u32,
    former: u32,
    may_run: impl Fn(u32) -> bool,
    is_free: impl Fn(u32) -> bool,
    tasks: impl Fn(u32) -> usize,
) -> u32 {
    if may_run(former) && is_free(former) {
        return former;
    }
    // The first processor has the devices: last.
    let others = (1..count).map(|i| (former + i) % count).filter(|&cpu| cpu != FIRST.0).chain([FIRST.0]);
    let mut others = others.filter(|&cpu| cpu != former && may_run(cpu));
    let free = others.clone().find(|&cpu| is_free(cpu));
    let any = |others: &mut dyn Iterator<Item = u32>| others.min_by_key(|&cpu| tasks(cpu));
    free.or(Some(former).filter(|&cpu| may_run(cpu))).or_else(|| any(&mut others)).unwrap_or(former)
}

/// Nobody uses this processor, or only a server that is about to sleep.
///
/// # Safety
/// `cpu` is one of those that run tasks, and the caller has the lock of the kernel.
unsafe fn is_free(cpu: u32) -> bool {
    let current = CURRENT_THREAD_PER_CPU[cpu as usize].load(Ordering::Acquire) as *const ThreadControlBlock;
    // SAFETY: the current task of a processor is alive, and no processor changes it without the lock.
    let is_quiet = unsafe { current.as_ref() }.is_none_or(|current| current.is_idle() || current.is_server());
    // SAFETY: contract of this function.
    is_quiet && unsafe { run_queue(CpuId(cpu)) }.nr_running_usize() == 0
}

/// Takes a program that waits for another processor, if this one has at least `gap` tasks fewer. `true` if it has.
///
/// # Safety
/// The calling processor runs tasks and has the lock of the kernel, and no queue is locked.
pub unsafe fn take_from_the_busiest(gap: usize) -> bool {
    let (here, count) = (crate::arch::x86_64::smp::percpu::current_cpu_id(), nr_cpus() as u32);
    if count <= 1 || !is_ready(here) {
        return false;
    }
    // SAFETY: only processors that are ready are looked at.
    let mine = unsafe { tasks_ready(here) };
    let others = (1..count).map(|i| (here + i) % count).filter(|&cpu| is_ready(cpu));
    // SAFETY: as above. Ties go to the first one found, which is not the same for every processor.
    let busiest = others.map(|cpu| (unsafe { tasks_ready(cpu) }, core::cmp::Reverse(cpu))).max();
    let Some((tasks, core::cmp::Reverse(from))) = busiest.filter(|&(tasks, _)| tasks >= mine + gap) else {
        return false;
    };
    // The one that a server has just answered is not there for long.
    let current = CURRENT_THREAD_PER_CPU[from as usize].load(Ordering::Acquire) as *const ThreadControlBlock;
    // SAFETY: the current task of a processor is alive.
    if tasks < 2 || unsafe { current.as_ref() }.is_some_and(ThreadControlBlock::is_server) && tasks == 2 {
        return false;
    }
    // SAFETY: this processor is ready, and the queue is locked until the end of the line only.
    let taken = unsafe { run_queue(CpuId(from)) }.take_for(CpuId(here));
    let Some(thread) = taken else { return false };
    // SAFETY: it was waiting: it is alive, runs nowhere, and is in no queue any more.
    unsafe {
        give(thread.as_ref(), CpuId(here));
        run_queue(CpuId(here)).enqueue(thread)
    }
}

/// To be called once the processors where a thread may run have changed.
///
/// # Safety
/// It is alive, no queue is locked, and the caller has the lock of the kernel.
pub unsafe fn obey_affinity(thread: NonNull<ThreadControlBlock>) {
    // SAFETY: contract of this function.
    let tcb = unsafe { thread.as_ref() };
    let from = tcb.current_cpu();
    if tcb.allowed_on(from) {
        return;
    }
    if runs_somewhere(thread) {
        // It moves as it goes back to its program: see `leave_forbidden_processor`.
        tcb.request_preemption();
        // SAFETY: the processor runs tasks.
        unsafe { notify_cpu_reschedule(from.0 as usize) };
        return;
    }
    // SAFETY: the queue is locked until the end of the line only.
    if unsafe { run_queue(from) }.remove(thread) {
        let count = nr_cpus() as u32;
        let to = least_busy(count, from.0, from.0, |cpu| {
            // SAFETY: only processors that are ready.
            (is_ready(cpu) && tcb.allowed_on(CpuId(cpu))).then(|| unsafe { tasks_ready(cpu) })
        });
        // SAFETY: it is in no queue any more and does not run.
        unsafe {
            give(tcb, CpuId(to));
            run_queue(CpuId(to)).enqueue(thread);
            notify_cpu_reschedule(to as usize);
        }
    }
    // One that sleeps goes elsewhere as it wakes.
}

/// For the current thread, that goes back to its program: one that may not run here any more sleeps for an instant,
/// and wakes elsewhere.
pub fn leave_forbidden_processor(current: &ThreadControlBlock) {
    // On a busy computer, a short sleep may be over before it has started: the next one is longer.
    const INSTANTS_NS: [u64; 4] = [100_000, 1_000_000, 10_000_000, 50_000_000];
    for instant in INSTANTS_NS {
        if !is_ordinary(current) || current.allowed_on(current.current_cpu()) {
            return;
        }
        if !crate::scheduler::timer::sleep::sleep_ns(instant) {
            break;
        }
    }
    if is_ordinary(current) && !current.allowed_on(current.current_cpu()) {
        // A signal has come: it is dealt with first, and this is done on the next way back.
        current.request_preemption();
    }
}

/// Brings a server that sleeps to this processor, whose program is about to sleep until its answer. `false` if
/// somebody else waits for this processor, or if the server does not sleep.
///
/// # Safety
/// `thread` is alive and the only one of a server, no run queue is locked, and the caller has the lock of the
/// kernel: no processor is in the middle of a switch.
pub unsafe fn bring_here(thread: NonNull<ThreadControlBlock>) -> bool {
    let here = CpuId(crate::arch::x86_64::smp::percpu::current_cpu_id());
    // SAFETY: contract of this function.
    let tcb = unsafe { thread.as_ref() };
    if !tcb.is_server() {
        tcb.set_server();
        // It started beside the others, and may now go where it is needed.
        tcb.set_cpu_affinity_mask(CpuSet::ALL);
    }
    let can_move = tcb.state() == TaskState::Sleeping && !tcb.is_queued() && is_ordinary(tcb) && !runs_somewhere(thread);
    // SAFETY: this processor runs tasks, and the queue is locked until the end of the line only.
    if !can_move || !is_ready(here.0) || !tcb.allowed_on(here) || unsafe { run_queue(here) }.nr_running_usize() != 0 {
        return false;
    }
    // SAFETY: it sleeps, is in no queue and does not run.
    unsafe { give(tcb, here) };
    true
}

/// True if `woken` takes the processor from the thread that has it. A server finishes what it does, then sleeps:
/// everybody would wait for it, and the one that it has just answered may never stop. The tick still ends its turn.
pub fn takes_over(woken: &ThreadControlBlock, cpu: usize) -> bool {
    let current = CURRENT_THREAD_PER_CPU[cpu].load(Ordering::Acquire) as *const ThreadControlBlock;
    // SAFETY: the thread that has a processor is alive.
    let is_server_at_work = unsafe { current.as_ref() }.is_some_and(|current| current.is_server() && current.state() == TaskState::Running);
    !is_server_at_work || !woken.policy.is_fair()
}

/// The turn of a thread is the time that it has had, against the clock of its processor. Each processor has its own:
/// kept as it is on another one, it could mean hours of waiting, or hours alone.
fn on_another_clock(vruntime: u64, former_clock: u64, clock: u64) -> u64 {
    match vruntime.checked_sub(former_clock) {
        Some(ahead) => clock.saturating_add(ahead),
        None => clock.saturating_sub(former_clock - vruntime),
    }
}

/// Tasks that want this processor now, the running one included.
///
/// # Safety
/// `cpu` is one of those that run tasks, and the caller has the lock of the kernel.
unsafe fn tasks_ready(cpu: u32) -> usize {
    let current = CURRENT_THREAD_PER_CPU[cpu as usize].load(Ordering::Acquire) as *const ThreadControlBlock;
    // SAFETY: the current task of a processor is alive, and no processor changes it without the lock.
    let is_working = !current.is_null() && unsafe { !(*current).is_idle() };
    // SAFETY: contract of this function.
    unsafe { run_queue(CpuId(cpu)) }.nr_running_usize() + usize::from(is_working)
}

/// Among equals, the first processor comes after the others, and that of the parent comes last: the
/// parent goes on, and may be about to work with its child. `tasks` gives `None` for a processor
/// that runs no program.
fn least_busy(count: u32, last: u32, parent: u32, tasks: impl Fn(u32) -> Option<usize>) -> u32 {
    let others = count - 1;
    let candidates = (0..others).map(|i| 1 + (last + i) % others).filter(|&cpu| cpu != parent);
    let candidates = candidates.chain([FIRST.0, parent]);
    let busy = candidates.filter_map(|cpu| Some((cpu, tasks(cpu)?)));
    busy.min_by_key(|(_, tasks)| *tasks).map_or(FIRST.0, |(cpu, _)| cpu)
}

#[cfg(test)]
mod tests {
    use super::{least_busy, on_another_clock, processor_to_wake_on};

    #[test]
    fn a_thread_wakes_where_it_was_unless_it_would_wait() {
        let on = |former, allowed: [bool; 4], tasks: [usize; 4]| {
            let (allowed, tasks) = (|cpu: u32| allowed[cpu as usize], |cpu: u32| tasks[cpu as usize]);
            processor_to_wake_on(4, former, allowed, |cpu| tasks(cpu) == 0, tasks)
        };
        const ANY: [bool; 4] = [true; 4];
        assert_eq!(on(2, ANY, [0, 0, 0, 0]), 2);
        assert_eq!(on(2, ANY, [0, 0, 1, 0]), 3);
        assert_eq!(on(3, ANY, [0, 0, 1, 1]), 1);
        // The first one is only taken if there is no other, and nobody moves to wait elsewhere.
        assert_eq!(on(3, ANY, [0, 2, 1, 1]), 0);
        assert_eq!(on(3, ANY, [1, 1, 1, 9]), 3);
        // Where it may not run is never chosen, however free.
        assert_eq!(on(2, [true, false, true, false], [3, 0, 1, 0]), 2);
        assert_eq!(on(2, [true, true, false, false], [3, 2, 0, 0]), 1);
        assert_eq!(on(0, [false, false, false, true], [0, 0, 0, 5]), 3);
        // Nowhere: it stays, rather than being lost.
        assert_eq!(on(1, [false; 4], [0; 4]), 1);
    }

    #[test]
    fn a_thread_keeps_its_turn_on_another_clock() {
        const HOUR: u64 = 3_600_000_000_000;
        for (former, new) in [(0, 0), (HOUR, 5), (5, HOUR), (HOUR, 9 * HOUR)] {
            assert_eq!(on_another_clock(former, former, new), new);
            assert_eq!(on_another_clock(former + 700, former, new), new + 700);
        }
        // One that has slept is behind: never before zero, and the queue limits its advance.
        assert_eq!(on_another_clock(HOUR - 300, HOUR, 2 * HOUR), 2 * HOUR - 300);
        assert_eq!(on_another_clock(0, HOUR, 5), 0);
        assert_eq!(on_another_clock(u64::MAX, 0, 5), u64::MAX);
    }

    #[test]
    fn programs_are_spread() {
        let idle = |_| Some(0);
        let mut last = 0;
        let chosen: [u32; 7] = core::array::from_fn(|_| {
            last = least_busy(4, last, 0, idle);
            last
        });
        assert_eq!(chosen, [1, 2, 3, 1, 2, 3, 1]);
        assert_eq!(least_busy(2, 1, 0, idle), 1);
    }

    #[test]
    fn busy_processors_are_avoided() {
        assert_eq!(least_busy(4, 0, 0, |cpu| Some([0, 2, 1, 2][cpu as usize])), 0);
        assert_eq!(least_busy(4, 3, 0, |cpu| Some([1, 2, 1, 2][cpu as usize])), 2);
        assert_eq!(least_busy(4, 1, 0, |cpu| Some([5, 3, 3, 3][cpu as usize])), 2);
    }

    #[test]
    fn a_child_leaves_the_processor_of_its_parent() {
        assert_eq!(least_busy(4, 1, 2, |_| Some(1)), 3);
        assert_eq!(least_busy(2, 1, 1, |_| Some(1)), 0);
        // Unless all the others have more to do.
        assert_eq!(least_busy(4, 1, 2, |cpu| Some([3, 2, 1, 2][cpu as usize])), 2);
    }

    #[test]
    fn processors_that_are_not_ready_get_nothing() {
        assert_eq!(least_busy(4, 0, 0, |cpu| (cpu != 2).then_some([9, 1, 0, 0][cpu as usize])), 3);
        assert_eq!(least_busy(4, 0, 0, |cpu| (cpu == 0).then_some(50)), 0);
        assert_eq!(least_busy(4, 0, 0, |_| None), 0);
    }
}
