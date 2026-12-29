//! The memory of the machine, when a kernel has left a letter in it: what the letter needs is given to nobody.

use super::files::{walk, Item};
use super::letter::each_page;
use super::record::{each_memory, Kept};
use super::{place, tables};
use crate::exophoenix::spare;

const PAGE: u64 = 4096;

/// Looks for what was left, once the kernel knows what memory there is, and before anybody gets any. `is_free` says whether a page
/// is memory that nobody has yet: a letter with a page anywhere else is no letter. Returns whether there are pages to keep: from
/// then on, [`each_other`] goes around them.
pub fn keep(is_free: &dyn Fn(u64) -> bool) -> bool {
    let may_be = |page: u64| page.is_multiple_of(PAGE) && is_free(page);
    let were_files_left = spare::left() != 0;
    let has_files = keep_files(&may_be);
    if spare::left_programs() == 0 {
        return has_files;
    }
    if were_files_left && !has_files {
        // They would find older files than those that they have written.
        spare::leave_programs(0);
        return false;
    }
    if keep_programs(spare::left_programs(), &may_be) {
        return true;
    }
    // What was kept until then is for nobody.
    spare::leave_programs(0);
    place::forget_all();
    crate::arch::x86_64::terminal::debug_write("\n[ExoPhoenix] les programmes du noyau précédent sont abîmés : aucun n'est repris\n".as_bytes());
    keep_files(&may_be)
}

/// The letter of the programs, their tables, and all that these lead to. `false`: something of it cannot be believed.
fn keep_programs(first: u64, may_be: &dyn Fn(u64) -> bool) -> bool {
    let mut is_right = true;
    let is_whole = each_page(first, may_be, &mut |page| {
        // Not one that a file is in.
        is_right &= !place::is_kept(page);
        place::keep(page);
    });
    is_whole && is_right && each_memory(first, may_be, &mut |memory| match memory {
        Kept::Tables(root) => tables::keep(root, may_be),
        Kept::Page(page) => {
            // It has one use: no table leads to it.
            let is_right = may_be(page) && !place::is_kept(page);
            place::keep(page);
            is_right
        }
    })
}

/// The letter of the files, and the pages of their contents.
fn keep_files(may_be: &dyn Fn(u64) -> bool) -> bool {
    let first = spare::left();
    if first == 0 {
        return false;
    }
    let is_whole = walk(first, may_be, &mut |item| match item {
        Item::Block(_, Some((page, _))) => may_be(page),
        _ => true,
    });
    if !is_whole {
        spare::leave(0);
        crate::arch::x86_64::terminal::debug_write("\n[ExoPhoenix] ce que le noyau précédent a laissé est abîmé : rien n'en est pris\n".as_bytes());
        return false;
    }
    let is_same = each_page(first, may_be, &mut place::keep) && walk(first, may_be, &mut |item| {
        if let Item::Block(_, Some((page, _))) = item {
            place::keep(page);
        }
        true
    });
    debug_assert!(is_same, "the letter has changed while it was read");
    true
}

/// Gives each part of `start..end` that has no such page to `give`, and each of these pages to `tell`.
pub fn each_other(start: u64, end: u64, give: &mut dyn FnMut(u64, u64), tell: &mut dyn FnMut(u64)) {
    let mut from = start;
    for page in (start..end).step_by(PAGE as usize) {
        if place::is_kept(page) {
            if from < page {
                give(from, page);
            }
            tell(page);
            from = page + PAGE;
        }
    }
    if from < end {
        give(from, end);
    }
}
