//! What a program does with the rights that it has. `judge.rs` hears of refusals: whoever takes the files of a person hostage,
//! or sends them away, is refused nothing.
//!
//! The kernel counts, for each command and all that it has started (`kernel/src/security/activity`). Here is what the counts
//! mean. A family of attacks is recognised by what it has to do to reach its aim, whatever its name and its way: a hostage
//! has to become unreadable, and what is stolen has to leave the machine.

use crate::judge::Why;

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

    /// What an attack looks like in there, if there is one.
    pub fn attack(&self) -> Option<Why> {
        if self.hostages() >= HOSTAGES {
            return Some(Why::TakesHostages);
        }
        if self.count(Did::Erase) >= ERASED {
            return Some(Why::Destroys);
        }
        let (read, sent) = (self.count(Did::ReadBytes), self.count(Did::Send));
        let is_much = self.count(Did::Read) >= STOLEN_FILES && read >= STOLEN_BYTES;
        // Compressed first, it is still a good part of what was read.
        if is_much && self.count(Did::Connect) != 0 && sent >= STOLEN_BYTES && sent >= read / 8 {
            return Some(Why::SendsFilesAway);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn whoever_empties_every_file_is_seen() {
        assert_eq!(did(&[(Did::Change, 10), (Did::Erase, 10)]).attack(), Some(Why::Destroys));
        assert_eq!(did(&[(Did::Change, 90), (Did::Erase, 9)]).attack(), None);
    }

    #[test]
    fn a_theft_needs_files_and_a_way_out() {
        let theft = [(Did::Read, 40), (Did::ReadBytes, 4 << 20), (Did::Connect, 1), (Did::Send, 1 << 20)];
        assert_eq!(did(&theft).attack(), Some(Why::SendsFilesAway));
        for missing in 0..theft.len() {
            let mut rest = theft;
            rest[missing].1 = 0;
            assert_eq!(did(&rest).attack(), None, "without {:?}", rest[missing].0);
        }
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
    }
}
