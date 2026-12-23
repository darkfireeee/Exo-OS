//! Every lock taken must be reported exactly once, and every release too.

use std::cell::Cell;

thread_local!(static HELD: Cell<i32> = const { Cell::new(0) });

#[no_mangle]
extern "Rust" fn exo_spin_lock_acquired() {
    HELD.with(|held| held.set(held.get() + 1));
}

#[no_mangle]
extern "Rust" fn exo_spin_lock_released() {
    HELD.with(|held| held.set(held.get() - 1));
}

fn held() -> i32 {
    HELD.with(Cell::get)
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
