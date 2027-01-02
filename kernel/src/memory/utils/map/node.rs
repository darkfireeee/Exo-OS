//! The nodes of a [`Map`](super::Map).

use alloc::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use core::borrow::Borrow;
use core::cmp::Ordering::{Equal, Greater, Less};
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use core::sync::atomic::{compiler_fence, AtomicPtr, AtomicU64, Ordering};

const PLACES: usize = 15;
/// A change first writes what is new where nothing is used: in one place for a thing, in two for a node that is cut in two.
pub(super) const MOST: usize = PLACES - 1;
/// One more than the places: whatever a damaged number says, it is inside.
const ROOM: usize = 16;

/// Which places of a node are used, and in which order: how many (4 bits), then the number of each place (4 bits), those that are not
/// used after the others. One word, so that one write goes from a state of the node to the next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Order(u64);

impl Order {
    /// The first `len` places, one after the other.
    pub fn straight(len: usize) -> Self {
        Self(0xEDCB_A987_6543_2100 | len as u64)
    }

    #[inline(always)]
    pub fn len(self) -> usize {
        (self.0 & 15) as usize
    }

    #[inline(always)]
    pub fn place(self, at: usize) -> usize {
        (self.0 >> (4 * at + 4) & 15) as usize
    }

    /// The bits below the number that is at `at`.
    #[inline(always)]
    fn below(at: usize) -> u64 {
        (1 << (4 * at + 4)) - 1
    }

    /// Puts the place that is at `free`, among those that are not used, before the one that is at `at`.
    pub fn with(self, at: usize, free: usize) -> Self {
        let (low, high, place) = (Self::below(at), !Self::below(free) << 4, self.place(free) as u64);
        let moved = self.0 & !low & !high & !(15 << (4 * free + 4));
        Self((self.0 & (low | high) | moved << 4 | place << (4 * at + 4)) + 1)
    }

    /// The place that is at `at` becomes the first one that is not used.
    pub fn without(self, at: usize) -> Self {
        let (last, place) = (self.len() - 1, self.place(at) as u64);
        let (low, high) = (Self::below(at), !Self::below(last) << 4);
        let moved = self.0 & !low & !high & !(15 << (4 * at + 4));
        Self((self.0 & (low | high) | moved >> 4 | place << (4 * last + 4)) - 1)
    }

    /// The place that is at `free` takes the place of the one that is at `at`.
    pub fn replaced(self, at: usize, free: usize) -> Self {
        let change = (self.place(at) ^ self.place(free)) as u64;
        Self(self.0 ^ change << (4 * at + 4) ^ change << (4 * free + 4))
    }
}

/// What all nodes begin with, whatever they hold.
#[repr(C)]
pub(super) struct Head<K> {
    /// 0: a leaf, with values. Otherwise the nodes that are below have one less.
    pub height: usize,
    order: AtomicU64,
    keys: [MaybeUninit<K>; ROOM],
}

pub(super) type Link<K> = NonNull<Head<K>>;

/// Holds values, or other nodes: the key of one of these is not more than any key that it has, but for the first one, that takes all
/// that is less than the second one: its own key says nothing, and [`Head::way`] does not need it.
#[repr(C)]
pub(super) struct Node<K, T> {
    head: Head<K>,
    things: [MaybeUninit<T>; ROOM],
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

    /// In a leaf: the first one that is not less than `key`, and whether it is the same.
    #[inline(always)]
    pub fn find<Q: Ord + ?Sized>(&self, key: &Q) -> (usize, bool)
    where
        K: Borrow<Q>,
    {
        let order = self.order();
        // SAFETY: asked below for less than their number.
        let own = |at: usize| unsafe { self.keys[order.place(at)].assume_init_ref() }.borrow();
        let (mut low, mut high) = (0, order.len());
        if size_of::<K>() <= 16 {
            // To compare is as nothing: one answer is enough each time.
            while low < high {
                let middle = (low + high) / 2;
                if own(middle) < key { low = middle + 1 } else { high = middle }
            }
            return (low, low < order.len() && own(low) == key);
        }
        while low < high {
            let middle = (low + high) / 2;
            match own(middle).cmp(key) {
                Less => low = middle + 1,
                Equal => return (middle, true),
                Greater => high = middle,
            }
        }
        (low, false)
    }

    /// Which of the nodes below may have `key`: the last one whose own key is not more. That of the first one says nothing, and is not
    /// asked.
    #[inline(always)]
    pub fn way<Q: Ord + ?Sized>(&self, key: &Q) -> usize
    where
        K: Borrow<Q>,
    {
        let order = self.order();
        let (mut low, mut high) = (1, order.len());
        while low < high {
            let middle = (low + high) / 2;
            // SAFETY: less than their number.
            if unsafe { self.keys[order.place(middle)].assume_init_ref() }.borrow() <= key { low = middle + 1 } else { high = middle }
        }
        low - 1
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
        debug_assert!(place < PLACES);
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
            assert!(len < PLACES);
            // SAFETY: it has just been made.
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

/// Each level takes at least four times as many things as the one below: a part that stays full is made by 14 of them, and is cut once
/// for one more; after that, each part gets 7 before it is cut again. 4^23 is more than anybody will ever put in a map.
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
