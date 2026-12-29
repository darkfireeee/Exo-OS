//! The memory of the machine, when a kernel has left a letter in it: what the letter needs is given to nobody.

use super::files::{walk, Item};
use super::letter::each_page;
use super::place;
use crate::exophoenix::spare;

const PAGE: u64 = 4096;

/// Looks for a letter, once the kernel knows what memory there is, and before anybody gets any. `is_free` says whether a page is
/// memory that nobody has yet: a letter with a page anywhere else is no letter. Gives each of the pages that it needs to `tell`.
/// Returns whether there are some.
pub fn keep(is_free: &dyn Fn(u64) -> bool, tell: &mut dyn FnMut(u64)) -> bool {
    let first = spare::left();
    if first == 0 {
        return false;
    }
    let may_be = |page: u64| page.is_multiple_of(PAGE) && is_free(page);
    let is_whole = walk(first, &may_be, &mut |item| match item {
        Item::Block(_, Some((page, _))) => may_be(page),
        _ => true,
    });
    if !is_whole {
        spare::leave(0);
        crate::arch::x86_64::terminal::debug_write("\n[ExoPhoenix] ce que le noyau précédent a laissé est abîmé : rien n'en est pris\n".as_bytes());
        return false;
    }
    let mut keep = |page: u64| {
        if !place::is_kept(page) {
            place::keep(page);
            tell(page);
        }
    };
    let is_same = each_page(first, &may_be, &mut keep) && walk(first, &may_be, &mut |item| {
        if let Item::Block(_, Some((page, _))) = item {
            keep(page);
        }
        true
    });
    debug_assert!(is_same, "the letter has changed while it was read");
    true
}

/// Gives each part of `start..end` that has no such page to `give`.
pub fn each_other(start: u64, end: u64, give: &mut dyn FnMut(u64, u64)) {
    let mut from = start;
    for page in (start..end).step_by(PAGE as usize) {
        if place::is_kept(page) {
            if from < page {
                give(from, page);
            }
            from = page + PAGE;
        }
    }
    if from < end {
        give(from, end);
    }
}
