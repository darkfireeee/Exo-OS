//! What happens when user memory runs out: the program that holds the most memory dies, not the
//! one that asks for the last page.
//!
//! The page fault handler calls [`relieve`]. While the victim dies, the program that asked runs
//! its instruction again: it goes on as soon as there is a free page.

use super::core::pcb::{limits, ProcessControlBlock, ProcessState};
use super::core::pid::{Pid, TID_ALLOCATOR};
use super::core::registry::PROCESS_REGISTRY;
use super::signal::default::Signal;
use super::signal::delivery::send_signal_to_pid;
use crate::memory::physical::stats;
use crate::memory::virt::address_space::fork_impl;
use crate::memory::virt::UserAddressSpace;
use crate::rust_core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::security::ipc_policy::{service_class_of, ServiceClass};
use spin::Mutex;

/// A victim that still holds its memory after that is left aside for another one.
const GIVE_UP_NS: u64 = 2_000_000_000;

/// How many tasks give a whole memory back, piece by piece, and when the last piece came.
static GIVING_BACK: AtomicU32 = AtomicU32::new(0);
static LAST_PIECE_NS: AtomicU64 = AtomicU64::new(0);

/// Runs `work`, that frees the memory of a whole program. It calls what it is given between two pieces: the others go on
/// meanwhile, and nobody is killed for the memory that is about to come. The caller has no lock.
pub fn give_back(work: impl FnOnce(&dyn Fn())) {
    let note = || LAST_PIECE_NS.store(crate::scheduler::timer::clock::monotonic_ns(), Ordering::Relaxed);
    note();
    GIVING_BACK.fetch_add(1, Ordering::AcqRel);
    work(&|| {
        note();
        crate::scheduler::core::switch::make_room(0);
    });
    GIVING_BACK.fetch_sub(1, Ordering::AcqRel);
}

/// `now`: monotonic. One that has not given anything for long may be stuck.
fn is_memory_coming(now: u64) -> bool {
    GIVING_BACK.load(Ordering::Acquire) != 0 && now.saturating_sub(LAST_PIECE_NS.load(Ordering::Relaxed)) < GIVE_UP_NS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relief {
    /// A program is dying: run the instruction again.
    Retry,
    /// The caller is the one that has to die.
    KillCaller,
}

static VICTIM: Mutex<Option<(Pid, u64)>> = Mutex::new(None);

/// Pages that only the kernel may take, 1/64 of the memory (from 8 to 64 MiB). Without them, a
/// program could make the kernel fail in the middle of anything.
pub fn kernel_reserve_pages() -> usize {
    (stats::total_pages() / 64).clamp(2048, 16384)
}

/// True if a user program may take one more page.
#[inline]
pub fn user_page_available() -> bool {
    stats::free_pages() > kernel_reserve_pages()
}

/// True if a call may take `pages` pages at once: to be asked before anything is done. The tests of this computer
/// have no memory of their own to count.
pub fn has_room_for(pages: u64) -> bool {
    cfg!(test) || pages == 0 || (stats::free_pages().saturating_sub(kernel_reserve_pages()) as u64) >= pages
}

/// Asks for a page to finish a system call. The call cannot wait for a victim to die: it may take
/// half of the reserve, and memory is freed behind it.
pub fn page_for_system_call() -> bool {
    if user_page_available() {
        return true;
    }
    let caller = crate::scheduler::core::switch::current_thread_raw();
    if caller.is_null() {
        return true;
    }
    // SAFETY: the thread that runs on this CPU.
    let caller = Pid(unsafe { (*caller).pid.0 });
    if relieve(caller) == Relief::KillCaller {
        // It ends on the way back to user mode, whatever this call answers.
        let _ = send_signal_to_pid(caller, Signal::SIGKILL);
    }
    stats::free_pages() > kernel_reserve_pages() / 2
}

/// True if `parent` may create a process or a thread. Programs leave some room, so that a dead
/// service can always be started again. When there are many threads, they stop well before the
/// memory is full: against thousands of small processes, killing the biggest one is useless.
///
/// A user who already has many of them stops first, and leaves the rest to those who have few.
pub fn may_create_thread(parent: &ProcessControlBlock) -> bool {
    const FOR_SERVICES: u32 = 128;
    const FOR_THE_OTHERS: u32 = 512;
    if service_class_of(parent.pid) != ServiceClass::Unknown {
        return true;
    }
    let user = parent.get_creds().uid;
    // `RLIMIT_NPROC`: what the program has allowed itself, and with it all that its user runs.
    let own_limit = u32::try_from(parent.limit_of(limits::RLIMIT_NPROC)).ok();
    if own_limit.is_some_and(|limit| threads_of_user(user, limit) >= limit) {
        return false;
    }
    // Usually nobody has many: nothing to count.
    let has_many = TID_ALLOCATOR.current_count() >= MANY && threads_of_user(user, MANY) >= MANY;
    if has_many {
        TID_ALLOCATOR.has_room(FOR_SERVICES + FOR_THE_OTHERS) && stats::free_pages() > stats::total_pages() / 4
    } else {
        TID_ALLOCATOR.has_room(FOR_SERVICES) && user_page_available()
    }
}

/// From there on, a user has many threads.
const MANY: u32 = 256;

/// Threads of the programs of a user: it stops counting at `most`. Services count for nobody.
fn threads_of_user(uid: u32, most: u32) -> u32 {
    let mut count = 0;
    PROCESS_REGISTRY.find(|pcb| {
        if pcb.get_creds().uid == uid && service_class_of(pcb.pid) == ServiceClass::Unknown {
            count += pcb.thread_count.load(Ordering::Relaxed).max(1);
        }
        (count >= most).then_some(())
    });
    count
}

pub fn relieve(caller: Pid) -> Relief {
    let now = crate::scheduler::timer::clock::monotonic_ns();
    if is_memory_coming(now) {
        return Relief::Retry;
    }
    let mut victim = VICTIM.lock();
    let mut stuck = None;
    if let Some((pid, since)) = *victim {
        if holds_memory(pid) {
            if now.saturating_sub(since) < GIVE_UP_NS {
                return if pid == caller { Relief::KillCaller } else { Relief::Retry };
            }
            stuck = Some(pid);
        }
    }

    let mut best = Best::default();
    PROCESS_REGISTRY.for_each(|pcb| {
        if pcb.pid.0 > 1 && Some(pcb.pid) != stuck {
            if let Some(pages) = pages_held(pcb.pid) {
                best.see(pcb.pid, pages, service_class_of(pcb.pid) != ServiceClass::Unknown);
            }
        }
    });
    let Some(chosen) = best.pid else {
        return Relief::KillCaller;
    };
    *victim = Some((chosen, now));
    drop(victim);
    report(chosen, best.pages);
    if chosen == caller || send_signal_to_pid(chosen, Signal::SIGKILL).is_err() {
        return Relief::KillCaller;
    }
    Relief::Retry
}

/// The best victim seen so far.
#[derive(Default)]
struct Best {
    pid: Option<Pid>,
    pages: u64,
    weight: u64,
}

impl Best {
    fn see(&mut self, pid: Pid, pages: u64, is_service: bool) {
        // A service is restarted, but every program loses it for a while: it has to hold eight
        // times more than a program to be chosen.
        let weight = if is_service { pages / 8 } else { pages };
        if weight > self.weight {
            *self = Self { pid: Some(pid), pages, weight };
        }
    }
}

/// The address space of a process that is not dead yet.
fn space_of(pcb: &ProcessControlBlock) -> Option<&UserAddressSpace> {
    let space = pcb.address_space.load(Ordering::Acquire) as *const UserAddressSpace;
    if space.is_null() || matches!(pcb.state(), ProcessState::Zombie | ProcessState::Dead) {
        return None;
    }
    // SAFETY: published by `exec` or `fork`, and freed after the process has become a zombie or
    // under `as_lock`, which the callers hold.
    Some(unsafe { &*space })
}

fn holds_memory(pid: Pid) -> bool {
    PROCESS_REGISTRY.find_by_pid(pid).is_some_and(|pcb| {
        let _lock = pcb.as_lock.try_lock();
        space_of(pcb).is_some()
    })
}

/// Pages that the death of the process would free. `None` if it is dead, or if its tables are
/// being changed: by the caller, or for a moment by another CPU.
fn pages_held(pid: Pid) -> Option<u64> {
    let pcb = PROCESS_REGISTRY.find_by_pid(pid)?;
    let _lock = pcb.as_lock.try_lock()?;
    let space = space_of(pcb)?;
    let _tables = space.try_lock_pt()?;
    // SAFETY: the tables stay as they are, thanks to the two locks.
    Some(unsafe { fork_impl::count_own_pages(space.pml4_phys()) } + space.shared_pages())
}

fn report(pid: Pid, pages: u64) {
    use crate::arch::x86_64::terminal::debug_write;
    let number = |mut value: u64| {
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        debug_write(&digits[at..]);
    };
    debug_write(b"\nmemory: none left, killing pid ");
    number(pid.0.into());
    debug_write(b" which holds ");
    number(pages / 256);
    debug_write(b" MiB\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn victim(processes: &[(u32, u64, bool)]) -> Option<u32> {
        let mut best = Best::default();
        for &(pid, pages, service) in processes {
            best.see(Pid(pid), pages, service);
        }
        best.pid.map(|pid| pid.0)
    }

    #[test]
    fn the_biggest_program_dies_before_any_service() {
        assert_eq!(victim(&[(5, 900, true), (40, 200, false), (41, 300, false), (42, 1, false)]), Some(41));
        // Hidden behind many small ones.
        let mut many: alloc::vec::Vec<_> = (100..2000).map(|pid| (pid, 2, false)).collect();
        many.push((2000, 3, false));
        assert_eq!(victim(&many), Some(2000));
    }

    /// While a program gives its memory back, nobody dies for it. Unless nothing has come for long.
    #[test]
    fn memory_that_is_coming_is_waited_for() {
        assert!(!is_memory_coming(0));
        give_back(|pause| {
            pause();
            let last = LAST_PIECE_NS.load(Ordering::Relaxed);
            assert!(is_memory_coming(last) && is_memory_coming(last + GIVE_UP_NS - 1));
            assert!(!is_memory_coming(last + GIVE_UP_NS));
        });
        assert!(!is_memory_coming(LAST_PIECE_NS.load(Ordering::Relaxed)));
    }

    #[test]
    fn a_service_that_leaks_does_not_kill_everyone_else() {
        assert_eq!(victim(&[(5, 100_000, true), (40, 200, false)]), Some(5));
        assert_eq!(victim(&[(5, 7, true), (6, 0, false)]), None);
        assert_eq!(victim(&[]), None);
    }
}
