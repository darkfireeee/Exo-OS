//! # scheduler/smp/placement.rs — Which processor runs a program
//!
//! All the threads of a process run on one processor, chosen when the process starts, until it ends.
//! Two programs do run at the same time, but never two threads of the same one. So nothing of
//! what a process owns alone (address space, open files, threads) is used by two processors at
//! once, not even between two instructions of a program, where the lock of the kernel
//! (`kernel_lock.rs`) does not protect anything.
//!
//! The servers stay on the first processor, with the devices and the threads of the kernel: they
//! talk to each other all the time. Programs go to the least busy of the others.

use core::sync::atomic::{AtomicU32, Ordering};

use super::topology::nr_cpus;
use crate::arch::x86_64::smp::ready::is_ready;
use crate::scheduler::core::runqueue::run_queue;
use crate::scheduler::core::switch::CURRENT_THREAD_PER_CPU;
use crate::scheduler::core::task::{CpuId, ThreadControlBlock};

/// Processor of the servers, of the interrupts of devices and of the threads of the kernel.
pub const FIRST: CpuId = CpuId(0);

/// The processor chosen last: among equals, the next one is taken.
static LAST: AtomicU32 = AtomicU32::new(0);

/// Chooses the processor of a new process.
///
/// # Safety
/// The run queues are ready, and the caller has the lock of the kernel.
pub unsafe fn for_new_process(is_server: bool) -> CpuId {
    let count = nr_cpus() as u32;
    if is_server || count <= 1 {
        return FIRST;
    }
    let chosen = least_busy(count, LAST.load(Ordering::Relaxed), |cpu| {
        // SAFETY: `least_busy` only gives numbers below `count`.
        is_ready(cpu).then(|| unsafe { tasks_ready(cpu) })
    });
    LAST.store(chosen, Ordering::Relaxed);
    CpuId(chosen)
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

/// The first processor is chosen only if it is less busy than all the others. `tasks` gives `None`
/// for a processor that runs no program.
fn least_busy(count: u32, last: u32, tasks: impl Fn(u32) -> Option<usize>) -> u32 {
    let others = count - 1;
    let candidates = (0..others).map(|i| 1 + (last + i) % others).chain([FIRST.0]);
    let busy = candidates.filter_map(|cpu| Some((cpu, tasks(cpu)?)));
    busy.min_by_key(|(_, tasks)| *tasks).map_or(FIRST.0, |(cpu, _)| cpu)
}

#[cfg(test)]
mod tests {
    use super::least_busy;

    #[test]
    fn programs_are_spread() {
        let idle = |_| Some(0);
        let mut last = 0;
        let chosen: [u32; 7] = core::array::from_fn(|_| {
            last = least_busy(4, last, idle);
            last
        });
        assert_eq!(chosen, [1, 2, 3, 1, 2, 3, 1]);
        assert_eq!(least_busy(2, 1, idle), 1);
    }

    #[test]
    fn busy_processors_are_avoided() {
        assert_eq!(least_busy(4, 0, |cpu| Some([0, 2, 1, 2][cpu as usize])), 0);
        assert_eq!(least_busy(4, 3, |cpu| Some([1, 2, 1, 2][cpu as usize])), 2);
        assert_eq!(least_busy(4, 1, |cpu| Some([5, 3, 3, 3][cpu as usize])), 2);
    }

    #[test]
    fn processors_that_are_not_ready_get_nothing() {
        assert_eq!(least_busy(4, 0, |cpu| (cpu != 2).then_some([9, 1, 0, 0][cpu as usize])), 3);
        assert_eq!(least_busy(4, 0, |cpu| (cpu == 0).then_some(50)), 0);
        assert_eq!(least_busy(4, 0, |_| None), 0);
    }
}
