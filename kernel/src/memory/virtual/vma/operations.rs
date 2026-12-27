//! Free places between the areas of an address space.

use super::tree::VmaTree;
use crate::memory::core::{VirtAddr, PAGE_SIZE};

/// Searches for an available gap in the tree for a VMA of `size` bytes.
///
/// Strategy: first-fit starting from `hint_start`, then from `min_addr`
/// if not found.
pub fn find_gap(
    tree: &VmaTree,
    size: usize,
    hint_start: VirtAddr,
    min_addr: VirtAddr,
    max_addr: VirtAddr,
) -> Option<VirtAddr> {
    let aligned_size = (size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);

    // Clamp hint
    let start_hint =
        if hint_start.as_u64() >= min_addr.as_u64() && hint_start.as_u64() < max_addr.as_u64() {
            hint_start
        } else {
            min_addr
        };

    // Try starting from hint
    if let Some(addr) = scan_gap(tree, start_hint, max_addr, aligned_size) {
        return Some(addr);
    }
    // Try from min_addr
    if start_hint.as_u64() > min_addr.as_u64() {
        return scan_gap(tree, min_addr, start_hint, aligned_size);
    }
    None
}

fn scan_gap(tree: &VmaTree, from: VirtAddr, to: VirtAddr, size: usize) -> Option<VirtAddr> {
    let mut cursor = align_up_addr(from, PAGE_SIZE);
    for vma in tree.iter() {
        // Gap between cursor and start of this VMA
        if vma.start.as_u64() > cursor.as_u64() {
            let gap = (vma.start.as_u64() - cursor.as_u64()) as usize;
            if gap >= size && cursor.as_u64() + size as u64 <= to.as_u64() {
                return Some(cursor);
            }
        }
        // Advance past end of this VMA
        if vma.end.as_u64() > cursor.as_u64() {
            cursor = VirtAddr::new(vma.end.as_u64());
        }
    }
    // Gap after all VMAs
    if cursor.as_u64() + size as u64 <= to.as_u64() {
        return Some(cursor);
    }
    None
}

fn align_up_addr(addr: VirtAddr, align: usize) -> VirtAddr {
    VirtAddr::new((addr.as_u64() + align as u64 - 1) & !(align as u64 - 1))
}
