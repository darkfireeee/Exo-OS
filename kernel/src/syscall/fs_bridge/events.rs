//! Threads that wait for a pipe, a socket or a file, and those who tell them that something has happened.
//!
//! This is on the way of each byte that programs give each other: nobody goes through what the others wait for.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use super::FsBridgeError;
use crate::fs::exofs::core::BlobId;

/// Counts all that happens, whatever it is.
static IO_WAIT_GEN: AtomicU64 = AtomicU64::new(0);

/// Threads that wait, and what each one waits for. `None`: anything.
type Waiters = Vec<(u64, Option<BlobId>)>;

const LISTS: usize = 64;

/// One processor writes in it at a time.
#[repr(align(64))]
struct List(Mutex<Waiters>);

/// Those that wait for one thing, by a hash of it.
static WAITERS: [List; LISTS] = [const { List(Mutex::new(Vec::new())) }; LISTS];
/// Those that wait for anything (`epoll_wait`, `poll`, `select`).
static WAITERS_FOR_ALL: List = List(Mutex::new(Vec::new()));

fn list_of(wanted: Option<BlobId>) -> &'static Mutex<Waiters> {
    wanted.map_or(&WAITERS_FOR_ALL.0, |blob| &WAITERS[blob.spread() as usize % LISTS].0)
}

/// What has happened to each file, pipe or socket, for `EPOLLET`. Two of them may have the same place: a program is then
/// told once more than needed, what `epoll` allows. There is nothing to take and nothing to fill.
static EDGES: [AtomicU64; 1024] = [const { AtomicU64::new(0) }; 1024];

fn edge_of(blob: &BlobId) -> &'static AtomicU64 {
    &EDGES[(blob.spread() >> 16) as usize % EDGES.len()]
}

/// Changes each time that something happens to any pipe, socket or file.
#[inline]
pub fn io_wait_gen() -> u64 {
    IO_WAIT_GEN.load(Ordering::Acquire)
}

/// Changes each time that something happens to `blob`.
pub fn blob_edge_gen(blob: BlobId) -> u64 {
    edge_of(&blob).load(Ordering::Acquire)
}

/// Wakes the threads that wait for `blob_id`, or for anything (`epoll_wait`, `poll`, `select`). `None` wakes all.
pub fn notify_io_event(blob_id: Option<BlobId>) {
    if let Some(blob) = blob_id {
        edge_of(&blob).fetch_add(1, Ordering::AcqRel);
    }
    IO_WAIT_GEN.fetch_add(1, Ordering::AcqRel);
    wake(&WAITERS_FOR_ALL.0, blob_id);
    match blob_id {
        Some(_) => wake(list_of(blob_id), blob_id),
        None => WAITERS.iter().for_each(|list| wake(&list.0, None)),
    }
}

fn wake(list: &Mutex<Waiters>, blob_id: Option<BlobId>) {
    // A few at a time, to wake them without the lock and without memory.
    loop {
        let mut woken = [0u64; 16];
        let count = take_waiters(&mut list.lock(), blob_id, &mut woken);
        woken[..count].iter().for_each(|&tcb| crate::scheduler::timer::sleep::wake_sleeping_tcb(tcb));
        if count < woken.len() {
            return;
        }
    }
}

/// Moves to `woken` the threads that an event of `blob_id` concerns, and returns how many.
fn take_waiters(waiters: &mut Vec<(u64, Option<BlobId>)>, blob_id: Option<BlobId>, woken: &mut [u64]) -> usize {
    let (mut i, mut count) = (0, 0);
    while i < waiters.len() && count < woken.len() {
        let (tcb, wanted) = waiters[i];
        if blob_id.is_none() || wanted.is_none() || wanted == blob_id {
            waiters.swap_remove(i);
            woken[count] = tcb;
            count += 1;
        } else {
            i += 1;
        }
    }
    count
}

/// [`wait_for_io_event`] for a thread that only needs what [`notify_io_event`] says about `blob_id`. Without it, each
/// byte in a pipe would wake every program that waits for something.
pub fn wait_for_io_event_of(blob_id: BlobId, observed_gen: u64) -> Result<bool, FsBridgeError> {
    wait_for_event(Some(blob_id), observed_gen, None, 1_000_000_000)
}

/// Sleeps until `IO_WAIT_GEN` changes from `observed_gen`,
/// `deadline_ns` expires, or a signal interrupts the thread (`FsBridgeError::Interrupted`).
///
/// Returns `Ok(true)` if woken or before deadline, `Ok(false)` if `deadline_ns` has elapsed.
pub fn wait_for_io_event(
    observed_gen: u64,
    deadline_ns: Option<u64>,
    max_slice_ns: u64,
) -> Result<bool, FsBridgeError> {
    wait_for_event(None, observed_gen, deadline_ns, max_slice_ns)
}

/// [`wait_for_io_event`], only for what concerns `wanted` if there is one.
pub fn wait_for_event(
    wanted: Option<BlobId>,
    observed_gen: u64,
    deadline_ns: Option<u64>,
    max_slice_ns: u64,
) -> Result<bool, FsBridgeError> {
    crate::arch::x86_64::smp::kernel_lock::be_alone();
    if let Some(dl) = deadline_ns {
        if crate::scheduler::timer::clock::monotonic_ns() >= dl {
            return Ok(false);
        }
    }
    let tcb = crate::scheduler::core::switch::current_thread_raw() as u64;
    if tcb == 0 {
        let slice = match deadline_ns {
            Some(dl) => {
                let now = crate::scheduler::timer::clock::monotonic_ns();
                if now >= dl {
                    return Ok(false);
                }
                (dl - now).min(max_slice_ns.min(1_000_000))
            }
            None => max_slice_ns.min(1_000_000),
        };
        if !crate::scheduler::timer::sleep::sleep_ns(slice) {
            return Err(FsBridgeError::Interrupted);
        }
        return Ok(deadline_ns
            .map(|dl| crate::scheduler::timer::clock::monotonic_ns() < dl)
            .unwrap_or(true));
    }

    let list = list_of(wanted);
    {
        let mut waiters = list.lock();
        // Whoever tells something counts first, and looks for the threads after that.
        if IO_WAIT_GEN.load(Ordering::Acquire) != observed_gen {
            return Ok(true);
        }
        // Without memory, it looks again by itself after a while.
        if waiters.try_reserve(1).is_ok() {
            waiters.push((tcb, wanted));
        }
    }
    let leave = || {
        let mut waiters = list.lock();
        if let Some(place) = waiters.iter().position(|&(waiter, _)| waiter == tcb) {
            waiters.swap_remove(place);
        }
    };

    let slice = match deadline_ns {
        Some(dl) => {
            let now = crate::scheduler::timer::clock::monotonic_ns();
            if now >= dl {
                leave();
                return Ok(false);
            }
            (dl - now).min(max_slice_ns)
        }
        None => max_slice_ns,
    };

    let ok = crate::scheduler::timer::sleep::sleep_ns_if(slice, || {
        IO_WAIT_GEN.load(Ordering::Acquire) == observed_gen && !crate::scheduler::timer::sleep::is_interrupted()
    });

    leave();

    if !ok {
        return Err(FsBridgeError::Interrupted);
    }

    Ok(deadline_ns
        .map(|dl| crate::scheduler::timer::clock::monotonic_ns() < dl)
        .unwrap_or(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn an_event_wakes_those_it_concerns() {
        let (a, b) = (BlobId([1; 32]), BlobId([2; 32]));
        let all = || vec![(1, Some(a)), (2, None), (3, Some(b)), (4, Some(a)), (5, Some(b))];
        let woken_by = |event| {
            let (mut waiters, mut woken) = (all(), [0; 16]);
            let count = take_waiters(&mut waiters, event, &mut woken);
            let mut woken = woken[..count].to_vec();
            woken.sort();
            assert_eq!(waiters.len() + count, 5);
            assert!(waiters.iter().all(|(thread, _)| !woken.contains(thread)));
            woken
        };
        assert_eq!(woken_by(Some(a)), [1, 2, 4]);
        assert_eq!(woken_by(Some(b)), [2, 3, 5]);
        assert_eq!(woken_by(Some(BlobId([9; 32]))), [2]);
        assert_eq!(woken_by(None), [1, 2, 3, 4, 5]);
        // More threads than places: the others stay for the next turn.
        let (mut waiters, mut woken) = (all(), [0; 2]);
        assert_eq!(take_waiters(&mut waiters, None, &mut woken), 2);
        assert_eq!(waiters.len(), 3);
    }

    /// Pipes and sockets have numbers that follow each other: they do not all wait in the same list.
    #[test]
    fn those_that_wait_are_spread() {
        use crate::syscall::fs_bridge::{next_pseudo_blob, PSEUDO_PIPE_TAG, PSEUDO_SOCKET_TAG};
        for tag in [PSEUDO_PIPE_TAG, PSEUDO_SOCKET_TAG] {
            let mut lists = [0; LISTS];
            for _ in 0..64 * LISTS {
                lists[next_pseudo_blob(tag).spread() as usize % LISTS] += 1;
            }
            assert!(lists.iter().all(|&count| (16..200).contains(&count)), "{lists:?}");
        }
    }

    #[test]
    fn an_edge_is_seen_once_for_each_event() {
        let blob = BlobId(*blake3::hash(b"edge").as_bytes());
        let before = (blob_edge_gen(blob), io_wait_gen());
        notify_io_event(Some(blob));
        assert!(blob_edge_gen(blob) > before.0 && io_wait_gen() > before.1);
    }
}
