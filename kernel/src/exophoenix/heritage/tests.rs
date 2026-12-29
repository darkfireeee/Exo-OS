//! The letter, and the memory around it. What becomes of files is attacked in `fs/exofs/tests/test_save/left.rs`.

use alloc::vec::Vec;

use super::letter::{each_page, Reader, Writer};
use super::record::{
    blob_of, each_memory, pack, put_end, unpack, words_of as words_of_blob, Area, Channel, Ended, Ends, File, Handler, Kept, Object, Part, Program, Thread,
    ThreadAsAWhole,
};
use super::{files, memory, place, tables};
use crate::fs::exofs::core::BlobId;

const P: u64 = 4096;

/// The letter of this kernel, as for one that would leave now.
pub fn leave_files() -> Option<u64> {
    files::write().expect("nothing is lost").inspect(|&letter| super::spare::leave(letter))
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
    memory::keep(&|_| true)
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
    // Addresses that no other test has.
    let base = 1 << 60;
    let kept = [0, 3, 4, 9].map(|page| base + page * P);
    kept.into_iter().for_each(place::keep);
    let given = |start: u64, end: u64| {
        let mut given = Vec::new();
        let mut told = Vec::new();
        memory::each_other(base + start * P, base + end * P, &mut |from, to| given.push(((from - base) / P, (to - base) / P)), &mut |page| told.push(page));
        assert_eq!(told, kept.into_iter().filter(|page| (base + start * P..base + end * P).contains(page)).collect::<Vec<_>>());
        given
    };
    assert_eq!(given(0, 10), [(1, 3), (5, 9)]);
    assert_eq!(given(1, 3), [(1, 3)]);
    assert_eq!(given(3, 5), []);
    assert_eq!(given(5, 12), [(5, 9), (10, 12)]);
    assert!(kept.into_iter().all(place::is_somebodys) && !kept.into_iter().any(place::is_kept));
}

/// A program with `size` things of each kind, all of them different.
fn program(size: u64) -> Program {
    let mut next = size * 1000;
    let mut word = || {
        next += 1;
        next
    };
    let mut program = Program::default();
    program.process.pid = word();
    program.process.image = [word(), word(), word(), word()];
    program.process.root = word();
    program.groups = (0..size).map(|_| word()).collect();
    program.limits = (0..size).map(|_| word()).collect();
    program.handlers = (0..size).map(|_| Handler { signal: word(), restorer: word(), ..Handler::default() }).collect();
    program.folder = pack(&b"/home/user/somewhere"[..(size as usize).min(20)]);
    for _ in 0..size {
        let mut thread = Thread { tid: word(), ..Thread::default() };
        (thread.registers.rax, thread.registers.rflags) = (word(), word());
        let signals = (0..size % 4).map(|_| [word(), word(), word(), word(), word(), word()]).collect();
        program.threads.push(ThreadAsAWhole { thread, floating: (0..size * 3).map(|_| word()).collect(), signals });
    }
    program.areas = (0..size).map(|_| Area { start: word(), page_flags: word(), shows: word(), what: [word(), 0, 0, word()], ..Area::default() }).collect();
    program.alarms = (0..size).map(|_| [word(), word(), word(), word(), word()]).collect();
    program.given = (0..size).map(|_| word()).collect();
    program.files = (0..size).map(|_| File { number: word(), blob: [word(), word(), word(), word()], ..File::default() }).collect();
    program
}

fn letter_of(programs: &[Program]) -> u64 {
    let mut text = Writer::new().unwrap();
    programs.iter().for_each(|program| program.put(&mut text).unwrap());
    put_end(&mut text).unwrap();
    text.finish()
}

/// The words of a program, one after the other: two that are the same are the same program.
fn words_of(program: &Program) -> Vec<u64> {
    let letter = letter_of(core::slice::from_ref(program));
    let mut text = Reader::new(letter, &|_| true).unwrap();
    let words = core::iter::from_fn(|| text.next()).collect();
    throw_away(letter);
    words
}

/// The next part, that has to be a program.
fn next_program(text: &mut Reader) -> Program {
    match Part::read(text) {
        Some(Some(Part::Program(program))) => program,
        _ => panic!("no program there"),
    }
}

fn is_at_the_end(text: &mut Reader) -> bool {
    matches!(Part::read(text), Some(None))
}

#[test]
fn programs_are_read_as_they_were_written() {
    let programs: Vec<_> = [0, 1, 7, 40].map(program).into();
    let letter = letter_of(&programs);
    let mut text = Reader::new(letter, &|_| true).unwrap();
    for program in &programs {
        assert_eq!(words_of(&next_program(&mut text)), words_of(program));
    }
    assert!(is_at_the_end(&mut text));
    throw_away(letter);
}

/// All kinds of parts, with what the kernel that starts first looks for: the memory that they name.
#[test]
fn what_programs_share_is_read_as_it_was_written() {
    let programs = [3, 40].map(program);
    let pages: Vec<[u64; 2]> = (0..700).map(|i| [i * 3, (i + 1) * P]).collect();
    let (blob, peer) = (BlobId(core::array::from_fn(|i| i as u8 * 7)), BlobId([0xC5; 32]));
    let ended = Ended { pid: 77, ppid: 3, code: 0x8000_0009, is_told: 1, ..Ended::default() };
    let mut text = Writer::new().unwrap();
    Object { number: 5, pages: pages.clone() }.put(&mut text).unwrap();
    programs[0].put(&mut text).unwrap();
    ended.put(&mut text).unwrap();
    let ends = Ends { blob: words_of_blob(&blob), peer: words_of_blob(&peer), room: 9, user: 1000 };
    Channel { ends, bytes: pack(&[1, 2, 3]), socket: Vec::from([4; 600]) }.put(&mut text).unwrap();
    Channel::default().put(&mut text).unwrap();
    programs[1].put(&mut text).unwrap();
    put_end(&mut text).unwrap();
    let letter = text.finish();

    let mut text = Reader::new(letter, &|_| true).unwrap();
    assert!(matches!(Part::read(&mut text), Some(Some(Part::Object(object))) if object.number == 5 && object.pages == pages));
    assert_eq!(words_of(&next_program(&mut text)), words_of(&programs[0]));
    assert!(matches!(Part::read(&mut text), Some(Some(Part::Ended(there))) if (there.pid, there.ppid, there.code, there.is_told) == (77, 3, 0x8000_0009, 1)));
    let Some(Some(Part::Channel(channel))) = Part::read(&mut text) else { panic!("no channel there") };
    assert!(blob_of(&channel.ends.blob) == blob && blob_of(&channel.ends.peer) == peer && (channel.ends.room, channel.ends.user) == (9, 1000));
    assert!(unpack(&channel.bytes) == Some(Vec::from([1, 2, 3])) && channel.socket == [4; 600]);
    assert!(matches!(Part::read(&mut text), Some(Some(Part::Channel(channel))) if channel.bytes.is_empty() && channel.socket.is_empty()));
    assert_eq!(words_of(&next_program(&mut text)), words_of(&programs[1]));
    assert!(is_at_the_end(&mut text));

    let (mut roots, mut found) = (Vec::new(), Vec::new());
    let see = &mut |memory| {
        match memory {
            Kept::Tables(root) => roots.push(root),
            Kept::Page(page) => found.push(page),
        }
        true
    };
    assert!(each_memory(letter, &|_| true, see));
    assert_eq!(roots, programs.each_ref().map(|program| program.process.root));
    assert_eq!(found, pages.iter().map(|page| page[1]).collect::<Vec<_>>());
    assert!(!each_memory(letter, &|_| true, &mut |memory| !matches!(memory, Kept::Tables(root) if root == programs[1].process.root)));
    assert!(!each_memory(letter, &|_| true, &mut |memory| !matches!(memory, Kept::Page(page) if page == 600 * P)));
    throw_away(letter);
}

#[test]
fn one_that_there_was_no_room_for_leaves_nothing() {
    // It is cut anywhere, on the first page or on another one.
    for before in [0, 1, 7, 40] {
        let (first, last) = (program(before), program(3));
        let mut text = Writer::new().unwrap();
        first.put(&mut text).unwrap();
        let mark = text.mark();
        program(60).put(&mut text).unwrap();
        text.back_to(mark);
        last.put(&mut text).unwrap();
        put_end(&mut text).unwrap();
        let letter = text.finish();
        let mut text = Reader::new(letter, &|_| true).unwrap();
        for wanted in [&first, &last] {
            assert_eq!(words_of(&next_program(&mut text)), words_of(wanted), "{before}");
        }
        assert!(is_at_the_end(&mut text));
        throw_away(letter);
    }
}

#[test]
fn a_letter_without_an_end_is_not_believed() {
    let letter = write(300);
    assert!(Part::read(&mut Reader::new(letter, &|_| true).unwrap()).is_none());
    assert!(!each_memory(letter, &|_| true, &mut |_| true));
    throw_away(letter);
    let mut text = Writer::new().unwrap();
    program(2).put(&mut text).unwrap();
    let letter = text.finish();
    assert!(!each_memory(letter, &|_| true, &mut |_| true));
    throw_away(letter);
}

/// A list that is longer than any that is believed is not written: the whole letter would be refused.
#[test]
fn a_list_without_end_is_not_written() {
    let mut text = Writer::new().unwrap();
    let mark = text.mark();
    assert!(Object { number: 1, pages: Vec::from_iter((0..=1 << 20).map(|i| [i, P])) }.put(&mut text).is_none());
    text.back_to(mark);
    put_end(&mut text).unwrap();
    let letter = text.finish();
    assert!(is_at_the_end(&mut Reader::new(letter, &|_| true).unwrap()));
    throw_away(letter);
}

#[test]
fn bytes_of_any_length_are_kept() {
    for size in 0..40u8 {
        let bytes: Vec<u8> = (0..size).map(|i| i ^ 0xA5).collect();
        assert_eq!(unpack(&pack(&bytes)), Some(bytes));
    }
    assert!(unpack(&[]).is_none() && unpack(&[9, 0]).is_none() && unpack(&[u64::MAX, 0]).is_none());
}

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const HUGE: u64 = 1 << 7;

fn new_page() -> u64 {
    let page = place::take().unwrap();
    // SAFETY: a page that only this test has.
    unsafe { place::at(page).write([0; 512]) };
    page
}

fn set(table: u64, at: usize, entry: u64) {
    // SAFETY: as above.
    unsafe { place::at(table).cast::<u64>().add(at).write(entry) };
}

/// Tables that lead to `pages`: the top one, then the three others.
fn tables_to(pages: &[(u64, u64)]) -> [u64; 4] {
    let tables = [(); 4].map(|()| new_page());
    (0..3).for_each(|level| set(tables[level], 5, tables[level + 1] | PRESENT | WRITABLE | USER));
    pages.iter().enumerate().for_each(|(at, (page, flags))| set(tables[3], at, page | flags));
    tables
}

/// Whether a kernel that starts believes these two programs. What it has kept is given back.
fn are_kept(roots: [u64; 2]) -> bool {
    let is_right = roots.into_iter().all(|root| tables::keep(root, &|_| true));
    place::forget_all();
    is_right
}

#[test]
fn tables_that_lead_to_what_belongs_to_another_are_refused() {
    let [mine, his, shared] = [(); 3].map(|()| new_page());
    let (own, seen) = (PRESENT | USER | WRITABLE, PRESENT | USER);
    let a = tables_to(&[(mine, own), (shared, seen)]);
    let b = tables_to(&[(his, own), (shared, seen)]);
    let roots = [a[0], b[0]];
    assert!(are_kept(roots));

    // One entry of the second program at a time leads somewhere else.
    let wrong = [
        ("writes in the memory of another", mine | own),
        ("reads the memory of another", mine | seen),
        ("writes in what is shared", shared | own),
        ("has its own table", b[3] | own),
        ("reads its own table", b[3] | seen),
        ("has the table of another", a[2] | own),
        ("has its top table", b[0] | own),
        ("has the same page twice, to write", his | own),
    ];
    for (what, entry) in wrong {
        set(b[3], 9, entry);
        assert!(!are_kept(roots), "one that {what}");
        assert!(!are_kept([b[0], a[0]]), "one that {what}, when it comes first");
    }
    set(b[3], 9, 0);
    assert!(are_kept(roots));

    // Memory that is not there, or that somebody has.
    assert!(!roots.into_iter().all(|root| tables::keep(root, &|page| page != mine)));
    place::forget_all();

    // Its tables are those of another, or lead back to themselves, or are pages of 2 MiB.
    for (what, entry) in [("another", a[3] | own), ("itself", b[2] | own), ("a large page", (1 << 21) | own | HUGE)] {
        set(b[2], 6, entry);
        assert!(!are_kept(roots), "a table that is {what}");
    }
    set(b[2], 6, 0);
    assert!(are_kept(roots));
    a.into_iter().chain(b).chain([mine, his, shared]).for_each(place::give_back);
}

/// A page of an object is that of nobody else: neither of a program, to write in it as in its own, nor of another object.
#[test]
fn a_page_that_programs_share_has_no_other_use() {
    let [mine, common, other] = [(); 3].map(|()| new_page());
    let own = PRESENT | USER | WRITABLE;
    let believes = |entry: u64, pages: &[u64]| {
        let tables = tables_to(&[(mine, own), (entry, own)]);
        let mut text = Writer::new().unwrap();
        for (number, &page) in pages.iter().enumerate() {
            Object { number: number as u64, pages: Vec::from([[7, page]]) }.put(&mut text).unwrap();
        }
        let mut program = program(1);
        program.process.root = tables[0];
        program.put(&mut text).unwrap();
        put_end(&mut text).unwrap();
        let letter = text.finish();
        super::spare::leave_programs(letter);
        let is_right = next_kernel_starts();
        place::forget_all();
        super::spare::leave_programs(0);
        throw_away(letter);
        tables.into_iter().for_each(place::give_back);
        is_right
    };
    assert!(believes(other, &[common]));
    assert!(!believes(common, &[common]));
    assert!(!believes(other, &[common, common]));
    [mine, common, other].into_iter().for_each(place::give_back);
}
