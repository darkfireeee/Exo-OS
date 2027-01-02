//! Which locks each thread has.
//!
//! The kernel does not unwind. If the work of a thread has to be given up after a fault, nobody would ever give back the locks
//! that it had: each one is written down with what gives it back (`exophoenix/recovery.rs`). `gs:[0x58]` says where the list of
//! the current thread ends: this is a few instructions for each lock.
//!
//! A fault may come between any two instructions. So a lock is written down before it is taken, and what it holds once it is
//! taken is the address of this entry: whether a thread has it can always be told ([`want`]).
//!
//! The places that a thread has in the lines of those who wait are in the same list (`wait_queue.rs`).
//!
//! A thread that sleeps may have some of them ([`TaskLock`], the window of a server): the list follows it.
//!
//! [`TaskLock`]: crate::fs::exofs::syscall::task_lock

use crate::arch::x86_64::smp::percpu;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Gives back the lock at this address if it holds this entry. Says whether it did.
pub type GiveBack = unsafe fn(*const (), u64) -> bool;

/// For the locks that are one word: 0, or the entry of the one that has it.
///
/// # Safety
/// `lock` is an `AtomicU64`.
pub unsafe fn give_back_word(lock: *const (), entry: u64) -> bool {
    // SAFETY: caller's contract.
    unsafe { &*lock.cast::<AtomicU64>() }.compare_exchange(entry, 0, Ordering::Release, Ordering::Relaxed).is_ok()
}

/// Takes such a lock.
#[inline(always)]
pub fn take_word(word: &AtomicU64) {
    let lock = core::ptr::from_ref(word).cast();
    spin::take_word(lock, word, want(lock, give_back_word), None);
}

/// Gives it back.
#[inline(always)]
pub fn give_word(word: &AtomicU64) {
    word.store(0, Ordering::Release);
    no_longer(core::ptr::from_ref(word).cast());
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Entry {
    /// Null for a lock that was given back before those taken after it.
    lock: *const (),
    /// `None` for the entry before the first one.
    give_back: Option<GiveBack>,
}

impl Entry {
    const START: Self = Self { lock: core::ptr::null(), give_back: None };
}

/// Room for the locks of a thread. It has three or four at most.
#[repr(C, align(16))]
pub struct List(UnsafeCell<[Entry; ROOM]>);

const ROOM: usize = 64;

// SAFETY: only its thread uses it, or whoever makes it.
unsafe impl Sync for List {}
// SAFETY: as above.
unsafe impl Send for List {}

/// Off during early boot: some processors have no list yet.
#[link_section = ".data.settled"]
static TRACKING: AtomicBool = AtomicBool::new(false);

/// The lists are complete from now on. To be called once every processor has its area and a current thread.
pub fn enable_tracking() {
    TRACKING.store(true, Ordering::Release);
}

pub fn tracking_enabled() -> bool {
    TRACKING.load(Ordering::Acquire)
}

/// Makes an empty list there. Returns its start and its end.
///
/// # Safety
/// The place is for this list only, for as long as its thread lives.
pub unsafe fn new_list(at: *mut List) -> (u64, u64) {
    let first = at.cast::<Entry>();
    // SAFETY: caller's contract. Only the first one ends the list, but `mend` reads the others.
    unsafe {
        (0..ROOM).for_each(|i| first.add(i).write(Entry::START));
        (first as u64, first.add(1) as u64)
    }
}

/// For the threads that have no record of their own: the idle ones. They have a few locks at most.
#[repr(C, align(16))]
struct IdleList(UnsafeCell<[Entry; IDLE_ROOM]>);

const IDLE_ROOM: usize = 16;

// SAFETY: each processor only uses its own.
unsafe impl Sync for IdleList {}

static IDLE_LISTS: [IdleList; percpu::MAX_CPUS] = [const { IdleList(UnsafeCell::new([Entry::START; IDLE_ROOM])) }; percpu::MAX_CPUS];

/// The list of the idle thread of `cpu`, empty: its start and its end.
///
/// # Safety
/// Once for each processor, before it uses it.
pub unsafe fn idle_list(cpu: usize) -> (u64, u64) {
    let start = IDLE_LISTS[cpu].0.get() as u64;
    (start, start + ENTRY)
}

const ENTRY: u64 = core::mem::size_of::<Entry>() as u64;

/// Puts the end of the list of the current thread back into it, if it is anywhere else: what the processor or the thread
/// remembers of it was damaged, and no lock can be taken any more. `start`: where the list of this thread starts.
///
/// Each lock that is taken holds the address of its entry, so those that this thread has are found again, and given back.
/// Those of them that are no simple word stay as they are.
///
/// # Safety
/// The work of the current thread is given up. Its interrupts are off.
pub unsafe fn mend(start: u64, is_idle: bool) {
    // SAFETY: caller's contract.
    unsafe {
        if let Some(end) = mend_list(start, if is_idle { IDLE_ROOM } else { ROOM }, percpu::held_end()) {
            percpu::set_held_end(end);
        }
    }
}

/// Whether what this processor remembers of the end of the list that starts at `start` is damaged. No lock can be taken then, not
/// even to find out what has happened.
pub fn has_lost_its_end(start: u64, is_idle: bool) -> bool {
    tracking_enabled() && !is_an_end(start, if is_idle { IDLE_ROOM } else { ROOM }, percpu::held_end())
}

/// Whether a list of `room` entries that starts there may end at `end`.
fn is_an_end(start: u64, room: usize, end: u64) -> bool {
    let from_first = end.wrapping_sub(start.wrapping_add(ENTRY));
    from_first < room as u64 * ENTRY && from_first.is_multiple_of(ENTRY)
}

/// The new end of a list of `room` entries, if `end` is not in it.
///
/// # Safety
/// The list starts at `start`, and nobody else uses it.
unsafe fn mend_list(start: u64, room: usize, end: u64) -> Option<u64> {
    let first = start + ENTRY;
    if is_an_end(start, room, end) {
        return None;
    }
    const WORDS: [GiveBack; 5] = [give_back_word, super::spinlock::give_back, spin::GIVE_BACKS[0], spin::GIVE_BACKS[1], spin::GIVE_BACKS[2]];
    for i in 1..room as u64 {
        // SAFETY: caller's contract: inside of the list. A lock is never given back to the memory while somebody may look at
        // it, and an entry that is no longer used gives nothing back: its lock holds something else.
        unsafe {
            let at = start + i * ENTRY;
            let Entry { lock, give_back: Some(give_back) } = (at as *const Entry).read() else { break };
            if !lock.is_null() && WORDS.iter().any(|&word| core::ptr::fn_addr_eq(word, give_back)) {
                give_back(lock, at);
            }
        }
    }
    Some(first)
}

/// What a lock that is taken at the start of the machine holds, before there are lists. Far from 0: one bit that changes must not take
/// for ever a lock that nobody has.
const NO_LIST: u64 = 0x5AC3_96A5_C35A_6996;

/// Writes down a lock that this thread is about to take. Returns what the lock has to hold once it is taken, never 0.
#[inline(always)]
pub fn want(lock: *const (), give_back: GiveBack) -> u64 {
    let end = percpu::held_end();
    if end == 0 {
        return NO_LIST;
    }
    // SAFETY: the list of this thread, that an interrupt leaves as it was.
    unsafe { percpu::set_held_end(push(end, lock, give_back)) };
    end
}

/// Strikes out a lock that this thread has just given back, or has not got.
#[inline(always)]
pub fn no_longer(lock: *const ()) {
    let end = percpu::held_end();
    if end != 0 {
        // SAFETY: as above.
        unsafe { percpu::set_held_end(strike(end, lock)) };
    }
}

/// # Safety
/// `end` is that of a list with room for one more, that nobody else uses.
#[inline(always)]
unsafe fn push(end: u64, lock: *const (), give_back: GiveBack) -> u64 {
    // SAFETY: caller's contract.
    unsafe {
        let entry = end as *mut Entry;
        entry.write_volatile(Entry { lock, give_back: Some(give_back) });
        entry.add(1) as u64
    }
}

/// # Safety
/// `end` is that of a list that nobody else uses.
#[inline(always)]
unsafe fn strike(end: u64, lock: *const ()) -> u64 {
    // SAFETY: caller's contract. There is always an entry before the end: the first one is no lock.
    unsafe {
        let last = (end as *mut Entry).sub(1);
        if (*last).lock == lock { last as u64 } else { strike_older(last, lock) }
    }
}

/// Locks are not always given back in the order in which they were taken, and those of the start of the machine are not
/// written down.
///
/// # Safety
/// `last` is the last entry of a list that nobody else uses.
#[cold]
unsafe fn strike_older(last: *mut Entry, lock: *const ()) -> u64 {
    // SAFETY: caller's contract, and the entry without `give_back` ends the search.
    unsafe {
        let mut entry = last;
        while (*entry).give_back.is_some() && (*entry).lock != lock {
            entry = entry.sub(1);
        }
        if (*entry).give_back.is_some() {
            (*entry).lock = core::ptr::null();
        }
        let mut last = last;
        while (*last).give_back.is_some() && (*last).lock.is_null() {
            last = last.sub(1);
        }
        last.add(1) as u64
    }
}

/// Whether the one that has written `entry` in a lock still says that it has this one. If not, a fault has come in between, or
/// has changed the lock itself, and nobody will ever give it back. Only for one that has waited for long, while `entry` did
/// not move: a lock is written down before it is taken, and struck out after it was given back.
#[cold]
pub fn is_held(lock: *const (), entry: u64) -> bool {
    entry == NO_LIST || is_an_entry(entry) && {
        // SAFETY: there is memory there, and any value is an address.
        unsafe { (&raw const (*(entry as *const Entry)).lock).read_volatile() == lock }
    }
}

/// Whether this can be the address of an entry: anything may be in a damaged lock.
fn is_an_entry(entry: u64) -> bool {
    #[cfg(target_os = "none")]
    let is_there = entry >> 47 == 0x1_FFFF && crate::memory::virt::address_space::KERNEL_AS.translate(crate::memory::core::VirtAddr::new(entry)).is_some();
    #[cfg(not(target_os = "none"))]
    let is_there = entry > 4096;
    entry.is_multiple_of(ENTRY) && is_there
}

/// How many locks this thread has, spinlocks included.
pub fn count() -> u32 {
    if !tracking_enabled() {
        return 0;
    }
    let mut count = 0;
    // SAFETY: the list of this thread.
    unsafe { each_since(percpu::held_end(), 0, |_, _, _| count += 1) };
    count
}

/// Gives each lock taken since the list had `mark` for its end, the last one first; all of them for 0.
///
/// # Safety
/// `end` is that of a list that nobody else uses.
unsafe fn each_since(end: u64, mark: u64, mut f: impl FnMut(*const (), GiveBack, u64)) {
    let mut entry = end as *mut Entry;
    while entry as u64 > mark {
        // SAFETY: caller's contract: the first entry ends the list.
        let Entry { lock, give_back } = unsafe {
            entry = entry.sub(1);
            entry.read()
        };
        let Some(give_back) = give_back else { return };
        if !lock.is_null() {
            f(lock, give_back, entry as u64);
        }
    }
}

/// Gives back what this thread has taken since `mark`, the last one first; all that it has for 0. Returns how many there were.
///
/// # Safety
/// The work that had them is given up: nothing of it will run any more.
pub unsafe fn give_back_since(mark: u64) -> u32 {
    let (end, mut count) = (percpu::held_end(), 0);
    // SAFETY: caller's contract.
    unsafe {
        each_since(end, mark, |lock, give_back, entry| {
            // Struck out first: if this one brings a fault, the next recovery goes on with the one before it, and those who wait
            // for this lock see that nobody has it ([`is_held`]).
            percpu::set_held_end(entry);
            (*(entry as *mut Entry)).lock = core::ptr::null();
            count += u32::from(give_back(lock, entry));
        });
        percpu::set_held_end(start_of(end, mark));
    }
    count
}

/// Gives back what another thread has. `end`: that of its list.
///
/// # Safety
/// Nothing of this thread will run any more.
pub unsafe fn give_back_list(end: u64) {
    if end != 0 {
        // SAFETY: caller's contract. Each lock is only given back if it holds this entry.
        unsafe { each_since(end, 0, |lock, give_back, entry| _ = give_back(lock, entry)) };
    }
}

/// # Safety
/// `end` is that of a list that nobody else uses.
unsafe fn start_of(end: u64, mark: u64) -> u64 {
    let mut entry = end as *mut Entry;
    // SAFETY: caller's contract: the first entry ends the list.
    while entry as u64 > mark && unsafe { (*entry.sub(1)).give_back.is_some() } {
        entry = unsafe { entry.sub(1) };
    }
    entry as u64
}

/// Hook of the `spin` crate (`libs/exo-spin`).
#[no_mangle]
extern "Rust" fn exo_spin_lock_wanted(lock: *const (), give_back: GiveBack) -> u64 {
    want(lock, give_back)
}

/// Hook of the `spin` crate (`libs/exo-spin`).
#[no_mangle]
extern "Rust" fn exo_spin_lock_is_held(lock: *const (), number: u64) -> bool {
    is_held(lock, number)
}

/// Hook of the `spin` crate (`libs/exo-spin`).
#[no_mangle]
extern "Rust" fn exo_spin_lock_released(lock: *const ()) {
    no_longer(lock);
}

/// Writes down one thing to undo for as long as it lives.
pub struct HeldLock(*const ());

impl HeldLock {
    #[inline(always)]
    pub fn new(lock: *const (), give_back: GiveBack) -> Self {
        want(lock, give_back);
        Self(lock)
    }
}

impl Drop for HeldLock {
    #[inline(always)]
    fn drop(&mut self) {
        no_longer(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    unsafe fn nothing(_: *const (), _: u64) -> bool {
        false
    }

    struct Test {
        _list: alloc::boxed::Box<List>,
        end: u64,
    }

    impl Test {
        fn new() -> Self {
            let mut list = alloc::boxed::Box::new(List(UnsafeCell::new([Entry { lock: core::ptr::dangling(), give_back: Some(nothing) }; 64])));
            // SAFETY: the place of this list.
            let (_, end) = unsafe { new_list(&mut *list) };
            Self { _list: list, end }
        }

        fn take(&mut self, lock: usize) {
            // SAFETY: the tests take a few locks only.
            self.end = unsafe { push(self.end, lock as *const (), nothing) };
        }

        fn give(&mut self, lock: usize) {
            // SAFETY: a list of this test.
            self.end = unsafe { strike(self.end, lock as *const ()) };
        }

        fn since(&self, mark: u64) -> Vec<usize> {
            let mut out = Vec::new();
            // SAFETY: as above.
            unsafe { each_since(self.end, mark, |lock, _, _| out.push(lock as usize)) };
            out
        }
    }

    /// A free lock holds 0. Any one bit of it changes: nobody has it all the same.
    #[test]
    fn one_bit_does_not_take_a_lock() {
        let lock = AtomicU64::new(0);
        // The others are no address of the kernel: there is none in the tests.
        assert!((0..12).all(|bit| !is_held((&raw const lock).cast(), 1 << bit)));
        assert!(NO_LIST.count_ones() > 20 && is_held((&raw const lock).cast(), NO_LIST));
    }

    #[test]
    fn only_an_entry_of_the_list_is_its_end() {
        let start = 0xFFFF_C000_0010_0040;
        let right: Vec<u64> = (start - 200..start + 200).filter(|&end| is_an_end(start, 4, end)).collect();
        assert_eq!(right, [start + 16, start + 32, start + 48, start + 64]);
        for bit in 0..64 {
            assert!(!is_an_end(start, 4, (start + 16) ^ 1 << bit) || matches!(bit, 4..=6), "{bit}");
        }
    }

    #[test]
    fn locks_come_back_from_the_last_one() {
        let mut list = Test::new();
        let start = list.end;
        assert!(list.since(0).is_empty());
        list.take(1);
        list.take(2);
        let mark = list.end;
        list.take(3);
        list.take(4);
        assert_eq!((list.since(0), list.since(mark)), ([4, 3, 2, 1].into(), [4, 3].into()));
        // SAFETY: as above.
        assert_eq!(unsafe { (start_of(list.end, mark), start_of(list.end, 0)) }, (mark, start));
        list.give(4);
        list.give(3);
        assert_eq!(list.end, mark);
    }

    #[test]
    fn any_order_leaves_nothing() {
        for order in [[1, 2, 3], [1, 3, 2], [2, 1, 3], [2, 3, 1], [3, 1, 2], [3, 2, 1]] {
            let mut list = Test::new();
            let start = list.end;
            [1, 2, 3].into_iter().for_each(|lock| list.take(lock));
            for (i, lock) in order.into_iter().enumerate() {
                list.give(lock);
                // One that was taken before the lists began.
                list.give(99);
                assert_eq!(list.since(0).len(), 2 - i, "{order:?}");
                assert!(!list.since(0).contains(&lock));
            }
            assert_eq!(list.end, start, "{order:?}");
        }
    }

    /// Wherever the fault comes: before the lock is taken, once it is, once it is given back.
    #[test]
    fn only_the_one_that_has_a_lock_gives_it_back() {
        let mut list = Test::new();
        let lock = AtomicU64::new(0);
        let entry = list.end;
        let at = core::ptr::from_ref(&lock).cast::<()>();
        list.take(at as usize);
        for (holds, is_given, left) in [(0, false, 0), (entry, true, 0), (entry + 64, false, entry + 64)] {
            lock.store(holds, Ordering::Relaxed);
            // SAFETY: a lock and a list of this test.
            unsafe { each_since(list.end, 0, |lock, _, own| assert_eq!((give_back_word(lock, own), own), (is_given, entry))) };
            assert_eq!(lock.load(Ordering::Relaxed), left);
        }
    }

    #[test]
    fn the_same_lock_twice_is_given_back_once() {
        let mut list = Test::new();
        [5, 6, 5].into_iter().for_each(|lock| list.take(lock));
        list.give(5);
        assert_eq!(list.since(0), [6, 5]);
    }

    /// What the thread remembers of its list is anywhere: the locks that it has are found, and the others stay.
    #[test]
    fn a_list_whose_end_is_lost_is_found_again() {
        let mut list = alloc::boxed::Box::new(List(UnsafeCell::new([Entry::START; ROOM])));
        // SAFETY: the place of this list, and a few locks.
        let (start, first) = unsafe { new_list(&mut *list) };
        let locks: [AtomicU64; 3] = core::array::from_fn(|_| AtomicU64::new(0));
        let mut end = first;
        for lock in &locks {
            lock.store(end, Ordering::Relaxed);
            // SAFETY: as above.
            end = unsafe { push(end, core::ptr::from_ref(lock).cast(), give_back_word) };
        }
        // Somebody else has the second one by now.
        locks[1].store(77, Ordering::Relaxed);
        for sound in [first, end, start + ROOM as u64 * ENTRY] {
            // SAFETY: this list.
            assert_eq!(unsafe { mend_list(start, ROOM, sound) }, None);
        }
        assert_ne!(locks[0].load(Ordering::Relaxed), 0);
        for lost in [0, start, end + 1, end ^ 1 << 40, start + ROOM as u64 * ENTRY + ENTRY] {
            // SAFETY: as above.
            assert_eq!(unsafe { mend_list(start, ROOM, lost) }, Some(first), "{lost:#x}");
        }
        assert_eq!(locks.map(|lock| lock.load(Ordering::Relaxed)), [0, 77, 0]);
    }

    /// What a lock holds only counts if the entry that it names says the same.
    #[test]
    fn a_lock_and_its_entry_say_the_same() {
        let mut test = Test::new();
        let entry = test.end;
        test.take(0x1000);
        let lock = |at: usize| at as *const ();
        assert!(is_held(lock(0x1000), entry));
        // It was taken before there were lists.
        assert!(is_held(lock(0x1000), NO_LIST));
        // Another lock, a number that was damaged, and one that was given back after a fault.
        assert!(!is_held(lock(0x2000), entry) && !is_held(lock(0x1000), entry + 8) && !is_held(lock(0x1000), 16));
        // SAFETY: the entry of this list.
        unsafe { (*(entry as *mut Entry)).lock = core::ptr::null() };
        assert!(!is_held(lock(0x1000), entry));
    }
}
