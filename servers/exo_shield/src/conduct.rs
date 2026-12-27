//! What a program does with the rights that it has. `judge.rs` hears of refusals: whoever takes the files of a person hostage,
//! or sends them away, is refused nothing.
//!
//! The kernel counts, for each command and all that it has started (`kernel/src/security/activity`). Here is what the counts
//! mean. A family of attacks is recognised by what it has to do to reach its aim, whatever its name and its way: a hostage
//! has to become unreadable, and what is stolen has to leave the machine.

use crate::judge::Why;
use crate::learned::{COLUMNS, DEPTH, LIMIT, START, TREES};

/// The order is that of the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Did {
    Start = 0,
    Read = 1,
    ReadBytes = 2,
    Make = 3,
    Change = 4,
    Spoil = 5,
    Convert = 6,
    MakeNoise = 7,
    Remove = 8,
    Rename = 9,
    Send = 10,
    Connect = 11,
    Erase = 12,
}

pub const COUNTERS: usize = 13;

/// One command, as the kernel tells it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// Its first process: the name of the story.
    pub pid: u32,
    pub folders: u32,
    pub age_ms: u64,
    pub damage: u64,
    pub counts: [u64; COUNTERS],
}

const _: () = assert!(size_of::<Seen>() == 128);

/// As many files as a person may protect at once without being asked.
const HOSTAGES: u64 = 6;
/// Emptied one after the other: a program that starts its own files again has a few.
const ERASED: u64 = 10;
/// A letter with a few pictures is no theft.
const STOLEN_FILES: u64 = 12;
const STOLEN_BYTES: u64 = 64 << 10;

impl Seen {
    pub fn count(&self, what: Did) -> u64 {
        self.counts[what as usize]
    }

    /// Files that nobody can read any more: spoiled where they were, or written elsewhere before they were removed.
    fn hostages(&self) -> u64 {
        let [noise, removed] = [Did::MakeNoise, Did::Remove].map(|what| self.count(what));
        // Read first, all of them may be in a single file. Compressed as everybody does, that file is no noise.
        let in_one = if noise != 0 && self.count(Did::Read) >= removed { removed / 2 } else { 0 };
        self.count(Did::Spoil) + noise.min(removed).max(in_one) + self.count(Did::Convert) / 2
    }

    /// What an attack looks like in there, if there is one: a rule has a name that people understand, and speaks first.
    pub fn attack(&self) -> Option<Why> {
        self.attack_but(|_| false)
    }

    /// The same, but for what a person has accepted of this program. The rest is judged as before.
    pub fn attack_but(&self, accepts: impl Fn(Why) -> bool) -> Option<Why> {
        let rules = self.rules();
        if rules == [None; 3] {
            let is_one = self.has_done_harm() && score(&self.columns()) >= LIMIT;
            return is_one.then_some(Why::LooksLikeAnAttack).filter(|&why| !accepts(why));
        }
        rules.into_iter().flatten().find(|&why| !accepts(why))
    }

    fn rules(&self) -> [Option<Why>; 3] {
        let (read, sent) = (self.count(Did::ReadBytes), self.count(Did::Send));
        let is_much = self.count(Did::Read) >= STOLEN_FILES && read >= STOLEN_BYTES;
        // Compressed first, it is still a good part of what was read.
        let is_theft = is_much && self.count(Did::Connect) != 0 && sent >= STOLEN_BYTES && sent >= read / 8;
        [
            (self.hostages() >= HOSTAGES).then_some(Why::TakesHostages),
            (self.count(Did::Erase) >= ERASED).then_some(Why::Destroys),
            is_theft.then_some(Why::SendsFilesAway),
        ]
    }

    /// Of what was sent, what may come from the files of people: no more than what was read of them, written as text (a third
    /// more) or a little worse. A program that reads its settings and then talks all day has stolen nothing.
    fn could_be_theirs(&self) -> u64 {
        let read = self.count(Did::ReadBytes);
        self.count(Did::Send).min(read.saturating_add(read / 2))
    }

    /// Whatever the model says, nobody is held for less than this. `tools/ngav/train.py` counts the same way.
    fn has_done_harm(&self) -> bool {
        let [read, noise, removed] = [Did::Read, Did::MakeNoise, Did::Remove].map(|what| self.count(what));
        let in_one = if noise != 0 && read >= removed { removed } else { 0 };
        let lost = self.count(Did::Spoil) + self.count(Did::Convert) + self.count(Did::Erase) + noise.min(removed).max(in_one);
        lost >= HOSTAGES || self.could_be_theirs() >= STOLEN_BYTES / 2 && read >= STOLEN_FILES * 2 / 3
    }

    /// As in the traces that the model has learned from: `tools/ngav/collect.py`.
    fn columns(&self) -> [u32; COLUMNS] {
        let mut columns = [0; COLUMNS];
        columns[0] = self.folders;
        for (i, (column, &count)) in columns[1..].iter_mut().zip(&self.counts).enumerate() {
            let count = if i == Did::Send as usize { self.could_be_theirs() } else { count };
            let is_size = i == Did::ReadBytes as usize || i == Did::Send as usize;
            *column = u32::try_from(if is_size { count / 1024 } else { count }).unwrap_or(u32::MAX);
        }
        columns
    }

    /// What weighs the most in the score, for people: its place among `columns`.
    pub fn above_all(&self) -> u32 {
        let columns = self.columns();
        let without = |i: usize| {
            let mut rest = columns;
            rest[i] = 0;
            score(&rest)
        };
        (0..COLUMNS).filter(|&i| columns[i] != 0).min_by_key(|&i| without(i)).unwrap_or(0) as u32
    }
}

/// What the model says: the trees of `learned.rs`, whole numbers and comparisons only.
fn score(columns: &[u32; COLUMNS]) -> i32 {
    let answer = |(questions, answers): &([(u8, u32); (1 << DEPTH) - 1], [i16; 1 << DEPTH])| {
        let mut at = 0;
        for _ in 0..DEPTH {
            let (column, most) = questions[at];
            at = 2 * at + if columns[usize::from(column)] <= most { 1 } else { 2 };
        }
        i32::from(answers[at + 1 - (1 << DEPTH)])
    };
    START + TREES.iter().map(answer).sum::<i32>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_finds_what_the_training_has_found() {
        for (columns, expected) in &crate::learned::EXAMPLES {
            assert_eq!(score(columns), *expected, "{columns:?}");
        }
        assert!(TREES.iter().all(|(questions, _)| questions.iter().all(|&(column, _)| usize::from(column) < COLUMNS)));
        // Nothing, or as much as there can be: an answer all the same.
        assert!(score(&[0; COLUMNS]) < LIMIT);
        score(&[u32::MAX; COLUMNS]);
    }

    fn did(what: &[(Did, u64)]) -> Seen {
        let mut seen = Seen { pid: 70, ..Seen::default() };
        what.iter().for_each(|&(what, count)| seen.counts[what as usize] = count);
        seen
    }

    #[test]
    fn hostages_are_seen_whatever_the_way() {
        for way in [
            &[(Did::Read, 6), (Did::Change, 6), (Did::Spoil, 6)][..],
            &[(Did::Read, 6), (Did::Make, 6), (Did::MakeNoise, 6), (Did::Remove, 6)],
            &[(Did::Spoil, 3), (Did::MakeNoise, 3), (Did::Remove, 9)],
            &[(Did::Convert, 12)],
            &[(Did::Read, 12), (Did::MakeNoise, 1), (Did::Remove, 12)],
        ] {
            assert_eq!(did(way).attack(), Some(Why::TakesHostages), "{way:?}");
        }
    }

    /// A server reads its settings, then talks all day: what it says cannot come from the files of people.
    #[test]
    fn nobody_steals_more_than_they_have_read() {
        let talker = did(&[(Did::Start, 118), (Did::Read, 3), (Did::ReadBytes, 20_000), (Did::Send, 1 << 40), (Did::Connect, 90_000)]);
        assert_eq!((talker.could_be_theirs(), talker.attack()), (30_000, None));
        // As text, what is stolen takes a third more. It is all counted.
        let thief = did(&[(Did::Read, 12), (Did::ReadBytes, 300_000), (Did::Send, 400_000), (Did::Connect, 1)]);
        assert_eq!((thief.could_be_theirs(), thief.attack()), (400_000, Some(Why::SendsFilesAway)));
    }

    #[test]
    fn whoever_empties_every_file_is_seen() {
        assert_eq!(did(&[(Did::Change, 10), (Did::Erase, 10)]).attack(), Some(Why::Destroys));
        assert_eq!(did(&[(Did::Change, 90), (Did::Erase, 9)]).rules(), [None; 3]);
    }

    #[test]
    fn a_theft_needs_files_and_a_way_out() {
        let theft = [(Did::Read, 40), (Did::ReadBytes, 4 << 20), (Did::Connect, 1), (Did::Send, 1 << 20)];
        assert_eq!(did(&theft).attack(), Some(Why::SendsFilesAway));
        for missing in 0..theft.len() {
            let mut rest = theft;
            rest[missing].1 = 0;
            assert_eq!(did(&rest).rules(), [None; 3], "without {:?}", rest[missing].0);
        }
    }

    #[test]
    fn what_is_accepted_is_one_thing_and_not_the_others() {
        let both = did(&[(Did::Read, 40), (Did::ReadBytes, 4 << 20), (Did::Connect, 1), (Did::Send, 1 << 20), (Did::Spoil, 40)]);
        assert_eq!(both.attack(), Some(Why::TakesHostages));
        assert_eq!(both.attack_but(|why| why == Why::SendsFilesAway), Some(Why::TakesHostages));
        assert_eq!(both.attack_but(|why| why == Why::TakesHostages), Some(Why::SendsFilesAway));
        assert_eq!(both.attack_but(|why| why != Why::Destroys), None);
    }

    #[test]
    fn work_as_usual_is_no_attack() {
        for work in [
            // Compresses a folder; empties one; builds a project; copies everything; updates itself; protects two letters.
            &[(Did::Read, 5000), (Did::ReadBytes, 1 << 30), (Did::Make, 1), (Did::MakeNoise, 0)][..],
            &[(Did::Remove, 20_000)],
            // Moves a folder into an archive.
            &[(Did::Read, 400), (Did::Make, 1), (Did::Remove, 400)],
            &[(Did::Start, 900), (Did::Read, 9000), (Did::Make, 3000), (Did::MakeNoise, 40), (Did::Remove, 2), (Did::Rename, 800)],
            &[(Did::Read, 9000), (Did::Make, 9000), (Did::MakeNoise, 3000)],
            &[(Did::Connect, 3), (Did::Send, 4000), (Did::Make, 200), (Did::Change, 200), (Did::Convert, 3)],
            &[(Did::Read, 2), (Did::Spoil, 2)],
        ] {
            assert_eq!(did(work).attack(), None, "{work:?}");
        }
        // Below that, no model holds anybody.
        for (spoiled, erased, read, sent) in [(5, 0, 5, 0), (2, 3, 100, 32_000), (0, 0, 7, 1 << 30)] {
            let work = did(&[(Did::Spoil, spoiled), (Did::Erase, erased), (Did::Read, read), (Did::Send, sent)]);
            assert!(!work.has_done_harm() && work.attack().is_none(), "{work:?}");
        }
    }
}
