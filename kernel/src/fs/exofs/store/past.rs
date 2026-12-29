//! Former versions of the files, that nobody can remove before their date.
//!
//! Now and then the store makes a point: everything as it is on the disk at this instant. A point costs nothing by itself. From
//! then on, what a save replaces, or a program removes, stays on the disk if a point still sees it: the blocks do not
//! become free, and the record of the content is kept with them. When the date of a point has come, what only it was seeing
//! goes.
//!
//! Points are numbered from 1. What was saved while there were `since` of them is seen by the ones after `since`, up to the
//! last one that was there when it was replaced (`died`). Each block tells when it was written ([`Place::born`]), so that what a
//! content shares with its former version is never freed under it.
//!
//! The date of a point is told by a clock that only this store has: the time that it was in use. Nobody can set it, and
//! a point lives longer than its date if the machine was off, never shorter. There is no way to remove a point, for any
//! program, nor for this kernel.
//!
//! [`Place::born`]: super::format::Place

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::engine::{record_size, Content, RIGHTS_SIZE};
use super::format::{Place, Record, Run, PLACES_AT_ONCE};
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::syscall::attributes::Attributes;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    /// For people: seconds since 1970.
    pub made: u64,
    /// By the clock of the store, in seconds: when it was made, and from when on it may go.
    pub at: u64,
    pub until: u64,
}

/// All that is only there for the points.
#[derive(Default)]
pub(super) struct Past {
    points: BTreeMap<u32, Point>,
    /// Number of the last point that was made, whether it is still there or not.
    pub last: u32,
    /// What was replaced or removed while `last` was the number that comes with it.
    contents: BTreeMap<(BlobId, u32), Content>,
    /// The same for the rights, with their `since`.
    rights: BTreeMap<(BlobId, u32), (u32, Attributes)>,
    /// Blocks that nothing uses any more but the points, by `born` and `died`.
    blocks: BTreeMap<(u32, u32), Vec<Run>>,
    /// How many of them there are.
    pub count: u64,
    /// Whether something was saved since the last point.
    pub is_other: bool,
}

impl Past {
    /// Whether a point sees what was there from `since` to `died`.
    pub fn sees(&self, since: u32, died: u32) -> bool {
        since < died && self.points.range(since + 1..=died).next().is_some()
    }

    pub fn points(&self) -> impl Iterator<Item = (u32, Point)> + '_ {
        self.points.iter().map(|(&number, &point)| (number, point))
    }

    pub fn has(&self, point: u32) -> bool {
        self.points.contains_key(&point)
    }

    /// `most` former contents from `from` on, in order.
    pub fn contents(&self, from: (BlobId, u32), most: usize) -> Vec<((BlobId, u32), Content)> {
        self.contents.range(from..).take(most).map(|(key, content)| (*key, content.clone())).collect()
    }

    /// The same for the rights.
    pub fn rights(&self, from: (BlobId, u32), most: usize) -> Vec<((BlobId, u32), (u32, Attributes))> {
        self.rights.range(from..).take(most).map(|(key, rights)| (*key, *rights)).collect()
    }

    /// A former content that is being read in parts.
    pub fn content_until(&self, blob: BlobId, died: u32) -> Option<&Content> {
        self.contents.get(&(blob, died))
    }

    pub fn content_until_mut(&mut self, blob: BlobId, died: u32) -> Option<&mut Content> {
        self.contents.get_mut(&(blob, died))
    }

    /// Records are lost: what the points keep is found again from what they still see. `each_place` gives the places of a
    /// content, its tables included; `take` takes a block, `false` if somebody has it.
    pub fn rebuild(&mut self, newest: u32, mut each_place: impl FnMut(&Content, &mut dyn FnMut(Place)) -> ExofsResult<()>, mut take: impl FnMut(u64) -> bool) -> ExofsResult<()> {
        let seen = self.contents.iter().map(|((_, died), _)| *died).chain(self.rights.keys().map(|(_, died)| *died));
        // The next point must not have the number of one that was lost.
        self.last = seen.fold(self.last.max(newest), u32::max);
        self.drop_unseen();
        self.blocks.clear();
        self.count = 0;
        let mut kept: Vec<(u64, u32, u32)> = Vec::new();
        let mut is_full = false;
        for ((_, died), content) in &self.contents {
            each_place(content, &mut |place| {
                is_full |= kept.try_reserve(1).is_err();
                if place.block != 0 && !is_full {
                    kept.push((place.block, *died, place.born));
                }
            })?;
        }
        if is_full {
            return Err(ExofsError::NoMemory);
        }
        kept.sort_unstable();
        // The last content that had a block tells until when it was used.
        for &(block, died, born) in kept.chunk_by(|a, b| a.0 == b.0).filter_map(|same| same.last()) {
            if !take(block) {
                continue;
            }
            self.count += 1;
            let runs = self.blocks.entry((born, died)).or_default();
            match runs.last_mut() {
                Some(last) if last.end() == block => last.count += 1,
                _ => runs.push(Run { start: block, count: 1 }),
            }
        }
        Ok(())
    }

    /// Forgets the contents and the rights that no point sees.
    fn drop_unseen(&mut self) {
        let points = core::mem::take(&mut self.points);
        let sees = |since: u32, died: u32| since < died && points.range(since + 1..=died).next().is_some();
        self.contents.retain(|(_, died), content| sees(content.since, *died));
        self.rights.retain(|(_, died), (since, _)| sees(*since, *died));
        self.points = points;
    }

    pub fn blocks(&self) -> impl Iterator<Item = (u32, u32, Run)> + '_ {
        self.blocks.iter().flat_map(|(&(born, died), runs)| runs.iter().map(move |&run| (born, died, run)))
    }

    /// The numbers of the points, for a save that goes on without the lock.
    pub fn view(&self) -> View {
        View { points: self.points.keys().copied().collect(), last: self.last }
    }

    /// A content is replaced or removed, now that `died` points were made.
    pub fn keep_content(&mut self, blob: BlobId, died: u32, content: Content) {
        if self.sees(content.since, died) {
            self.contents.insert((blob, died), content);
        }
    }

    pub fn keep_rights(&mut self, blob: BlobId, died: u32, (since, rights): (u32, Attributes)) {
        if self.sees(since, died) {
            self.rights.insert((blob, died), (since, rights));
        }
    }

    /// Without any question: as a checkpoint has it.
    pub fn put_content(&mut self, blob: BlobId, died: u32, content: Content) {
        self.contents.insert((blob, died), content);
    }

    pub fn put_rights(&mut self, blob: BlobId, died: u32, rights: (u32, Attributes)) {
        self.rights.insert((blob, died), rights);
    }

    pub fn put_blocks(&mut self, born: u32, died: u32, run: Run) {
        self.count += run.count;
        self.blocks.entry((born, died)).or_default().push(run);
    }

    /// The content of the point `number`, if it was no longer there afterwards.
    pub fn content(&self, number: u32, blob: &BlobId) -> Option<&Content> {
        self.contents.range((*blob, number)..=(*blob, u32::MAX)).next().map(|(_, content)| content).filter(|content| content.since < number)
    }

    pub fn rights_of(&self, number: u32, blob: &BlobId) -> Option<Attributes> {
        self.rights.range((*blob, number)..=(*blob, u32::MAX)).next().filter(|(_, (since, _))| *since < number).map(|(_, (_, rights))| *rights)
    }

    /// Numbers only grow.
    pub fn add_point(&mut self, number: u32, point: Point) -> ExofsResult<()> {
        if number <= self.last {
            return Err(ExofsError::CorruptedStructure);
        }
        self.last = number;
        self.is_other = false;
        self.points.insert(number, point);
        Ok(())
    }

    /// The points whose date has come.
    pub fn over(&self, clock: u64) -> Vec<u32> {
        self.points.iter().filter(|(_, point)| point.until <= clock).map(|(&number, _)| number).collect()
    }

    /// The point `number` is over: what only it was seeing goes, and its blocks are returned.
    pub fn end_point(&mut self, number: u32) -> Vec<Run> {
        self.last = self.last.max(number);
        self.points.remove(&number);
        let mut free = Vec::new();
        let keys: Vec<(u32, u32)> = self.blocks.keys().filter(|&&(born, died)| !self.sees(born, died)).copied().collect();
        for key in keys {
            free.append(&mut self.blocks.remove(&key).unwrap_or_default());
        }
        self.count -= free.iter().map(|run| run.count).sum::<u64>();
        self.drop_unseen();
        free
    }

    /// Bytes of its records in a checkpoint.
    pub fn records(&self) -> u64 {
        let contents: u64 = self.contents.values().map(former_size).sum();
        let runs: usize = self.blocks.values().map(Vec::len).sum();
        // The clock, the number of the last point, and that there is something to look for.
        const ALWAYS: u64 = 9 + 5 + 1;
        ALWAYS + contents + self.rights.len() as u64 * (RIGHTS_SIZE + UNTIL) + self.points.len() as u64 * 29 + runs as u64 * 25
    }
}

/// Bytes of the record that says until when.
const UNTIL: u64 = 5;

/// Bytes of the records of a former content in a checkpoint.
pub(super) fn former_size(content: &Content) -> u64 {
    record_size(content) + UNTIL * (content.places.len() / (PLACES_AT_ONCE - 1) + 1) as u64
}

/// Which points there are, and what a save leaves: free, or for them.
#[derive(Clone, Default)]
pub(super) struct View {
    points: Vec<u32>,
    pub last: u32,
}

/// The blocks that a save does not use any more.
#[derive(Default)]
pub(super) struct Left {
    pub view: View,
    /// Free once the save is there to stay.
    pub free: Vec<Run>,
    /// For the points, by `born`.
    pub kept: BTreeMap<u32, Vec<Run>>,
}

impl Left {
    /// What the points keep.
    pub fn records(&self) -> impl Iterator<Item = Record> + '_ {
        let died = self.view.last;
        self.kept.iter().flat_map(move |(&born, runs)| runs.iter().map(move |&run| Record::Kept { born, died, run }))
    }

    pub fn add(&mut self, place: Place) -> ExofsResult<()> {
        if place.block == 0 {
            return Ok(());
        }
        let is_seen = self.view.points.last().is_some_and(|&newest| newest > place.born);
        let runs = if is_seen { self.kept.entry(place.born).or_default() } else { &mut self.free };
        match runs.last_mut() {
            Some(last) if last.end() == place.block => last.count += 1,
            _ => {
                runs.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                runs.push(Run { start: place.block, count: 1 });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOB: BlobId = BlobId([7; 32]);

    fn point(until: u64) -> Point {
        Point { made: 1, at: 0, until }
    }

    fn content(since: u32, size: u64) -> Content {
        Content { since, size, ..Content::default() }
    }

    /// Every way to make points, to replace a content, and to end the points, against a list of what each one has seen.
    #[test]
    fn a_point_always_sees_what_was_there() {
        // Three things to do, eight times: a point, another content, the end of the oldest point.
        for case in 0..3u32.pow(8) {
            let (mut past, mut now, mut seen) = (Past::default(), None::<Content>, BTreeMap::new());
            let (mut replaced, mut freed) = (0, 0);
            for step in 0..8 {
                match case / 3u32.pow(step) % 3 {
                    0 => {
                        let number = past.last + 1;
                        past.add_point(number, point(0)).unwrap();
                        seen.insert(number, now.as_ref().map(|content| content.size));
                    }
                    1 => {
                        let last = past.last;
                        if let Some(old) = now.replace(content(last, u64::from(step) + 1)) {
                            let run = Run { start: old.size * 100, count: 1 };
                            if past.sees(old.since, last) { past.put_blocks(old.since, last, run) } else { freed += 1 }
                            replaced += 1;
                            past.keep_content(BLOB, last, old);
                        }
                    }
                    _ => {
                        if let Some((number, _)) = seen.pop_first() {
                            freed += past.end_point(number).len();
                        }
                    }
                }
                for (&number, size) in &seen {
                    let current = now.as_ref().filter(|content| content.since < number);
                    let found = current.or_else(|| past.content(number, &BLOB)).map(|content| content.size);
                    assert_eq!(found, *size, "case {case}, step {step}, point {number}");
                    // Its block is still kept.
                    if let Some(size) = size.filter(|_| current.is_none()) {
                        assert!(past.blocks().any(|(.., run)| run.start == size * 100), "case {case}, step {step}, point {number}");
                    }
                }
                if seen.is_empty() {
                    assert_eq!((past.count, past.contents.len(), freed), (0, 0, replaced), "case {case}, step {step}");
                }
            }
        }
    }

    #[test]
    fn a_save_leaves_for_the_points_what_they_see() {
        let mut left = Left { view: View { points: alloc::vec![3, 5], last: 6 }, ..Left::default() };
        let place = |block, born| Place { block, sum: 1, born };
        for (block, born) in [(10, 5), (11, 6), (20, 4), (21, 4), (0, 0), (30, 0)] {
            left.add(place(block, born)).unwrap();
        }
        let run = |start, count| Run { start, count };
        assert_eq!(left.free, [run(10, 2)]);
        assert_eq!(left.kept.into_iter().collect::<Vec<_>>(), [(0, alloc::vec![run(30, 1)]), (4, alloc::vec![run(20, 2)])]);
    }
}
