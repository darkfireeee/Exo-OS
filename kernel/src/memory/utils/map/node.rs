//! The nodes of a [`Map`](super::Map).

use alloc::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use core::borrow::Borrow;
use core::cmp::Ordering::{Equal, Greater, Less};
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use core::sync::atomic::{compiler_fence, AtomicPtr, AtomicU64, Ordering};

pub(super) const PLACES: usize = 15;
/// A change first writes what is new where nothing is used: in one place for a thing, in two for a node that is cut in two.
pub(super) const MOST: usize = PLACES - 1;

/// Which places of a node are used, and in which order: how many (4 bits), then the number of each (4 bits). One word, so that one
/// write goes from a state of the node to the next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Order(u64);

impl Order {
    /// The first `len` places, one after the other.
    pub fn straight(len: usize) -> Self {
        (0..len).fold(Self(0), |order, i| order.with(i, i))
    }

    #[inline(always)]
    pub fn len(self) -> usize {
        (self.0 & 15) as usize
    }

    #[inline(always)]
    pub fn place(self, at: usize) -> usize {
        (self.0 >> (4 + 4 * at) & 15) as usize
    }

    /// With `place` before the one that is at `at`.
    pub fn with(self, at: usize, place: usize) -> Self {
        let below = 4 + 4 * at;
        let low = self.0 & ((1 << below) - 1);
        Self((low | (place as u64) << below | (self.0 >> below << below) << 4) + 1)
    }

    pub fn without(self, at: usize) -> Self {
        let below = 4 + 4 * at;
        let low = self.0 & ((1 << below) - 1);
        Self((low | (self.0 >> below >> 4) << below) - 1)
    }

    pub fn replaced(self, at: usize, place: usize) -> Self {
        let below = 4 + 4 * at;
        Self(self.0 & !(15 << below) | (place as u64) << below)
    }

    /// Two places that are not used. There is only one if [`MOST`] are.
    pub fn free(self) -> [usize; 2] {
        let used = (0..self.len()).fold(0u32, |used, at| used | 1 << self.place(at));
        let first = (!used).trailing_zeros();
        [first as usize, (!(used | 1 << first)).trailing_zeros() as usize]
    }
}

/// What all nodes begin with, whatever they hold.
#[repr(C)]
pub(super) struct Head<K> {
    /// 0: a leaf, with values. Otherwise the nodes that are below have one less.
    pub height: usize,
    order: AtomicU64,
    keys: [MaybeUninit<K>; PLACES],
}

pub(super) type Link<K> = NonNull<Head<K>>;

/// Holds values, or other nodes: the key of one of these is not more than any key that it has, but for the first one, that takes all
/// that is less than the second one: its own key says nothing, and [`Head::way`] does not need it.
#[repr(C)]
pub(super) struct Node<K, T> {
    head: Head<K>,
    things: [MaybeUninit<T>; PLACES],
}

impl<K> Head<K> {
    #[inline(always)]
    pub fn order(&self) -> Order {
        Order(self.order.load(Ordering::Acquire))
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.order().len()
    }

    /// The key that is at `at` in the order.
    ///
    /// # Safety
    /// There are more than `at`.
    #[inline(always)]
    pub unsafe fn key(&self, at: usize) -> &K {
        // SAFETY: caller's contract: this place is used.
        unsafe { self.keys[self.order().place(at)].assume_init_ref() }
    }

    /// The first one that is not less than `key`, and whether it is the same.
    #[inline]
    pub fn find<Q: Ord + ?Sized>(&self, key: &Q) -> (usize, bool)
    where
        K: Borrow<Q>,
    {
        let (mut low, mut high) = (0, self.len());
        while low < high {
            let middle = (low + high) / 2;
            // SAFETY: less than their number.
            match unsafe { self.key(middle) }.borrow().cmp(key) {
                Less => low = middle + 1,
                Equal => return (middle, true),
                Greater => high = middle,
            }
        }
        (low, false)
    }

    /// Which of the nodes below may have `key`.
    #[inline]
    pub fn way<Q: Ord + ?Sized>(&self, key: &Q) -> usize
    where
        K: Borrow<Q>,
    {
        match self.find(key) {
            (at, true) => at,
            (at, false) => at.saturating_sub(1),
        }
    }
}

/// The node at `link`, that holds things of type `T`.
///
/// # Safety
/// The node is alive, and its height says that it has such things: nodes for `Link<K>`, or values.
#[inline(always)]
pub(super) unsafe fn node<'a, K, T>(link: Link<K>) -> &'a Node<K, T> {
    // SAFETY: caller's contract. A node begins with its head.
    unsafe { link.cast::<Node<K, T>>().as_ref() }
}

impl<K, T> Node<K, T> {
    /// More would go to the part of the memory that is for a few large blocks. Put the values in a `Box` then.
    const IS_SMALL: () = assert!(size_of::<Self>() <= 4096, "these keys and values are too large for a map");

    /// A node with nothing in it.
    pub fn new(height: usize) -> Link<K> {
        let () = Self::IS_SMALL;
        let layout = Layout::new::<Self>();
        // SAFETY: a node is never empty.
        let Some(new) = NonNull::new(unsafe { alloc(layout) }.cast::<Self>()) else { handle_alloc_error(layout) };
        // SAFETY: just made. The places are not used yet.
        unsafe {
            (&raw mut (*new.as_ptr()).head.height).write(height);
            (&raw mut (*new.as_ptr()).head.order).write(AtomicU64::new(0));
        }
        new.cast()
    }

    /// Gives back a node. What it holds is not dropped.
    ///
    /// # Safety
    /// It came from [`Self::new`], and nothing leads to it.
    pub unsafe fn free(link: Link<K>) {
        // SAFETY: caller's contract.
        unsafe { dealloc(link.as_ptr().cast(), Layout::new::<Self>()) };
    }

    #[inline(always)]
    pub fn head(&self) -> &Head<K> {
        &self.head
    }

    /// Where the thing that is at `at` in the order is.
    #[inline(always)]
    pub fn thing(&self, at: usize) -> *mut T {
        self.things[self.head.order().place(at)].as_ptr().cast_mut()
    }

    /// Copies out what is at `at`: the node must not have it any more after that.
    ///
    /// # Safety
    /// There are more than `at`, and only one of both copies is used.
    pub unsafe fn read(&self, at: usize) -> (K, T) {
        // SAFETY: caller's contract.
        unsafe { (core::ptr::read(self.head.key(at)), self.thing(at).read()) }
    }

    /// Writes in a place that is not used: nobody sees it before [`change`].
    ///
    /// # Safety
    /// `link` is a node of this type, alive, and `place` is not in its order.
    pub unsafe fn write(link: Link<K>, place: usize, key: K, thing: T) {
        assert!(place < PLACES);
        let node = link.cast::<Self>().as_ptr();
        // SAFETY: caller's contract.
        unsafe {
            (&raw mut (*node).head.keys).cast::<K>().add(place).write(key);
            (&raw mut (*node).things).cast::<T>().add(place).write(thing);
        }
        step();
    }

    /// A new node with these. It must not be changed by anybody else before it is in the map.
    pub fn of(height: usize, things: impl Iterator<Item = (K, T)>) -> Link<K> {
        let new = Self::new(height);
        let mut len = 0;
        for (key, thing) in things {
            // SAFETY: it has just been made. No more than its places: checked there.
            unsafe { Self::write(new, len, key, thing) };
            len += 1;
        }
        // SAFETY: as above.
        unsafe { change(new, Order::straight(len)) };
        new
    }
}

/// The write that makes a change: before it, nothing has changed, and after it, everything has.
///
/// # Safety
/// `link` is alive, and each place of `order` has been written.
pub(super) unsafe fn change<K>(link: Link<K>, order: Order) {
    // SAFETY: caller's contract.
    unsafe { link.as_ref() }.order.store(order.0, Ordering::Release);
    done();
}

/// The same for the node that is above all others.
pub(super) fn change_root<K>(root: &AtomicPtr<Head<K>>, new: *mut Head<K>) {
    root.store(new, Ordering::Release);
    done();
}

/// Nothing that comes later goes before this.
#[inline(always)]
pub(super) fn done() {
    compiler_fence(Ordering::SeqCst);
    step();
}

/// The root is only cut in two when it is full, and a node that is cut leaves at least 7 in each part: 7^23 > 2^64.
const DEEPEST: usize = 24;

/// The way from the root to a leaf.
pub(super) struct Path<K> {
    nodes: [MaybeUninit<(Link<K>, usize)>; DEEPEST],
    len: usize,
    _own: PhantomData<K>,
}

impl<K> Path<K> {
    pub fn new() -> Self {
        Self { nodes: [const { MaybeUninit::uninit() }; DEEPEST], len: 0, _own: PhantomData }
    }

    pub fn push(&mut self, link: Link<K>, at: usize) {
        self.nodes[self.len].write((link, at));
        self.len += 1;
    }

    pub fn pop(&mut self) -> Option<(Link<K>, usize)> {
        self.len = self.len.checked_sub(1)?;
        // SAFETY: written by `push`.
        Some(unsafe { self.nodes[self.len].assume_init() })
    }
}

/// For the tests: what a reader would find if everything stopped here.
#[cfg(not(test))]
#[inline(always)]
pub(super) fn step() {}

#[cfg(test)]
pub(super) use super::tests::step;
