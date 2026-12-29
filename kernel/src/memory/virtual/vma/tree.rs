// kernel/src/memory/virtual/vma/tree.rs
//
// AVL tree of VMAs — indexing structure by virtual address.
// Allows finding the VMA containing an address in O(log n).
// Maximum size: MAX_VMAS_PER_PROCESS VMAs per process.
// Layer 0 — no external dependency except `spin`.

use super::cow::mark_vma_cow;
use super::descriptor::{VmaDescriptor, VmaFlags};
use crate::memory::core::VirtAddr;
use alloc::alloc::{alloc, Layout};
use alloc::boxed::Box;

// ─────────────────────────────────────────────────────────────────────────────
// VMA AVL TREE
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of VMAs per process (kernel limit).
pub const MAX_VMAS_PER_PROCESS: usize = 65536;

/// AVL tree of VMAs for an address space.
///
/// Nodes are pointers to VmaDescriptors allocated on the kernel heap.
/// An inserted VMA belongs to the tree until `remove()` or `Drop`.
///
/// They are also in a list, that a single write changes: a fault of the kernel in the middle of a rotation loses a part of the tree,
/// and never of the list, from which [`VmaTree::mend`] makes the tree again.
pub struct VmaTree {
    root: *mut VmaDescriptor,
    count: usize,
    all: *mut VmaDescriptor,
}

// SAFETY: VmaTree is protected by the parent address space lock.
unsafe impl Send for VmaTree {}
unsafe impl Sync for VmaTree {}

impl Default for VmaTree {
    fn default() -> Self {
        Self::new()
    }
}

impl VmaTree {
    pub const fn new() -> Self {
        VmaTree {
            root: core::ptr::null_mut(),
            count: 0,
            all: core::ptr::null_mut(),
        }
    }

    /// Number of VMAs in the tree.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Finds the VMA containing `addr`.
    ///
    /// Returns a pointer to the VmaDescriptor or `None`.
    pub fn find(&self, addr: VirtAddr) -> Option<&VmaDescriptor> {
        // SAFETY: All nodes in the tree are valid VmaDescriptors.
        unsafe { Self::find_node(self.root, addr) }
    }

    /// Finds the VMA containing `addr` (mutable).
    pub fn find_mut(&mut self, addr: VirtAddr) -> Option<&mut VmaDescriptor> {
        // SAFETY: Exclusive access (parent lock).
        unsafe { Self::find_node_mut(self.root, addr) }
    }

    /// Inserts a new VMA descriptor into the tree.
    ///
    /// Returns `false` if an existing VMA overlaps the range.
    ///
    /// # Safety
    /// `vma` must point to a valid VmaDescriptor not already
    /// inserted into another tree.
    pub unsafe fn insert(&mut self, vma: *mut VmaDescriptor) -> bool {
        if self.count >= MAX_VMAS_PER_PROCESS || self.find_first_overlapping((*vma).start, (*vma).end).is_some() {
            return false;
        }
        self.insert_over(vma);
        true
    }

    /// The same for the end of an area that is there: the caller cuts that one where this one starts, just after. If a fault of the
    /// kernel comes in between, [`Self::mend`] does it.
    ///
    /// # Safety
    /// As for [`Self::insert`]. There is room for one more ([`Self::len`]).
    pub unsafe fn insert_over(&mut self, vma: *mut VmaDescriptor) {
        ((*vma).next_of_all, (*vma).previous_of_all) = (self.all, core::ptr::null_mut());
        in_this_order();
        self.all = vma;
        in_this_order();
        if let Some(next) = (*vma).next_of_all.as_mut() {
            next.previous_of_all = vma;
        }
        Self::insert_node(&mut self.root, vma);
        self.count += 1;
    }

    /// Takes it out of the list. From then on, it is not in the tree whatever happens.
    ///
    /// # Safety
    /// It is in the list.
    unsafe fn leave_the_list(&mut self, vma: *mut VmaDescriptor) {
        let (next, previous) = ((*vma).next_of_all, (*vma).previous_of_all);
        match previous.as_mut() {
            Some(previous) => previous.next_of_all = next,
            None => self.all = next,
        }
        in_this_order();
        if let Some(next) = next.as_mut() {
            next.previous_of_all = previous;
        }
    }

    /// Makes the tree again after a fault of the kernel in the middle of a change. An area that was about to be cut where another one
    /// starts is cut there.
    pub fn mend(&mut self) {
        let (mut area, mut previous) = (self.all, core::ptr::null_mut());
        (self.root, self.count) = (core::ptr::null_mut(), 0);
        // More than that would be a list that leads back to itself.
        while !area.is_null() && self.count <= MAX_VMAS_PER_PROCESS {
            // SAFETY: those of the list are valid, and nobody else has them.
            unsafe {
                (*area).previous_of_all = previous;
                Self::insert_node(&mut self.root, area);
                (previous, area) = (area, (*area).next_of_all);
            }
            self.count += 1;
        }
        let mut last: Option<&mut VmaDescriptor> = None;
        // SAFETY: as above: each of them once, in the order of their addresses.
        unsafe {
            Self::for_each_mut_node(self.root, &mut |area| {
                if let Some(last) = last.take().filter(|last| last.end > area.start) {
                    last.end = area.start;
                }
                last = Some(&mut *core::ptr::from_mut(area));
            });
        }
    }

    /// Removes a VMA descriptor from the tree (by start address).
    ///
    /// Returns a pointer to the removed descriptor, or `None`.
    pub fn remove(&mut self, start: VirtAddr) -> Option<*mut VmaDescriptor> {
        // SAFETY: Exclusive access.
        let removed = unsafe { Self::remove_node(&mut self.root, start) }?;
        self.count = self.count.saturating_sub(1);
        // SAFETY: it was in the tree until now.
        unsafe { self.leave_the_list(removed) };
        Some(removed)
    }

    /// Finds the leftmost VMA overlapping `[start, end)` in O(log n).
    pub fn find_first_overlapping(&self, start: VirtAddr, end: VirtAddr) -> Option<&VmaDescriptor> {
        if start.as_u64() >= end.as_u64() {
            return None;
        }
        // SAFETY: read-only traversal under parent lock; VMAs in tree are non-overlapping.
        unsafe { Self::find_first_overlapping_node(self.root, start, end) }
    }

    /// Iterates over all VMAs in ascending order.
    pub fn iter(&self) -> VmaTreeIter<'_> {
        let stack = [core::ptr::null_mut::<VmaDescriptor>(); 64];
        let depth = 0usize;
        VmaTreeIter::new(self.root, stack, depth)
    }

    /// Applies `f` to each VMA under exclusive access.
    pub fn for_each_mut<F>(&mut self, mut f: F)
    where
        F: FnMut(&mut VmaDescriptor),
    {
        // SAFETY: Caller holds `&mut self`, so no other access to nodes.
        unsafe { Self::for_each_mut_node(self.root, &mut f) };
    }

    /// Clones VMA metadata for fork().
    ///
    /// DONTCOPY VMAs are not inherited. Private writable VMAs are
    /// marked COW in the child to remain consistent with shared PTEs.
    pub fn clone_for_fork(&self) -> Option<VmaTree> {
        let mut new_tree = VmaTree::new();
        for vma in self.iter() {
            if vma.flags.contains(VmaFlags::DONTCOPY) {
                continue;
            }

            let mut cloned = vma.clone_metadata();
            mark_vma_cow(&mut cloned);

            let raw = match alloc_vma_descriptor(cloned) {
                Some(raw) => raw,
                None => {
                    new_tree.clear_owned();
                    return None;
                }
            };

            // SAFETY: raw comes from a unique allocation and is not in any tree.
            if !unsafe { new_tree.insert(raw) } {
                free_vma_descriptor(raw);
                new_tree.clear_owned();
                return None;
            }
        }
        Some(new_tree)
    }

    fn clear_owned(&mut self) {
        // SAFETY: `self` owns all nodes still attached to `root`.
        unsafe { drop_subtree(self.root) };
        (self.root, self.all) = (core::ptr::null_mut(), core::ptr::null_mut());
        self.count = 0;
    }

    // ─── AVL tree helpers ────────────────────────────────────────────────────

    unsafe fn find_node<'a>(
        mut node: *mut VmaDescriptor,
        addr: VirtAddr,
    ) -> Option<&'a VmaDescriptor> {
        while !node.is_null() {
            let n = &*node;
            if addr.as_u64() < n.start.as_u64() {
                node = n.rb_left;
            } else if addr.as_u64() >= n.end.as_u64() {
                node = n.rb_right;
            } else {
                return Some(n);
            }
        }
        None
    }

    unsafe fn find_node_mut<'a>(
        mut node: *mut VmaDescriptor,
        addr: VirtAddr,
    ) -> Option<&'a mut VmaDescriptor> {
        while !node.is_null() {
            let n = &mut *node;
            if addr.as_u64() < n.start.as_u64() {
                node = n.rb_left;
            } else if addr.as_u64() >= n.end.as_u64() {
                node = n.rb_right;
            } else {
                return Some(&mut *node);
            }
        }
        None
    }

    unsafe fn insert_node(root: &mut *mut VmaDescriptor, vma: *mut VmaDescriptor) {
        let node = *root;
        if node.is_null() {
            *root = vma;
            (*vma).rb_left = core::ptr::null_mut();
            (*vma).rb_right = core::ptr::null_mut();
            (*vma).rb_height = 1;
            return;
        }
        let n = &mut *node;
        Self::insert_node(if (*vma).start < n.start { &mut n.rb_left } else { &mut n.rb_right }, vma);
        n.rb_height = 1 + Self::height(n.rb_left).max(Self::height(n.rb_right));
        Self::rebalance(root);
    }

    unsafe fn remove_node(
        root: &mut *mut VmaDescriptor,
        start: VirtAddr,
    ) -> Option<*mut VmaDescriptor> {
        if (*root).is_null() {
            return None;
        }
        let n = &mut **root;
        if start.as_u64() < n.start.as_u64() {
            let res = Self::remove_node(&mut n.rb_left, start);
            if res.is_some() {
                n.rb_height = 1 + Self::height(n.rb_left).max(Self::height(n.rb_right));
                Self::rebalance(root);
            }
            res
        } else if start.as_u64() > n.start.as_u64() {
            let res = Self::remove_node(&mut n.rb_right, start);
            if res.is_some() {
                n.rb_height = 1 + Self::height(n.rb_left).max(Self::height(n.rb_right));
                Self::rebalance(root);
            }
            res
        } else {
            // Node found
            let removed = *root;
            if n.rb_left.is_null() {
                *root = n.rb_right;
            } else if n.rb_right.is_null() {
                *root = n.rb_left;
            } else {
                // Two children: find inorder successor (min of right subtree)
                let succ = Self::min_node(n.rb_right);
                let right_sub = Self::remove_min(n.rb_right);
                (*succ).rb_left = n.rb_left;
                (*succ).rb_right = right_sub;
                (*succ).rb_height =
                    1 + Self::height((*succ).rb_left).max(Self::height((*succ).rb_right));
                *root = succ;
            }
            if !(*root).is_null() {
                let r = &mut **root;
                r.rb_height = 1 + Self::height(r.rb_left).max(Self::height(r.rb_right));
                Self::rebalance(root);
            }
            (*removed).rb_left = core::ptr::null_mut();
            (*removed).rb_right = core::ptr::null_mut();
            (*removed).rb_height = 1;
            Some(removed)
        }
    }

    unsafe fn find_first_overlapping_node<'a>(
        mut node: *mut VmaDescriptor,
        start: VirtAddr,
        end: VirtAddr,
    ) -> Option<&'a VmaDescriptor> {
        let mut best: *mut VmaDescriptor = core::ptr::null_mut();
        while !node.is_null() {
            let n = &*node;
            if n.end.as_u64() > start.as_u64() {
                best = node;
                node = n.rb_left;
            } else {
                node = n.rb_right;
            }
        }
        if best.is_null() {
            None
        } else {
            let b = &*best;
            if b.start.as_u64() < end.as_u64() {
                Some(b)
            } else {
                None
            }
        }
    }

    unsafe fn for_each_mut_node<F>(node: *mut VmaDescriptor, f: &mut F)
    where
        F: FnMut(&mut VmaDescriptor),
    {
        if node.is_null() {
            return;
        }
        Self::for_each_mut_node((*node).rb_left, f);
        f(&mut *node);
        Self::for_each_mut_node((*node).rb_right, f);
    }

    // ─── AVL helpers ─────────────────────────────────────────────────────────

    unsafe fn height(node: *mut VmaDescriptor) -> i32 {
        if node.is_null() {
            0
        } else {
            (*node).rb_height
        }
    }

    unsafe fn balance_factor(node: *mut VmaDescriptor) -> i32 {
        if node.is_null() {
            return 0;
        }
        Self::height((*node).rb_left) - Self::height((*node).rb_right)
    }

    unsafe fn update_height(node: *mut VmaDescriptor) {
        if !node.is_null() {
            (*node).rb_height =
                1 + Self::height((*node).rb_left).max(Self::height((*node).rb_right));
        }
    }

    unsafe fn rotate_right(y: &mut *mut VmaDescriptor) {
        let y_ptr = *y;
        let x = (*y_ptr).rb_left;
        (*y_ptr).rb_left = (*x).rb_right;
        (*x).rb_right = y_ptr;
        Self::update_height(y_ptr);
        Self::update_height(x);
        *y = x;
    }

    unsafe fn rotate_left(x: &mut *mut VmaDescriptor) {
        let x_ptr = *x;
        let y = (*x_ptr).rb_right;
        (*x_ptr).rb_right = (*y).rb_left;
        (*y).rb_left = x_ptr;
        Self::update_height(x_ptr);
        Self::update_height(y);
        *x = y;
    }

    unsafe fn rebalance(root: &mut *mut VmaDescriptor) {
        if root.is_null() {
            return;
        }
        let bf = Self::balance_factor(*root);
        if bf > 1 {
            if Self::balance_factor((**root).rb_left) < 0 {
                Self::rotate_left(&mut (**root).rb_left);
            }
            Self::rotate_right(root);
        } else if bf < -1 {
            if Self::balance_factor((**root).rb_right) > 0 {
                Self::rotate_right(&mut (**root).rb_right);
            }
            Self::rotate_left(root);
        }
    }

    unsafe fn min_node(mut node: *mut VmaDescriptor) -> *mut VmaDescriptor {
        while !(*node).rb_left.is_null() {
            node = (*node).rb_left;
        }
        node
    }

    unsafe fn remove_min(root: *mut VmaDescriptor) -> *mut VmaDescriptor {
        if (*root).rb_left.is_null() {
            return (*root).rb_right;
        }
        let mut r = root;
        (*r).rb_left = Self::remove_min((*r).rb_left);
        (*r).rb_height = 1 + Self::height((*r).rb_left).max(Self::height((*r).rb_right));
        let rr = &mut r as *mut *mut VmaDescriptor;
        Self::rebalance(&mut *rr);
        r
    }
}

/// What a fault of the kernel finds: the writes before are done, and those after are not.
#[inline(always)]
fn in_this_order() {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

impl Drop for VmaTree {
    fn drop(&mut self) {
        self.clear_owned();
    }
}

fn alloc_vma_descriptor(desc: VmaDescriptor) -> Option<*mut VmaDescriptor> {
    let layout = Layout::new::<VmaDescriptor>();
    let raw = unsafe { alloc(layout) as *mut VmaDescriptor };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is unique and large enough for VmaDescriptor.
    unsafe {
        raw.write(desc);
    }
    Some(raw)
}

fn free_vma_descriptor(ptr: *mut VmaDescriptor) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: ptr comes from Box::into_raw or alloc_vma_descriptor.
    unsafe {
        drop(Box::from_raw(ptr));
    }
}

unsafe fn drop_subtree(node: *mut VmaDescriptor) {
    if node.is_null() {
        return;
    }
    let left = (*node).rb_left;
    let right = (*node).rb_right;
    drop_subtree(left);
    drop_subtree(right);
    (*node).rb_left = core::ptr::null_mut();
    (*node).rb_right = core::ptr::null_mut();
    (*node).rb_height = 1;
    free_vma_descriptor(node);
}

// ─────────────────────────────────────────────────────────────────────────────
// IN-ORDER ITERATOR
// ─────────────────────────────────────────────────────────────────────────────

pub struct VmaTreeIter<'a> {
    stack: [*mut VmaDescriptor; 64],
    depth: usize,
    _marker: core::marker::PhantomData<&'a VmaDescriptor>,
}

impl<'a> VmaTreeIter<'a> {
    fn new(root: *mut VmaDescriptor, _stack: [*mut VmaDescriptor; 64], _depth: usize) -> Self {
        let mut iter = VmaTreeIter {
            stack: [core::ptr::null_mut(); 64],
            depth: 0,
            _marker: core::marker::PhantomData,
        };
        // Push down to the leftmost node
        let mut cur = root;
        while !cur.is_null() && iter.depth < 64 {
            iter.stack[iter.depth] = cur;
            iter.depth += 1;
            // SAFETY: cur is a valid VmaDescriptor.
            cur = unsafe { (*cur).rb_left };
        }
        iter
    }
}

impl<'a> Iterator for VmaTreeIter<'a> {
    type Item = &'a VmaDescriptor;

    fn next(&mut self) -> Option<Self::Item> {
        if self.depth == 0 {
            return None;
        }
        self.depth -= 1;
        let node = self.stack[self.depth];
        // SAFETY: node is a valid VmaDescriptor.
        let result = unsafe { &*node };
        // Push the right subtree
        let mut cur = unsafe { (*node).rb_right };
        while !cur.is_null() && self.depth < 64 {
            self.stack[self.depth] = cur;
            self.depth += 1;
            cur = unsafe { (*cur).rb_left };
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::descriptor::VmaBacking;
    use super::*;
    use crate::memory::core::PageFlags;
    use std::vec::Vec;

    fn area(start: u64, end: u64) -> *mut VmaDescriptor {
        let mut area = VmaDescriptor::new(VirtAddr::new(start), VirtAddr::new(end), VmaFlags::READ, PageFlags::USER, VmaBacking::Anonymous);
        area.file_offset = start * 3;
        Box::into_raw(Box::new(area))
    }

    fn all(tree: &VmaTree) -> Vec<(u64, u64)> {
        tree.iter().map(|area| (area.start.as_u64(), area.end.as_u64())).collect()
    }

    fn is_balanced(tree: &VmaTree) -> bool {
        // SAFETY: the areas of the tree.
        tree.iter().all(|area| unsafe {
            let (left, right) = (VmaTree::height(area.rb_left), VmaTree::height(area.rb_right));
            left.abs_diff(right) <= 1 && area.rb_height == 1 + left.max(right)
        })
    }

    /// Areas come and go. Each time, all the pointers of the tree say anything: it is made again from the list.
    #[test]
    fn a_tree_that_was_cut_is_made_again() {
        const P: u64 = 4096;
        let (mut tree, mut model) = (VmaTree::new(), std::collections::BTreeMap::new());
        let mut random = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
            random >> 7
        };
        for turn in 0..2000 {
            for _ in 0..next() % 8 {
                let start = next() % 300 * 4 * P;
                if next() % 3 == 0 {
                    let removed = tree.remove(VirtAddr::new(start));
                    assert_eq!(removed.is_some(), model.remove(&start).is_some());
                    // SAFETY: out of the tree, that had it.
                    removed.into_iter().for_each(|area| drop(unsafe { Box::from_raw(area) }));
                } else {
                    let new = area(start, start + (1 + next() % 4) * P);
                    // SAFETY: a new area.
                    let is_in = unsafe { tree.insert(new) };
                    assert_eq!(is_in, !model.contains_key(&start));
                    // SAFETY: the tree has not taken it, or it stays there.
                    unsafe { if is_in { model.insert(start, (*new).end.as_u64()) } else { drop(Box::from_raw(new)); None } };
                }
            }
            if turn % 3 == 0 {
                // SAFETY: those of the tree. Nothing follows these pointers before `mend`.
                let nodes: Vec<_> = tree.iter().map(|area| core::ptr::from_ref(area).cast_mut()).collect();
                for &node in &nodes {
                    let any = |at: u64| nodes[at as usize % nodes.len()];
                    // SAFETY: as above.
                    unsafe { ((*node).rb_left, (*node).rb_right, (*node).rb_height, (*node).previous_of_all) = (any(next()), any(next()), next() as i32, any(next())) };
                }
                tree.root = nodes.first().copied().unwrap_or(core::ptr::null_mut());
                tree.count = next() as usize;
                tree.mend();
            }
            assert_eq!(all(&tree), model.iter().map(|(&start, &end)| (start, end)).collect::<Vec<_>>());
            assert!(is_balanced(&tree) && tree.len() == model.len());
        }
        assert!(tree.len() > 50, "{}", tree.len());
    }

    /// The end of an area is there as another one, and the area was not cut yet.
    #[test]
    fn an_area_ends_where_the_next_one_starts() {
        let mut tree = VmaTree::new();
        // SAFETY: new areas.
        unsafe {
            assert!(tree.insert(area(0x1000, 0x9000)) && tree.insert(area(0x9000, 0xA000)));
            assert!(!tree.insert(Box::leak(Box::from_raw(area(0x8000, 0x9000)))));
            tree.insert_over(area(0x6000, 0x9000));
            tree.mend();
            assert_eq!(all(&tree), [(0x1000, 0x6000), (0x6000, 0x9000), (0x9000, 0xA000)]);
            // Twice, as for `mprotect` in the middle.
            tree.insert_over(area(0x5000, 0x6000));
            tree.insert_over(area(0x3000, 0x5000));
        }
        tree.mend();
        assert_eq!(all(&tree), [(0x1000, 0x3000), (0x3000, 0x5000), (0x5000, 0x6000), (0x6000, 0x9000), (0x9000, 0xA000)]);
        tree.mend();
        assert_eq!(tree.len(), 5);
        assert_eq!(tree.find(VirtAddr::new(0x3000)).map(|area| area.file_offset), Some(0x9000));
    }
}
