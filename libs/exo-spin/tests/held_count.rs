//! Every lock taken must be reported exactly once, and every release too. What is reported can give it back.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

use exo_spin::GiveBack;

thread_local!(static HELD: RefCell<Vec<(*const (), GiveBack, u64)>> = const { RefCell::new(Vec::new()) });
static NUMBERS: AtomicU64 = AtomicU64::new(1);

#[no_mangle]
extern "Rust" fn exo_spin_lock_wanted(lock: *const (), give_back: GiveBack) -> u64 {
    let number = NUMBERS.fetch_add(1, Ordering::Relaxed);
    HELD.with_borrow_mut(|held| held.push((lock, give_back, number)));
    number
}

#[no_mangle]
extern "Rust" fn exo_spin_lock_released(lock: *const ()) {
    HELD.with_borrow_mut(|held| {
        let at = held.iter().rposition(|(other, ..)| *other == lock).expect("it was reported when it was taken");
        held.remove(at);
    });
}

fn held() -> usize {
    HELD.with_borrow(Vec::len)
}

/// What the kernel does when the work that had these locks is given up. Returns how many it really had.
fn give_everything_back() -> usize {
    let all = HELD.with_borrow_mut(std::mem::take);
    // SAFETY: the guards of these locks were forgotten.
    all.into_iter().rev().filter(|&(lock, give_back, number)| unsafe { give_back(lock, number) }).count()
}

#[test]
fn mutex_guard_counts_while_alive() {
    let lock = exo_spin::Mutex::new(1);
    let mut guard = lock.lock();
    *guard += 1;
    assert_eq!((held(), *guard), (1, 2));
    drop(guard);
    assert_eq!(held(), 0);
}

#[test]
fn nested_locks_add_up() {
    let (outer, inner) = (exo_spin::Mutex::new(()), exo_spin::Mutex::new(()));
    let _outer = outer.lock();
    {
        let _inner = inner.lock();
        assert_eq!(held(), 2);
    }
    assert_eq!(held(), 1);
}

#[test]
fn failed_try_lock_is_not_counted() {
    let lock = exo_spin::Mutex::new(());
    let guard = lock.try_lock();
    assert!(guard.is_some());
    assert!(lock.try_lock().is_none());
    assert_eq!(held(), 1);
}

#[test]
fn rwlock_counts_readers_and_writer() {
    let lock = exo_spin::RwLock::new(5);
    {
        let (a, b) = (lock.read(), lock.read());
        assert_eq!((held(), *a + *b), (2, 10));
    }
    *lock.write() = 6;
    assert_eq!((held(), *lock.read()), (0, 6));
}

#[test]
fn locks_whose_guards_are_gone_come_back() {
    let (mutex, shared, changed) = (exo_spin::Mutex::new([7u8; 100]), exo_spin::RwLock::new(1u16), exo_spin::RwLock::new("x"));
    std::mem::forget((mutex.lock(), shared.read(), shared.read(), changed.write()));
    assert_eq!(held(), 4);
    assert!(mutex.try_lock().is_none());
    assert!(!mutex.was_cut());
    assert_eq!((give_everything_back(), held()), (4, 0));
    assert_eq!(mutex.lock()[99], 7);
    // Whoever knows what it should hold can look at it.
    assert!(mutex.was_cut());
    mutex.is_sound_again();
    assert!(!mutex.was_cut());
    // Only a lock that nobody reads any more can be written.
    *shared.write() += 1;
    *changed.write() = "y";
    assert_eq!((*shared.read(), *changed.read()), (2, "y"));
}

/// The fault comes while a thread waits for a lock that another one has: it is not given back.
#[test]
fn a_lock_that_is_only_wanted_stays_where_it_is() {
    let lock = exo_spin::Mutex::new(3);
    let guard = lock.lock();
    let (at, give_back, number) = HELD.with_borrow(|held| held[0]);
    // SAFETY: a lock of this test.
    assert!(!unsafe { give_back(at, number + 1000) });
    assert!(!lock.was_cut());
    assert!(std::thread::scope(|scope| scope.spawn(|| lock.try_lock().is_none()).join().unwrap()));
    // SAFETY: as above.
    assert!(unsafe { give_back(at, number) });
    std::mem::forget(guard);
    assert_eq!(std::thread::scope(|scope| scope.spawn(|| *lock.lock()).join().unwrap()), 3);
    HELD.with_borrow_mut(Vec::clear);
}

/// Several threads add to one number.
#[test]
fn only_one_at_a_time() {
    let lock = exo_spin::Mutex::new(0u64);
    std::thread::scope(|scope| (0..4).for_each(|_| { scope.spawn(|| (0..20_000).for_each(|_| *lock.lock() += 1)); }));
    let sum = *lock.lock();
    assert_eq!((sum, held()), (80_000, 0));
}

/// The fault comes while a thread waits to read or to write, or at any moment of its reading.
#[test]
fn a_reader_is_told_from_another_one() {
    let lock = exo_spin::RwLock::new(1);
    let (first, second) = (lock.read(), lock.read());
    let [(at, end_read, one), (_, _, two)] = HELD.with_borrow(|held| [held[0], held[1]]);
    assert_ne!(one, two);
    // SAFETY: a lock of this test. Nobody has the third number.
    assert_eq!([two, 99_999, two].map(|number| unsafe { end_read(at, number) }), [true, false, false]);
    std::mem::forget(second);
    HELD.with_borrow_mut(|held| drop(held.remove(1)));
    drop(first);
    *lock.write() += 1;
    assert_eq!(held(), 0);
    assert_eq!(*lock.read(), 2);
}

/// Two numbers that stay equal, for more readers than there are places.
#[test]
fn who_writes_is_alone() {
    let lock = exo_spin::RwLock::new((0u64, 0u64));
    std::thread::scope(|scope| {
        for who in 0..12 {
            let lock = &lock;
            scope.spawn(move || for turn in 0..4000 {
                if (turn + who) % 6 == 0 {
                    let mut both = lock.write();
                    both.0 += 1;
                    std::hint::spin_loop();
                    both.1 += 1;
                } else {
                    let both = lock.read();
                    assert_eq!(both.0, both.1);
                }
            });
        }
    });
    let both = lock.read();
    assert_eq!((both.0, both.1), (8000, 8000));
}
