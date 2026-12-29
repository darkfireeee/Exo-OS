//! The locks of the kernel, and who has them.
//!
//! The kernel depends on this crate under the name `spin`. When the work of a thread is given up after a fault, nothing would
//! ever release its locks: `Mutex` tells the kernel that it is wanted, with what gives it back, before it is taken. Once
//! it is taken, it holds the number that the kernel has answered: whether the thread has it is known at any time, even
//! if the fault comes between two instructions.
//!
//! The final binary provides both hooks. They must not take a lock themselves.

#![no_std]

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub use raw::Once;

/// Gives back the lock at this address if it holds this number. Says whether it did.
pub type GiveBack = unsafe fn(*const (), u64) -> bool;

extern "Rust" {
    fn exo_spin_lock_wanted(lock: *const (), give_back: GiveBack) -> u64;
    fn exo_spin_lock_released(lock: *const ());
    fn exo_spin_lock_is_held(lock: *const (), number: u64) -> bool;
}

/// How many times one that waits looks at a lock that never moves, before it asks whether somebody still has it: some
/// milliseconds.
const PATIENCE: u32 = 1 << 20;

/// For one that waits for a lock.
struct Waiting {
    seen: u64,
    count: u32,
}

/// Takes a lock that is one word: 0, or the number of the one that has it.
#[inline(always)]
pub fn take_word(lock: *const (), holder: &AtomicU64, number: u64, was_cut: Option<&AtomicBool>) {
    if holder.compare_exchange(0, number, Ordering::Acquire, Ordering::Relaxed).is_err() {
        wait_for_word(lock, holder, number, was_cut);
    }
}

#[cold]
#[inline(never)]
fn wait_for_word(lock: *const (), holder: &AtomicU64, number: u64, was_cut: Option<&AtomicBool>) {
    let mut waiting = Waiting::new();
    while holder.load(Ordering::Relaxed) != 0 || holder.compare_exchange_weak(0, number, Ordering::Acquire, Ordering::Relaxed).is_err() {
        if waiting.look(lock, holder) {
            was_cut.inspect(|was_cut| was_cut.store(true, Ordering::Relaxed));
        }
        core::hint::spin_loop();
    }
}

impl Waiting {
    const fn new() -> Self {
        Self { seen: 0, count: 0 }
    }

    /// Once more in the loop, `holder` being taken. True if this place was freed: the one whose number it has does not know this
    /// lock any more, since a fault. It would stay taken for ever.
    #[inline(always)]
    fn look(&mut self, lock: *const (), holder: &AtomicU64) -> bool {
        let now = holder.load(Ordering::Relaxed);
        if now != self.seen {
            *self = Self { seen: now, count: 0 };
        }
        self.count += 1;
        self.count >= PATIENCE && self.ask(lock, holder)
    }

    #[cold]
    fn ask(&mut self, lock: *const (), holder: &AtomicU64) -> bool {
        self.count = 0;
        // SAFETY: provided by the final binary with this exact signature.
        let is_held = || unsafe { exo_spin_lock_is_held(lock, self.seen) };
        // It has not moved for long: it was not given back, then taken again, between two of these.
        self.seen != 0 && !is_held() && !is_held() && holder.compare_exchange(self.seen, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    }
}

#[inline(always)]
fn want<T: ?Sized>(lock: &T, give_back: GiveBack) -> u64 {
    // SAFETY: provided by the final binary with this exact signature.
    unsafe { exo_spin_lock_wanted(core::ptr::from_ref(lock).cast(), give_back) }
}

#[inline(always)]
fn no_longer<T: ?Sized>(lock: &T) {
    // SAFETY: provided by the final binary with this exact signature.
    unsafe { exo_spin_lock_released(core::ptr::from_ref(lock).cast()) }
}

// ── Mutex ─────────────────────────────────────────────────────────────────────

/// What gives a `Mutex` back needs, whatever it protects.
#[derive(Default)]
#[repr(C)]
struct Head {
    /// 0, or the number of the one that has it.
    holder: AtomicU64,
    was_cut: AtomicBool,
}

#[derive(Default)]
pub struct Mutex<T: ?Sized> {
    head: Head,
    data: UnsafeCell<T>,
}

// SAFETY: one thread at a time reaches the data.
unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self { head: Head { holder: AtomicU64::new(0), was_cut: AtomicBool::new(false) }, data: UnsafeCell::new(value) }
    }
}

/// # Safety
/// `lock` is the `head` of a `Mutex`.
unsafe fn unlock(lock: *const (), number: u64) -> bool {
    // SAFETY: caller's contract.
    let head = unsafe { &*lock.cast::<Head>() };
    let has_it = head.holder.load(Ordering::Relaxed) == number;
    if has_it {
        head.was_cut.store(true, Ordering::Relaxed);
        head.holder.store(0, Ordering::Release);
    }
    has_it
}

/// All that the kernel gets with these locks. Each one only gives back a lock that holds the number.
pub const GIVE_BACKS: [GiveBack; 3] = [unlock, end_read, end_write];

impl<T: ?Sized> Mutex<T> {
    #[inline(always)]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        let number = want(&self.head, unlock);
        take_word((&raw const self.head).cast(), &self.head.holder, number, Some(&self.head.was_cut));
        MutexGuard { lock: self, _not_send: core::marker::PhantomData }
    }

    #[inline(always)]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let number = want(&self.head, unlock);
        if self.head.holder.compare_exchange(0, number, Ordering::Acquire, Ordering::Relaxed).is_err() {
            no_longer(&self.head);
            return None;
        }
        Some(MutexGuard { lock: self, _not_send: core::marker::PhantomData })
    }

    /// Whoever had it was stopped by a fault, maybe in the middle of a change. True until [`Self::is_sound_again`].
    pub fn was_cut(&self) -> bool {
        self.head.was_cut.load(Ordering::Relaxed)
    }

    /// What it protects was made again.
    pub fn is_sound_again(&self) {
        self.head.was_cut.store(false, Ordering::Relaxed);
    }
}

impl<T: ?Sized + core::fmt::Debug> core::fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.try_lock() {
            Some(guard) => f.debug_tuple("Mutex").field(&&*guard).finish(),
            None => f.write_str("Mutex(<locked>)"),
        }
    }
}

pub struct MutexGuard<'a, T: ?Sized> {
    lock: &'a Mutex<T>,
    /// It is in the list of the thread that has taken it.
    _not_send: core::marker::PhantomData<*mut ()>,
}

// SAFETY: a shared guard only gives shared references.
unsafe impl<T: ?Sized + Sync> Sync for MutexGuard<'_, T> {}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: nobody else has the lock as long as this guard lives.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and this guard is not shared.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        self.lock.head.holder.store(0, Ordering::Release);
        no_longer(&self.lock.head);
    }
}

// ── RwLock ────────────────────────────────────────────────────────────────────

/// Readers at the same time. One more waits.
const READERS: usize = 8;

/// Several may read, or one write. Each reader has a place of its own, that holds its number: a count would not tell, after a
/// fault, whether the one that has met it was in it.
///
/// A writer does not keep new readers out while it waits: one that reads may read once more.
#[derive(Default)]
pub struct RwLock<T: ?Sized> {
    head: RwHead,
    data: UnsafeCell<T>,
}

#[derive(Default)]
#[repr(C)]
struct RwHead {
    /// As in a `Mutex`.
    writer: Head,
    readers: [AtomicU64; READERS],
}

// SAFETY: one thread that writes, or several that read.
unsafe impl<T: ?Sized + Send> Send for RwLock<T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Send + Sync> Sync for RwLock<T> {}

/// # Safety
/// `lock` is the `head` of a `RwLock`.
unsafe fn end_read(lock: *const (), number: u64) -> bool {
    // SAFETY: caller's contract.
    let head = unsafe { &*lock.cast::<RwHead>() };
    let own = head.readers.iter().find(|place| place.load(Ordering::Relaxed) == number);
    own.map(|place| place.store(0, Ordering::Release)).is_some()
}

/// # Safety
/// `lock` is the `head` of a `RwLock`.
unsafe fn end_write(lock: *const (), number: u64) -> bool {
    // SAFETY: caller's contract: it starts with the `head` of a `Mutex`.
    unsafe { unlock(lock, number) }
}

impl RwHead {
    /// A place for this reader, if nobody writes.
    #[inline(always)]
    fn try_to_read(&self, number: u64) -> Option<&AtomicU64> {
        let take = |place: &&AtomicU64| place.load(Ordering::Relaxed) == 0 && place.compare_exchange(0, number, Ordering::SeqCst, Ordering::Relaxed).is_ok();
        let place = self.readers.iter().find(take)?;
        // A writer looks at the places once it has written its own number: one of the two sees the other.
        if self.writer.holder.load(Ordering::SeqCst) == 0 {
            return Some(place);
        }
        place.store(0, Ordering::Release);
        None
    }

    /// The place of this reader, once nobody writes.
    #[inline(always)]
    fn enter_to_read(&self, number: u64) -> &AtomicU64 {
        self.try_to_read(number).unwrap_or_else(|| self.wait_to_read(number))
    }

    #[cold]
    #[inline(never)]
    fn wait_to_read(&self, number: u64) -> &AtomicU64 {
        let mut waiting = Waiting::new();
        loop {
            if self.writer.holder.load(Ordering::Relaxed) == 0 {
                if let Some(place) = self.try_to_read(number) {
                    return place;
                }
            }
            if waiting.look(core::ptr::from_ref(self).cast(), &self.writer.holder) {
                self.writer.was_cut.store(true, Ordering::Relaxed);
            }
            core::hint::spin_loop();
        }
    }

    /// Whether this one may write now.
    #[inline(always)]
    fn try_to_write(&self, number: u64) -> bool {
        if self.writer.holder.compare_exchange(0, number, Ordering::SeqCst, Ordering::Relaxed).is_err() {
            return false;
        }
        let is_alone = self.readers.iter().all(|place| place.load(Ordering::SeqCst) == 0);
        if !is_alone {
            self.writer.holder.store(0, Ordering::Release);
        }
        is_alone
    }

    #[inline(always)]
    fn enter_to_write(&self, number: u64) {
        if !self.try_to_write(number) {
            self.wait_to_write(number);
        }
    }

    #[cold]
    #[inline(never)]
    fn wait_to_write(&self, number: u64) {
        let (mut waiting, mut for_reader) = (Waiting::new(), Waiting::new());
        loop {
            if self.writer.holder.load(Ordering::Relaxed) == 0 && self.try_to_write(number) {
                return;
            }
            if waiting.look(core::ptr::from_ref(self).cast(), &self.writer.holder) {
                self.writer.was_cut.store(true, Ordering::Relaxed);
            }
            if let Some(reader) = self.readers.iter().find(|place| place.load(Ordering::Relaxed) != 0) {
                for_reader.look(core::ptr::from_ref(self).cast(), reader);
            }
            core::hint::spin_loop();
        }
    }
}

impl<T> RwLock<T> {
    pub const fn new(value: T) -> Self {
        let writer = Head { holder: AtomicU64::new(0), was_cut: AtomicBool::new(false) };
        Self { head: RwHead { writer, readers: [const { AtomicU64::new(0) }; READERS] }, data: UnsafeCell::new(value) }
    }
}

impl<T: ?Sized> RwLock<T> {
    #[inline(always)]
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        let place = self.head.enter_to_read(want(&self.head, end_read));
        RwLockReadGuard { lock: self, place, _not_send: core::marker::PhantomData }
    }

    #[inline(always)]
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        self.head.enter_to_write(want(&self.head, end_write));
        RwLockWriteGuard { lock: self, _not_send: core::marker::PhantomData }
    }
}

impl<T: ?Sized> core::fmt::Debug for RwLock<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("RwLock")
    }
}

pub struct RwLockReadGuard<'a, T: ?Sized> {
    lock: &'a RwLock<T>,
    place: &'a AtomicU64,
    _not_send: core::marker::PhantomData<*mut ()>,
}

pub struct RwLockWriteGuard<'a, T: ?Sized> {
    lock: &'a RwLock<T>,
    _not_send: core::marker::PhantomData<*mut ()>,
}

// SAFETY: a shared guard only gives shared references.
unsafe impl<T: ?Sized + Sync> Sync for RwLockReadGuard<'_, T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Sync> Sync for RwLockWriteGuard<'_, T> {}

impl<T: ?Sized> Deref for RwLockReadGuard<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: nobody writes as long as this guard lives.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: nobody else has the lock as long as this guard lives.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for RwLockWriteGuard<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and this guard is not shared.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for RwLockReadGuard<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        self.place.store(0, Ordering::Release);
        no_longer(&self.lock.head);
    }
}

impl<T: ?Sized> Drop for RwLockWriteGuard<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        self.lock.head.writer.holder.store(0, Ordering::Release);
        no_longer(&self.lock.head);
    }
}
