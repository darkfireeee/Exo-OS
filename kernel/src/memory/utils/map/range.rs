//! Goes through a [`Map`], from both ends.

use super::node::{node, Link, Node};
use super::Map;
use core::borrow::Borrow;
use core::marker::PhantomData;
use core::ops::{Bound, RangeBounds};

/// A place between two things: before the one that is at `at` of a leaf, or after its last one.
struct Place<K>(Link<K>, usize);

impl<K> Clone for Place<K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K> Copy for Place<K> {}

/// Where to go on, and where to stop.
struct Ends<K> {
    root: Link<K>,
    first: Place<K>,
    last: Place<K>,
}

impl<K: Ord + Clone> Ends<K> {
    /// The leaf after, or before, the one where `key` is.
    ///
    /// # Safety
    /// The nodes do not change as long as this is used.
    #[cold]
    unsafe fn next_leaf(&self, key: &K, is_after: bool) -> Option<Link<K>> {
        let (mut link, mut turn) = (self.root, None);
        // SAFETY: caller's contract.
        unsafe {
            while link.as_ref().height != 0 {
                let (inner, at) = (node::<K, Link<K>>(link), link.as_ref().way(key));
                let other = if is_after { Some(at + 1).filter(|&at| at < link.as_ref().len()) } else { at.checked_sub(1) };
                turn = other.map(|other| *inner.thing(other)).or(turn);
                link = *inner.thing(at);
            }
            turn.map(|link| end_of(link, !is_after).0)
        }
    }

    /// # Safety
    /// As for [`Self::next_leaf`].
    #[inline(always)]
    unsafe fn next(&mut self) -> Option<Place<K>> {
        // SAFETY: caller's contract.
        unsafe {
            if self.first.0 != self.last.0 {
                let len = self.first.0.as_ref().len();
                if self.first.1 == len {
                    self.first = Place(self.next_leaf(self.first.0.as_ref().key(len - 1), true)?, 0);
                }
            }
        }
        let here = self.first;
        (!self.is_over()).then(|| {
            self.first.1 += 1;
            here
        })
    }

    /// # Safety
    /// As for [`Self::next_leaf`].
    unsafe fn next_back(&mut self) -> Option<Place<K>> {
        // SAFETY: caller's contract.
        unsafe {
            if self.last.1 == 0 && self.first.0 != self.last.0 {
                let leaf = self.next_leaf(self.last.0.as_ref().key(0), false)?;
                self.last = Place(leaf, leaf.as_ref().len());
            }
        }
        (!self.is_over()).then(|| {
            self.last.1 -= 1;
            self.last
        })
    }

    /// In the same leaf, nothing is left between both. In two leaves, one of them may still have to go to the next one.
    #[inline(always)]
    fn is_over(&self) -> bool {
        self.first.0 == self.last.0 && self.first.1 >= self.last.1
    }
}

/// The first leaf below `link`, or the last one.
///
/// # Safety
/// `link` is a node of a map.
unsafe fn end_of<K>(mut link: Link<K>, is_last: bool) -> Place<K> {
    // SAFETY: caller's contract.
    unsafe {
        while link.as_ref().height != 0 {
            link = *node::<K, Link<K>>(link).thing(if is_last { link.as_ref().len() - 1 } else { 0 });
        }
        Place(link, if is_last { link.as_ref().len() } else { 0 })
    }
}

impl<K: Ord + Clone, V> Map<K, V> {
    fn ends<Q: Ord + ?Sized>(&self, range: &impl RangeBounds<Q>) -> Option<Ends<K>>
    where
        K: Borrow<Q>,
    {
        let root = self.root()?;
        let place = |key: &Q, is_after: bool| self.find(key).map(|(leaf, at, is_there)| Place(leaf, at + usize::from(is_there && is_after)));
        // SAFETY: a node of the map.
        let end = |is_last| Some(unsafe { end_of(root, is_last) });
        let first = match range.start_bound() {
            Bound::Included(key) => place(key, false),
            Bound::Excluded(key) => place(key, true),
            Bound::Unbounded => end(false),
        }?;
        let last = match range.end_bound() {
            Bound::Included(key) => place(key, true),
            Bound::Excluded(key) => place(key, false),
            Bound::Unbounded => end(true),
        }?;
        let is_turned = match (range.start_bound(), range.end_bound()) {
            (Bound::Included(first) | Bound::Excluded(first), Bound::Included(last) | Bound::Excluded(last)) => first > last,
            _ => false,
        };
        (!is_turned).then_some(Ends { root, first, last })
    }

    /// A range that ends before it begins is empty.
    pub fn range<Q: Ord + ?Sized>(&self, range: impl RangeBounds<Q>) -> Range<'_, K, V>
    where
        K: Borrow<Q>,
    {
        Range { ends: self.ends(&range), _map: PhantomData }
    }

    pub fn range_mut<Q: Ord + ?Sized>(&mut self, range: impl RangeBounds<Q>) -> RangeMut<'_, K, V>
    where
        K: Borrow<Q>,
    {
        RangeMut { ends: self.ends(&range), _map: PhantomData }
    }

    pub fn iter(&self) -> Range<'_, K, V> {
        self.range::<K>(..)
    }

    pub fn iter_mut(&mut self) -> RangeMut<'_, K, V> {
        self.range_mut::<K>(..)
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &K> + Clone {
        self.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &V> + Clone {
        self.iter().map(|(_, value)| value)
    }

    pub fn values_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut V> {
        self.iter_mut().map(|(_, value)| value)
    }

    pub fn first_key_value(&self) -> Option<(&K, &V)> {
        self.iter().next()
    }

    pub fn last_key_value(&self) -> Option<(&K, &V)> {
        self.iter().next_back()
    }
}

/// Things of a map, in order.
pub struct Range<'a, K, V> {
    ends: Option<Ends<K>>,
    _map: PhantomData<&'a (K, V)>,
}

/// The same, to change the values.
pub struct RangeMut<'a, K, V> {
    ends: Option<Ends<K>>,
    _map: PhantomData<(&'a K, &'a mut V)>,
}

impl<K, V> Clone for Range<'_, K, V> {
    fn clone(&self) -> Self {
        Self { ends: self.ends.as_ref().map(|&Ends { root, first, last }| Ends { root, first, last }), _map: PhantomData }
    }
}

// SAFETY: as `&Map`.
unsafe impl<K: Sync, V: Sync> Send for Range<'_, K, V> {}
// SAFETY: as `&Map`.
unsafe impl<K: Sync, V: Sync> Sync for Range<'_, K, V> {}

impl<'a, K: Ord + Clone, V> Range<'a, K, V> {
    fn at(place: Place<K>) -> (&'a K, &'a V) {
        // SAFETY: a leaf of the map, that is borrowed: nothing changes there.
        unsafe {
            let leaf: &'a Node<K, V> = node(place.0);
            (leaf.head().key(place.1), &*leaf.thing(place.1))
        }
    }
}

impl<'a, K: Ord + Clone, V> RangeMut<'a, K, V> {
    fn at(place: Place<K>) -> (&'a K, &'a mut V) {
        // SAFETY: as above, borrowed by this only, and each place is given once.
        unsafe {
            let leaf: &'a Node<K, V> = node(place.0);
            (leaf.head().key(place.1), &mut *leaf.thing(place.1))
        }
    }
}

macro_rules! goes_through {
    ($name:ident, $value:ty) => {
        impl<'a, K: Ord + Clone, V> Iterator for $name<'a, K, V> {
            type Item = (&'a K, $value);

            #[inline]
            fn next(&mut self) -> Option<Self::Item> {
                // SAFETY: the map is borrowed.
                unsafe { self.ends.as_mut()?.next() }.map(Self::at)
            }
        }

        impl<K: Ord + Clone, V> DoubleEndedIterator for $name<'_, K, V> {
            #[inline]
            fn next_back(&mut self) -> Option<Self::Item> {
                // SAFETY: the map is borrowed.
                unsafe { self.ends.as_mut()?.next_back() }.map(Self::at)
            }
        }

        impl<K: Ord + Clone, V> core::iter::FusedIterator for $name<'_, K, V> {}
    };
}
goes_through!(Range, &'a V);
goes_through!(RangeMut, &'a mut V);
