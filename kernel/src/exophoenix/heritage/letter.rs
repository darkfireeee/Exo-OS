//! The letter itself: words, on pages that lead one to the next.
//!
//! The first word of a page is the address of the next one, 0 for the last. The second one is its seal, of all the others and
//! of its number: a page that is damaged, that is missing, or that comes twice, is known before anything of it is believed.

use super::place::{self, sum, WORDS};

const NEXT: usize = 0;
const SEAL: usize = 1;
const TEXT: usize = 2;

/// # Safety
/// There is memory at `page`, that nobody changes meanwhile.
unsafe fn seal(page: u64, number: u64) -> u64 {
    let words = place::at(page).cast::<u64>();
    // SAFETY: caller's contract.
    sum(number, (0..WORDS).filter(|&i| i != SEAL).map(|i| unsafe { words.add(i).read_volatile() }))
}

pub struct Writer {
    first: u64,
    page: u64,
    number: u64,
    used: usize,
}

impl Writer {
    pub fn new() -> Option<Self> {
        let first = Self::blank()?;
        Some(Self { first, page: first, number: 0, used: TEXT })
    }

    fn blank() -> Option<u64> {
        let page = place::take()?;
        // SAFETY: a page that nobody else has.
        unsafe { place::at(page).write([0; WORDS]) };
        Some(page)
    }

    /// `None` if there is no memory.
    pub fn put(&mut self, word: u64) -> Option<()> {
        if self.used == WORDS {
            let next = Self::blank()?;
            // SAFETY: the page of this writer.
            unsafe { place::at(self.page).cast::<u64>().add(NEXT).write(next) };
            self.close();
            (self.page, self.used) = (next, TEXT);
            self.number += 1;
        }
        // SAFETY: the page of this writer, and one of its words.
        unsafe { place::at(self.page).cast::<u64>().add(self.used).write(word) };
        self.used += 1;
        Some(())
    }

    fn close(&mut self) {
        // SAFETY: the page of this writer.
        unsafe { place::at(self.page).cast::<u64>().add(SEAL).write(seal(self.page, self.number)) };
    }

    /// Where it is now, for [`Self::back_to`].
    pub fn mark(&self) -> (u64, u64, usize) {
        (self.page, self.number, self.used)
    }

    /// What was written since is written over. The pages that it had are lost until the next start.
    pub fn back_to(&mut self, mark: (u64, u64, usize)) {
        (self.page, self.number, self.used) = mark;
        // SAFETY: the page of this writer: it is the last one again.
        unsafe {
            let words = place::at(self.page).cast::<u64>();
            words.add(NEXT).write(0);
            words.add(self.used).write_bytes(0, WORDS - self.used);
        }
    }

    /// The address of the letter.
    pub fn finish(mut self) -> u64 {
        self.close();
        self.first
    }
}

pub struct Reader<'a> {
    page: u64,
    number: u64,
    used: usize,
    /// Whether there may be a page of the letter there.
    may_be: &'a dyn Fn(u64) -> bool,
}

impl<'a> Reader<'a> {
    /// `None` if there is no letter there that can be believed.
    pub fn new(first: u64, may_be: &'a dyn Fn(u64) -> bool) -> Option<Self> {
        let reader = Self { page: first, number: 0, used: TEXT, may_be };
        reader.is_whole().then_some(reader)
    }

    fn is_whole(&self) -> bool {
        let is_a_page = self.page != 0 && self.page.is_multiple_of(4096) && (self.may_be)(self.page);
        // SAFETY: there is memory there, that is kept for the letter.
        is_a_page && unsafe { place::at(self.page).cast::<u64>().add(SEAL).read() == seal(self.page, self.number) }
    }

    fn word(&self, at: usize) -> u64 {
        // SAFETY: a page of the letter ([`Self::is_whole`]).
        unsafe { place::at(self.page).cast::<u64>().add(at).read() }
    }

    /// Goes to the next page. `false` after the last one, or if the next one cannot be believed.
    fn turn(&mut self) -> bool {
        (self.page, self.number, self.used) = (self.word(NEXT), self.number + 1, TEXT);
        self.is_whole()
    }

    pub fn next(&mut self) -> Option<u64> {
        if self.used == WORDS && !self.turn() {
            return None;
        }
        self.used += 1;
        Some(self.word(self.used - 1))
    }
}

/// Gives each page of the letter to `see`. `false` if one of them cannot be believed.
pub fn each_page(first: u64, may_be: &dyn Fn(u64) -> bool, see: &mut dyn FnMut(u64)) -> bool {
    let Some(mut reader) = Reader::new(first, may_be) else { return false };
    loop {
        // What follows is read first: `see` may give the page to somebody.
        let (page, is_last) = (reader.page, reader.word(NEXT) == 0);
        let is_right = is_last || reader.turn();
        see(page);
        if is_last || !is_right {
            return is_right;
        }
    }
}
