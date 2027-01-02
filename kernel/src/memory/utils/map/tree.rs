//! Finds, puts and takes in a [`Map`].

use super::node::{change, change_root, done, node, Head, Link, Node, Path, MOST};
use alloc::vec::Vec;
use core::borrow::Borrow;
use core::marker::PhantomData;
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

/// With so few things, a node goes together with its neighbour if both have no more than [`TOGETHER`].
const FEW: usize = 4;
const TOGETHER: usize = 10;

/// See the module.
pub struct Map<K, V> {
    root: AtomicPtr<Head<K>>,
    /// How many there are, unless a change was cut: it is then counted again.
    len: AtomicUsize,
    is_changing: AtomicBool,
    _own: PhantomData<(K, V)>,
}

// SAFETY: it owns its nodes, and only changes them through `&mut`.
unsafe impl<K: Send, V: Send> Send for Map<K, V> {}
// SAFETY: as above: `&` only reads.
unsafe impl<K: Sync, V: Sync> Sync for Map<K, V> {}

type Inner<K> = Node<K, Link<K>>;

impl<K, V> Map<K, V> {
    pub const fn new() -> Self {
        Self { root: AtomicPtr::new(null_mut()), len: AtomicUsize::new(0), is_changing: AtomicBool::new(false), _own: PhantomData }
    }

    #[inline(always)]
    pub(super) fn root(&self) -> Option<Link<K>> {
        NonNull::new(self.root.load(Ordering::Acquire))
    }

    pub fn is_empty(&self) -> bool {
        self.root().is_none()
    }

    pub fn len(&self) -> usize {
        if !self.is_changing.load(Ordering::Relaxed) {
            return self.len.load(Ordering::Relaxed);
        }
        // SAFETY: a node of the map.
        self.root().map_or(0, |root| unsafe { Self::count(root) })
    }

    /// # Safety
    /// `link` is a node of the map.
    unsafe fn count(link: Link<K>) -> usize {
        // SAFETY: caller's contract: so are those below.
        unsafe {
            let head = link.as_ref();
            if head.height == 0 { head.len() } else { (0..head.len()).map(|at| Self::count(*node::<K, Link<K>>(link).thing(at))).sum() }
        }
    }

    /// Makes one change: `act` says how many more there are.
    fn changing<T>(&mut self, act: impl FnOnce(&mut Self) -> (isize, T)) -> T {
        let len = self.len();
        self.is_changing.store(true, Ordering::Relaxed);
        done();
        let (more, result) = act(self);
        self.len.store(len.wrapping_add_signed(more), Ordering::Relaxed);
        done();
        self.is_changing.store(false, Ordering::Relaxed);
        done();
        result
    }

    pub fn clear(&mut self) {
        let root = self.root();
        self.changing(|map| {
            change_root(&map.root, null_mut());
            (0isize.wrapping_sub_unsigned(map.len.load(Ordering::Relaxed)), ())
        });
        if let Some(root) = root {
            // SAFETY: nothing leads to it any more.
            unsafe { Self::drop_all(root) };
        }
    }

    /// # Safety
    /// Nothing leads to this node any more.
    unsafe fn drop_all(link: Link<K>) {
        // SAFETY: caller's contract: each thing is read once, and each node is given back once.
        unsafe {
            let head = link.as_ref();
            if head.height == 0 {
                (0..head.len()).for_each(|at| drop(node::<K, V>(link).read(at)));
                return Node::<K, V>::free(link);
            }
            for at in 0..head.len() {
                let (_key, below) = node::<K, Link<K>>(link).read(at);
                Self::drop_all(below);
            }
            Inner::<K>::free(link);
        }
    }
}

impl<K: Ord + Clone, V> Map<K, V> {
    /// The leaf that has `key`, if there is one, and where it is or would be.
    #[inline(always)]
    pub(super) fn find<Q: Ord + ?Sized>(&self, key: &Q) -> Option<(Link<K>, usize, bool)>
    where
        K: Borrow<Q>,
    {
        let mut link = self.root()?;
        // SAFETY: nodes of the map: only `&mut` changes them.
        unsafe {
            while link.as_ref().height != 0 {
                link = *node::<K, Link<K>>(link).thing(link.as_ref().way(key));
            }
            let (at, is_there) = link.as_ref().find(key);
            Some((link, at, is_there))
        }
    }

    /// The nodes above the leaf where `key` is, each with the way that was taken.
    fn path_to<Q: Ord + ?Sized>(&self, key: &Q) -> Path<K>
    where
        K: Borrow<Q>,
    {
        let mut path = Path::new();
        let mut next = self.root();
        while let Some(link) = next {
            // SAFETY: as in `find`.
            next = unsafe {
                if link.as_ref().height == 0 {
                    break;
                }
                let at = link.as_ref().way(key);
                path.push(link, at);
                Some(*node::<K, Link<K>>(link).thing(at))
            };
        }
        path
    }

    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let (leaf, at, _) = self.find(key).filter(|found| found.2)?;
        // SAFETY: a value of the map, that is borrowed.
        Some(unsafe { &*node::<K, V>(leaf).thing(at) })
    }

    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let (leaf, at, _) = self.find(key).filter(|found| found.2)?;
        // SAFETY: a value of the map, that is borrowed by this only.
        Some(unsafe { &mut *node::<K, V>(leaf).thing(at) })
    }

    /// The value of `key`, that is made if there is none.
    pub fn get_or_insert_with(&mut self, key: K, make: impl FnOnce() -> V) -> &mut V {
        let (leaf, at) = match self.find(&key) {
            Some((leaf, at, true)) => (leaf, at),
            _ => {
                self.insert(key.clone(), make());
                let (leaf, at, _) = self.find(&key).expect("it is there");
                (leaf, at)
            }
        };
        // SAFETY: a value of the map, that is borrowed by this only.
        unsafe { &mut *node::<K, V>(leaf).thing(at) }
    }

    pub fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.find(key).is_some_and(|found| found.2)
    }

    /// Gives the value that was there. Cut anywhere, the map has the former value, or the new one.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.changing(|map| {
            let Some((leaf, at, is_there)) = map.find(&key) else {
                change_root(&map.root, Node::of(0, core::iter::once((key, value))).as_ptr());
                return (1, None);
            };
            // SAFETY: a leaf of the map. A place that is not in its order is written before the order has it.
            unsafe {
                let order = leaf.as_ref().order();
                let free = order.len();
                if is_there {
                    let former = node::<K, V>(leaf).read(at);
                    Node::write(leaf, order.place(free), key, value);
                    change(leaf, order.replaced(at, free));
                    (0, Some(former.1))
                } else if free < MOST {
                    Node::write(leaf, order.place(free), key, value);
                    change(leaf, order.with(at, free));
                    (1, None)
                } else {
                    map.cut_in_two(leaf, at, key, value);
                    (1, None)
                }
            }
        })
    }

    /// Puts something in a leaf that is full: two new ones take its place, and so on for the nodes above that are full as well. One
    /// write then puts all of them in the map.
    ///
    /// # Safety
    /// `leaf` is where `key` has to go, before what is at `at`.
    unsafe fn cut_in_two(&mut self, leaf: Link<K>, at: usize, key: K, value: V) {
        let (mut path, mut former) = (self.path_to(&key), Path::new());
        // SAFETY: caller's contract. What is copied out of a node is only used in the new ones: the former one goes without a drop,
        // after the write that takes it out of the map.
        unsafe {
            // What comes at the end is often followed by what comes after it: the first part then stays as full as it is.
            let is_last = |link: Link<K>, at: usize| at == link.as_ref().len();
            let [mut left, mut right] = halves(leaf, is_last(leaf, at), |all| all.insert(at, (key, value)));
            loop {
                let second = right.as_ref().key(0).clone();
                match path.pop() {
                    None => {
                        let first = left.as_ref().key(0).clone();
                        let root = Inner::of(left.as_ref().height + 1, [(first, left), (second, right)].into_iter());
                        change_root(&self.root, root.as_ptr());
                        break;
                    }
                    Some((above, at)) if above.as_ref().len() < MOST => {
                        let order = above.as_ref().order();
                        let free = order.len();
                        Inner::write(above, order.place(free), node::<K, Link<K>>(above).read(at).0, left);
                        Inner::write(above, order.place(free + 1), second, right);
                        change(above, order.replaced(at, free).with(at + 1, free + 1));
                        break;
                    }
                    Some((above, at)) => {
                        [left, right] = halves(above, is_last(above, at + 1), |all: &mut Vec<(K, Link<K>)>| {
                            all[at].1 = left;
                            all.insert(at + 1, (second, right));
                        });
                        former.push(above, 0);
                    }
                }
            }
            Node::<K, V>::free(leaf);
            while let Some((link, _)) = former.pop() {
                Inner::<K>::free(link);
            }
        }
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.remove_entry(key).map(|(_, value)| value)
    }

    pub fn remove_entry<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
    {
        let (leaf, at, _) = self.find(key).filter(|found| found.2)?;
        Some(self.changing(|map| {
            // SAFETY: a leaf of the map. What is copied out of it leaves it just after.
            unsafe {
                let taken = node::<K, V>(leaf).read(at);
                let order = leaf.as_ref().order();
                if order.len() > FEW + 1 {
                    change(leaf, order.without(at));
                } else {
                    let path = map.path_to(key);
                    if order.len() > 1 {
                        change(leaf, order.without(at));
                        map.bring_together(leaf, path);
                    } else {
                        map.take_out(path);
                    }
                }
                (-1, taken)
            }
        }))
    }

    /// Takes a leaf out that had a single thing, that has been copied, with the nodes above that only have this leaf.
    ///
    /// # Safety
    /// `path` leads to it.
    unsafe fn take_out(&mut self, mut path: Path<K>) {
        // SAFETY: caller's contract: all of them are in the map until the write.
        unsafe {
            loop {
                match path.pop() {
                    None => {
                        let root = self.root();
                        change_root(&self.root, null_mut());
                        return root.into_iter().for_each(|root| Self::free_way(root));
                    }
                    Some((above, at)) if above.as_ref().len() > 1 => {
                        let (_key, gone) = node::<K, Link<K>>(above).read(at);
                        change(above, above.as_ref().order().without(at));
                        Self::free_way(gone);
                        return self.bring_together(above, path);
                    }
                    Some(_) => {}
                }
            }
        }
    }

    /// Gives back nodes that have a single one below, and their leaf, whose thing is somebody's.
    ///
    /// # Safety
    /// Nothing leads there any more.
    unsafe fn free_way(mut link: Link<K>) {
        // SAFETY: caller's contract.
        unsafe {
            while link.as_ref().height != 0 {
                let (_key, below) = node::<K, Link<K>>(link).read(0);
                Inner::<K>::free(link);
                link = below;
            }
            Node::<K, V>::free(link);
        }
    }

    /// `link` has lost something: if it has few things left, a new node takes its place and that of its neighbour, and so on above.
    ///
    /// # Safety
    /// `path` leads to it.
    unsafe fn bring_together(&mut self, mut link: Link<K>, mut path: Path<K>) {
        // SAFETY: caller's contract. As in `cut_in_two`.
        unsafe {
            while link.as_ref().len() <= FEW {
                let Some((above, at)) = path.pop() else {
                    // A root with a single node below is of no use.
                    if link.as_ref().height != 0 && link.as_ref().len() == 1 {
                        let (_key, below) = node::<K, Link<K>>(link).read(0);
                        change_root(&self.root, below.as_ptr());
                        Inner::<K>::free(link);
                        link = below;
                        continue;
                    }
                    return;
                };
                let order = above.as_ref().order();
                let first = at.saturating_sub(1);
                if order.len() > 1 {
                    let ((key, left), (second, right)) = (node::<K, Link<K>>(above).read(first), node::<K, Link<K>>(above).read(first + 1));
                    if left.as_ref().len() + right.as_ref().len() > TOGETHER {
                        // Both are still those of the node.
                        core::mem::forget((key, second));
                        return;
                    }
                    // Until the write, the nodes that are read here have this key as well: it is dropped after it.
                    let (both, _former) = if left.as_ref().height == 0 { both::<K, V>(left, right, second) } else { both::<K, Link<K>>(left, right, second) };
                    let free = order.len();
                    Inner::write(above, order.place(free), key, both);
                    change(above, order.replaced(first, free).without(first + 1));
                    for gone in [left, right] {
                        if gone.as_ref().height == 0 { Node::<K, V>::free(gone) } else { Inner::<K>::free(gone) }
                    }
                }
                link = above;
            }
        }
    }
}

/// Two new nodes with what `link` has and `with` changes: as much in both, or all but the last one in the first.
///
/// # Safety
/// `link` holds things of type `T`, and goes without a drop.
unsafe fn halves<K, T>(link: Link<K>, is_at_the_end: bool, with: impl FnOnce(&mut Vec<(K, T)>)) -> [Link<K>; 2] {
    // SAFETY: caller's contract.
    let (node, height) = unsafe { (node::<K, T>(link), link.as_ref().height) };
    let mut all = Vec::with_capacity(MOST + 1);
    // SAFETY: as above.
    all.extend((0..node.head().len()).map(|at| unsafe { node.read(at) }));
    with(&mut all);
    let right = all.split_off(if is_at_the_end { all.len() - 1 } else { all.len() / 2 });
    [Node::of(height, all.into_iter()), Node::of(height, right.into_iter())]
}

/// A new node with what both have, and a key that is of no use any more. All that is in `right` is at `second` or after it: the key
/// of its first node may say more.
///
/// # Safety
/// As for [`halves`], for both.
unsafe fn both<K, T>(left: Link<K>, right: Link<K>, mut second: K) -> (Link<K>, K) {
    // SAFETY: caller's contract.
    unsafe {
        let height = left.as_ref().height;
        let of = |link: Link<K>| (0..link.as_ref().len()).map(move |at| (at, node::<K, T>(link).read(at)));
        let right = of(right).map(|(at, (mut key, thing))| {
            if at == 0 && height != 0 {
                core::mem::swap(&mut key, &mut second);
            }
            (key, thing)
        });
        (Node::of(height, of(left).map(|(_, both)| both).chain(right)), second)
    }
}

impl<K, V> Drop for Map<K, V> {
    fn drop(&mut self) {
        if let Some(root) = self.root() {
            // SAFETY: it is not used after this.
            unsafe { Self::drop_all(root) };
        }
    }
}
