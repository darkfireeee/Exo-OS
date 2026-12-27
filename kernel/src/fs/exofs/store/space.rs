//! Which blocks are free, and which ones will be.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use super::format::Run;
use crate::fs::exofs::core::{ExofsError, ExofsResult};

/// The free blocks of the disk, in runs that never touch each other.
#[derive(Clone, Default)]
pub(super) struct Space {
    /// First block, and how many.
    runs: BTreeMap<u64, u64>,
    /// How many, and first block: to find a run of a size.
    sizes: BTreeSet<(u64, u64)>,
    free: u64,
}

impl Space {
    pub const fn new() -> Self {
        Self { runs: BTreeMap::new(), sizes: BTreeSet::new(), free: 0 }
    }

    pub fn free(&self) -> u64 {
        self.free
    }

    /// How many runs there are.
    pub fn pieces(&self) -> usize {
        self.runs.len()
    }

    pub fn runs(&self) -> impl Iterator<Item = Run> + '_ {
        self.runs.iter().map(|(&start, &count)| Run { start, count })
    }

    fn insert(&mut self, run: Run) {
        self.runs.insert(run.start, run.count);
        self.sizes.insert((run.count, run.start));
    }

    fn remove(&mut self, run: Run) {
        self.runs.remove(&run.start);
        self.sizes.remove(&(run.count, run.start));
    }

    /// The free run that has this block.
    fn around(&self, block: u64) -> Option<Run> {
        let (&start, &count) = self.runs.range(..=block).next_back()?;
        Some(Run { start, count }).filter(|run| block < run.end())
    }

    /// Gives blocks back. An error if one of them is free already: the disk says two things at once.
    pub fn give(&mut self, run: Run) -> ExofsResult<()> {
        let end = run.start.checked_add(run.count).ok_or(ExofsError::CorruptedStructure)?;
        if run.count == 0 {
            return Ok(());
        }
        let next = self.runs.range(run.start..).next().map(|(&start, &count)| Run { start, count });
        if self.around(run.start).is_some() || next.is_some_and(|next| next.start < end) {
            return Err(ExofsError::CorruptedStructure);
        }
        let mut whole = run;
        if let Some(before) = run.start.checked_sub(1).and_then(|block| self.around(block)) {
            self.remove(before);
            whole = Run { start: before.start, count: before.count + whole.count };
        }
        if let Some(after) = next.filter(|next| next.start == end) {
            self.remove(after);
            whole.count += after.count;
        }
        self.insert(whole);
        self.free += run.count;
        Ok(())
    }

    /// Takes these blocks. An error if one of them is not free.
    pub fn take_these(&mut self, run: Run) -> ExofsResult<()> {
        let end = run.start.checked_add(run.count).ok_or(ExofsError::CorruptedStructure)?;
        if run.count == 0 {
            return Ok(());
        }
        let around = self.around(run.start).filter(|around| end <= around.end()).ok_or(ExofsError::CorruptedStructure)?;
        self.remove(around);
        for rest in [Run { start: around.start, count: run.start - around.start }, Run { start: end, count: around.end() - end }] {
            if rest.count != 0 {
                self.insert(rest);
            }
        }
        self.free -= run.count;
        Ok(())
    }

    /// Takes `count` blocks in as few runs as possible, or nothing at all. They follow `near` if they can: what is read
    /// together should be together.
    pub fn take(&mut self, count: u64, near: u64) -> ExofsResult<Vec<Run>> {
        if count > self.free {
            return Err(ExofsError::NoSpace);
        }
        let mut taken = Vec::new();
        let mut left = count;
        while left != 0 {
            let near = taken.last().map_or(near, Run::end);
            let run = match self.around(near) {
                Some(around) if taken.is_empty() => Run { start: near, count: around.end() - near },
                // The smallest one that is enough, or else the largest one.
                _ => {
                    let &(count, start) = self.sizes.range((left, 0)..).next().or_else(|| self.sizes.last()).ok_or(ExofsError::InternalError)?;
                    Run { start, count }
                }
            };
            let run = Run { start: run.start, count: run.count.min(left) };
            taken.try_reserve(1).map_err(|_| ExofsError::NoMemory).and_then(|()| self.take_these(run)).inspect_err(|_| {
                for run in taken.drain(..) {
                    let _ = self.give(run);
                }
            })?;
            taken.push(run);
            left -= run.count;
        }
        Ok(taken)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(start: u64, count: u64) -> Run {
        Run { start, count }
    }

    fn all(space: &Space) -> Vec<Run> {
        assert_eq!(space.runs.len(), space.sizes.len());
        assert_eq!(space.free, space.runs.values().sum::<u64>());
        space.runs().collect()
    }

    #[test]
    fn blocks_that_come_back_join_the_others() {
        let mut space = Space::new();
        space.give(run(10, 10)).unwrap();
        space.give(run(30, 10)).unwrap();
        assert_eq!(all(&space), [run(10, 10), run(30, 10)]);
        space.give(run(20, 10)).unwrap();
        assert_eq!(all(&space), [run(10, 30)]);
        for twice in [run(10, 1), run(39, 1), run(5, 6), run(0, 100), run(39, 5), run(u64::MAX, 2)] {
            assert!(space.give(twice).is_err(), "{twice:?}");
        }
        space.take_these(run(15, 5)).unwrap();
        for absent in [run(15, 1), run(14, 2), run(19, 2), run(39, 2), run(100, 1), run(u64::MAX, 2)] {
            assert!(space.take_these(absent).is_err(), "{absent:?}");
        }
        assert_eq!(all(&space), [run(10, 5), run(20, 20)]);
    }

    #[test]
    fn a_request_stays_together_if_it_can() {
        let mut space = Space::new();
        for free in [run(100, 50), run(200, 8), run(300, 20)] {
            space.give(free).unwrap();
        }
        // Where it is asked for, then the smallest that is enough, then in pieces.
        assert_eq!(space.take(10, 120).unwrap(), [run(120, 10)]);
        assert_eq!(space.take(8, 0).unwrap(), [run(200, 8)]);
        assert_eq!(space.take(45, 0).unwrap(), [run(300, 20), run(130, 20), run(100, 5)]);
        assert_eq!(space.take(16, 0), Err(ExofsError::NoSpace));
        assert_eq!(all(&space), [run(105, 15)]);
    }

    /// Thousands of requests against one bit for each block.
    #[test]
    fn no_block_is_lost_nor_given_twice() {
        const BLOCKS: usize = 2000;
        let mut space = Space::new();
        space.give(run(0, BLOCKS as u64)).unwrap();
        let mut is_free = [true; BLOCKS];
        let mut held: Vec<Run> = Vec::new();
        let mut random = 0x1234_5678_9ABC_DEFFu64;
        for turn in 0..20_000 {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            if random & 1 == 0 && !held.is_empty() {
                let run = held.swap_remove((random >> 8) as usize % held.len());
                space.give(run).unwrap();
                (run.start..run.end()).for_each(|block| assert!(!core::mem::replace(&mut is_free[block as usize], true)));
            } else {
                let count = 1 + (random >> 8) % 60;
                match space.take(count, (random >> 20) % BLOCKS as u64) {
                    Ok(runs) => {
                        assert_eq!(runs.iter().map(|run| run.count).sum::<u64>(), count);
                        for run in &runs {
                            (run.start..run.end()).for_each(|block| assert!(core::mem::replace(&mut is_free[block as usize], false)));
                        }
                        held.extend(runs);
                    }
                    Err(_) => assert!(is_free.iter().filter(|&&free| free).count() < count as usize),
                }
            }
            if turn % 100 == 0 {
                let mut seen = [false; BLOCKS];
                all(&space).iter().for_each(|run| (run.start..run.end()).for_each(|block| seen[block as usize] = true));
                assert!(seen == is_free);
            }
        }
    }
}
