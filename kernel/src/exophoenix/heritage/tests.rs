//! The letter, and the memory around it. What becomes of files is attacked in `fs/exofs/tests/test_save/left.rs`.

use alloc::vec::Vec;

use super::letter::{each_page, Reader, Writer};
use super::{files, memory, place};

/// The letter of this kernel, as for one that would leave now.
pub fn leave_files() -> Option<u64> {
    files::write().inspect(|&letter| super::spare::leave(letter))
}

/// The pages of the letter, then those that it names.
pub fn pages_of(letter: u64) -> (Vec<u64>, Vec<u64>) {
    let (mut own, mut named) = (Vec::new(), Vec::new());
    assert!(each_page(letter, &|_| true, &mut |page| own.push(page)));
    assert!(files::walk(letter, &|_| true, &mut |item| {
        if let files::Item::Block(_, Some((page, _))) = item {
            named.push(page);
        }
        true
    }));
    (own, named)
}

/// Damages one bit of this page, or repairs it.
pub fn flip(page: u64, bit: usize) {
    // SAFETY: a page of a letter, that only this test uses.
    unsafe { *place::at(page).cast::<u64>().add(bit / 64) ^= 1 << (bit % 64) };
}

/// As the next kernel does when it starts. `false`: there is nothing that it believes.
pub fn next_kernel_starts() -> bool {
    memory::keep(&|_| true, &mut |_| ())
}

fn write(words: u64) -> u64 {
    let mut text = Writer::new().unwrap();
    (0..words).for_each(|word| text.put(word * 3).unwrap());
    text.finish()
}

fn read(letter: u64, words: u64) -> Option<Vec<u64>> {
    let mut text = Reader::new(letter, &|_| true)?;
    (0..words).map(|_| text.next()).collect()
}

fn throw_away(letter: u64) {
    let mut pages = Vec::new();
    each_page(letter, &|_| true, &mut |page| pages.push(page));
    pages.into_iter().for_each(place::give_back);
}

#[test]
fn a_letter_of_any_length_is_read_as_it_was_written() {
    // Around the end of a page, that has 510 words.
    for words in [0, 1, 509, 510, 511, 1019, 1020, 1021, 5000] {
        let letter = write(words);
        assert_eq!(read(letter, words), Some((0..words).map(|word| word * 3).collect()), "{words}");
        throw_away(letter);
    }
}

#[test]
fn a_letter_that_was_changed_anywhere_is_not_believed() {
    const WORDS: u64 = 1100;
    let letter = write(WORDS);
    let (pages, _) = {
        let mut pages = Vec::new();
        assert!(each_page(letter, &|_| true, &mut |page| pages.push(page)));
        (pages, ())
    };
    assert_eq!(pages.len(), 3);
    for &page in &pages {
        for bit in (0..512 * 64).step_by(61) {
            flip(page, bit);
            assert_eq!(read(letter, WORDS), None, "{bit}");
            flip(page, bit);
        }
    }
    assert!(read(letter, WORDS).is_some());
    // A page that is not where one can be, or not one.
    assert!(!each_page(letter, &|page| page != pages[1], &mut |_| ()));
    assert!(Reader::new(letter + 8, &|_| true).is_none() && Reader::new(0, &|_| true).is_none());
    // The pages in another order: each of them is right, and the whole is not.
    assert!(Reader::new(pages[1], &|_| true).is_none());
    throw_away(letter);
}

#[test]
fn what_is_kept_is_given_to_nobody() {
    const P: u64 = 4096;
    // Addresses that no other test has.
    let base = 1 << 60;
    let kept = [0, 3, 4, 9].map(|page| base + page * P);
    kept.into_iter().for_each(place::keep);
    let given = |start: u64, end: u64| {
        let mut given = Vec::new();
        memory::each_other(base + start * P, base + end * P, &mut |from, to| given.push(((from - base) / P, (to - base) / P)));
        given
    };
    assert_eq!(given(0, 10), [(1, 3), (5, 9)]);
    assert_eq!(given(1, 3), [(1, 3)]);
    assert_eq!(given(3, 5), []);
    assert_eq!(given(5, 12), [(5, 9), (10, 12)]);
    assert!(kept.into_iter().all(place::is_somebodys) && !kept.into_iter().any(place::is_kept));
}
