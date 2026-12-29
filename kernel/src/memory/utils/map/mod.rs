//! An index in order, as `BTreeMap`, that a fault of the kernel cannot leave half changed.
//!
//! A fault may come at any instruction (`exophoenix/recovery.rs`), and what was under way is given up there. With a `BTreeMap`, that
//! was the end of the index: links in the middle of a move are followed by everybody that comes later. Here, each change is written
//! where nobody looks, and one single write then makes it seen: whoever comes after a fault finds the map as it was before the
//! change, or as it is after it. What was cut may at worst lose some memory.
//!
//! A tree whose leaves have all the values. In a node, things stay where they were written: a word says which places are used, and in
//! which order (`node.rs`).

mod node;
mod range;
mod set;
#[cfg(test)]
mod tests;
mod tree;

pub use range::{Range, RangeMut};
pub use set::Set;
pub use tree::Map;

use alloc::vec::Vec;
use core::borrow::Borrow;
use core::fmt;

impl<K: Ord + Clone, V> Map<K, V> {
    /// The value of `key`, that is made if there is none.
    pub fn get_or_insert_with(&mut self, key: K, make: impl FnOnce() -> V) -> &mut V {
        if !self.contains_key(&key) {
            self.insert(key.clone(), make());
        }
        self.get_mut(&key).expect("it is there")
    }

    pub fn get_or_default(&mut self, key: K) -> &mut V
    where
        V: Default,
    {
        self.get_or_insert_with(key, V::default)
    }

    pub fn pop_first(&mut self) -> Option<(K, V)> {
        let key = self.first_key_value()?.0.clone();
        self.remove_entry(&key)
    }

    pub fn pop_last(&mut self) -> Option<(K, V)> {
        let key = self.last_key_value()?.0.clone();
        self.remove_entry(&key)
    }

    /// Takes out what `is_kept` does not want.
    pub fn retain(&mut self, mut is_kept: impl FnMut(&K, &mut V) -> bool) {
        let gone: Vec<K> = self.iter_mut().filter_map(|(key, value)| (!is_kept(key, value)).then(|| key.clone())).collect();
        gone.iter().for_each(|key| drop(self.remove(key)));
    }

    /// Takes out what is at `key` or after it.
    pub fn split_off<Q: Ord + ?Sized>(&mut self, key: &Q) -> Self
    where
        K: Borrow<Q>,
    {
        let mut after = Self::new();
        while self.last_key_value().is_some_and(|(last, _)| last.borrow() >= key) {
            after.extend(self.pop_last());
        }
        after
    }
}

impl<K, V> Default for Map<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord + Clone, V> Extend<(K, V)> for Map<K, V> {
    fn extend<T: IntoIterator<Item = (K, V)>>(&mut self, all: T) {
        all.into_iter().for_each(|(key, value)| drop(self.insert(key, value)));
    }
}

impl<K: Ord + Clone, V> FromIterator<(K, V)> for Map<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(all: T) -> Self {
        let mut map = Self::new();
        map.extend(all);
        map
    }
}

/// What is left of a map that is taken apart.
pub struct IntoIter<K, V>(Map<K, V>);

impl<K: Ord + Clone, V> Iterator for IntoIter<K, V> {
    type Item = (K, V);

    fn next(&mut self) -> Option<(K, V)> {
        self.0.pop_first()
    }
}

impl<K: Ord + Clone, V> IntoIterator for Map<K, V> {
    type Item = (K, V);
    type IntoIter = IntoIter<K, V>;

    fn into_iter(self) -> IntoIter<K, V> {
        IntoIter(self)
    }
}

impl<'a, K: Ord + Clone, V> IntoIterator for &'a Map<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Range<'a, K, V>;

    fn into_iter(self) -> Range<'a, K, V> {
        self.iter()
    }
}

impl<'a, K: Ord + Clone, V> IntoIterator for &'a mut Map<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = RangeMut<'a, K, V>;

    fn into_iter(self) -> RangeMut<'a, K, V> {
        self.iter_mut()
    }
}

impl<K: Ord + Clone, V: Clone> Clone for Map<K, V> {
    fn clone(&self) -> Self {
        self.iter().map(|(key, value)| (key.clone(), value.clone())).collect()
    }
}

impl<K: Ord + Clone, V: PartialEq> PartialEq for Map<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl<K: Ord + Clone + fmt::Debug, V: fmt::Debug> fmt::Debug for Map<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}
