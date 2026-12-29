//! All that the store knows, written at once: a start does not have to read every save since the first one.
//!
//! A checkpoint begins with a copy of its root. If the places of the roots are damaged, it is still found (`salvage`).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::disk::Writer;
use super::engine::{nth, Content, Plan, Save, State, Store, RIGHTS_SIZE};
use super::format::{self, new_batch, seal_checkpoint, Bytes, Place, Record, Root, Run, BLOCK, PLACES_AT_ONCE};
use super::past::{former_size, Left};
use super::space::Space;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::syscall::attributes::Attributes;

impl Store {
    /// Writes a checkpoint if the log is more than half full. For the thread that saves now and then: whoever saves later will
    /// not have to.
    pub fn tidy(&self) -> ExofsResult<()> {
        self.is_whole()?;
        let is_long = {
            let state = self.state.lock();
            state.root.as_ref().is_some_and(|root| 2 * ((state.log_at + root.log[0].count - root.log_at) % root.log[0].count) > root.log[0].count)
        };
        if is_long { self.checkpoint_with(None).map_err(|(error, _)| error) } else { Ok(()) }
    }

    /// Writes all that the store knows, with the changes of a save if there is one, then the root that makes it real.
    pub(super) fn checkpoint_with(&self, mut save: Option<(&mut Plan, &Save)>) -> Result<(), (ExofsError, bool)> {
        let known = |error| (error, true);
        let mut state = self.state.lock();
        let former = |(plan, save): &(&mut Plan, &Save)| {
            let blobs = plan.contents.iter().map(|(blob, _)| blob).chain(save.gone);
            let contents = blobs.filter_map(|blob| state.contents.get(blob)).filter(|content| state.past.sees(content.since, state.past.last));
            contents.map(former_size).sum::<u64>() + (save.rights.len() + save.gone.len()) as u64 * (RIGHTS_SIZE + 5)
        };
        let more = save.as_ref().map_or(0, |save| save.0.records.iter().map(Record::size).sum::<usize>() as u64 + former(save));
        let old = state.root.clone().ok_or(known(ExofsError::InternalError))?;
        let turn = state.turn;
        // The first one is the copy of the root.
        let blocks = 1 + state.checkpoint_blocks(more);
        let mut copies: [Vec<Run>; 2] = [Vec::new(), Vec::new()];
        for i in 0..2 {
            // One at each end, as far as possible: a scratch does not take both.
            match state.space.take(blocks, if i == 0 { 0 } else { self.disk.blocks() / 2 }) {
                Ok(runs) if runs.len() <= format::PIECES => copies[i] = runs,
                // None, or in too many pieces for the root.
                result => {
                    let error = result.as_ref().err().copied().unwrap_or(ExofsError::NoSpace);
                    copies.iter().chain(&result).flatten().try_for_each(|&run| state.space.give(run)).map_err(known)?;
                    return Err(known(error));
                }
            }
        }
        // What will be free once this checkpoint is the one that counts.
        let mut after = state.space.clone();
        let left = save.as_ref().map(|(plan, _)| &plan.left.free[..]).unwrap_or_default();
        let freed = left.iter().chain(&state.leaving).chain(old.checkpoint.iter().flatten());
        freed.copied().try_for_each(|run| after.give(run)).map_err(known)?;
        let root = Root {
            generation: old.generation + 1,
            blocks: self.disk.blocks(),
            log: old.log,
            // Not the number of a save that has failed: what it may have left in the log is not the next one.
            sequence: state.sequence + 1,
            log_at: state.log_at,
            checkpoint_blocks: blocks,
            checkpoint: copies,
            secret: old.secret,
        };
        let changes = save.as_ref().map(|(plan, save)| Changes::of(plan, save));
        state.is_saving = true;
        drop(state);

        let result = self.write_checkpoint(&root, changes.as_ref(), &after);
        let mut state = self.state.lock();
        if state.turn != turn {
            // Read again meanwhile. The next save does it once more: the disk may have this checkpoint since.
            state.is_saving = true;
            return Err((ExofsError::IoError, false));
        }
        state.is_saving = false;
        if let Err((error, is_known)) = result {
            for &run in root.checkpoint.iter().flatten() {
                if is_known {
                    state.space.give(run).map_err(known)?;
                } else {
                    state.leaving.push(run);
                }
            }
            // Its number is taken: the disk may have it.
            if let Some(own) = state.root.as_mut().filter(|_| !is_known) {
                own.generation += 1;
            }
            state.is_in_doubt |= !is_known;
            return Err((error, is_known));
        }
        state.sequence = root.sequence;
        state.root = Some(root);
        state.space = after;
        state.leaving.clear();
        state.is_in_doubt = false;
        if let Some((plan, save)) = &mut save {
            Self::publish(&mut state, plan, save);
            plan.left.free.clear();
        }
        Ok(())
    }

    fn write_checkpoint(&self, root: &Root, changes: Option<&Changes>, space: &Space) -> Result<(), (ExofsError, bool)> {
        self.write_everything(root, changes, space).map_err(|error| (error, true))?;
        let bytes = root.write().map_err(|error| (error, true))?;
        // From here on, the disk may have it. A root is only written once all that it leads to is there to stay, wherever it
        // is: the one of a save that was cut can be used as well as another one.
        let copies = root.checkpoint.iter().filter_map(|runs| nth(runs, 0));
        let places = super::load::root_place(root.generation).into_iter().chain(copies);
        let write = || {
            places.clone().try_for_each(|block| self.disk.write(block, &bytes))?;
            self.disk.flush()
        };
        write().map_err(|error| (error, false))
    }

    /// Both copies of a checkpoint. Only one save at a time changes the store: it is the same from the first record to the last.
    fn write_everything(&self, root: &Root, changes: Option<&Changes>, space: &Space) -> ExofsResult<()> {
        let mut out = CheckpointWriter { root, copies: [Writer::new(&self.disk), Writer::new(&self.disk)], batch: new_batch(), index: 1 };
        // A few at a time: the others read the disk meanwhile.
        const AT_ONCE: usize = 64;
        // The points come first: the rest is about them.
        let (last, points, clock, must_look) = {
            let state = self.state.lock();
            (state.past.last, state.past.points().collect::<Vec<_>>(), state.clock_now(), state.must_look)
        };
        if must_look {
            out.record(&Record::Look)?;
        }
        points.into_iter().try_for_each(|(number, point)| out.record(&Record::Point(number, point)))?;
        out.record(&Record::PointOver(if self.state.lock().past.has(last) { 0 } else { last }))?;
        out.record(&Record::Clock(clock))?;
        let mut next = Some(BlobId::ZERO);
        while let Some(from) = next.take() {
            let some: Vec<(BlobId, Content)> = {
                let state = self.state.lock();
                let mut some = state.contents.range(from..).take(AT_ONCE + 1).map(|(blob, content)| (*blob, content.clone())).collect::<Vec<_>>();
                if some.len() > AT_ONCE {
                    next = some.pop().map(|(blob, _)| blob);
                }
                some
            };
            for (blob, content) in &some {
                if changes.is_none_or(|changes| !changes.contents.contains_key(blob)) {
                    out.content(blob, content, None)?;
                } else if self.state.lock().past.sees(content.since, last) {
                    // This save replaces it, or removes it.
                    out.content(blob, content, Some(last))?;
                }
            }
        }
        for (blob, content) in changes.iter().flat_map(|changes| &changes.contents) {
            content.map_or(Ok(()), |content| out.content(blob, content, None))?;
        }
        let mut next = Some((BlobId::ZERO, 0));
        while let Some(from) = next.take() {
            let mut some = self.state.lock().past.contents(from, AT_ONCE + 1);
            if some.len() > AT_ONCE {
                next = some.pop().map(|(key, _)| key);
            }
            some.iter().try_for_each(|((blob, died), content)| out.content(blob, content, Some(*died)))?;
        }

        let mut next = Some(BlobId::ZERO);
        while let Some(from) = next.take() {
            let mut some: Vec<(BlobId, (u32, Attributes))> = self.state.lock().rights.range(from..).take(AT_ONCE + 1).map(|(blob, rights)| (*blob, *rights)).collect();
            if some.len() > AT_ONCE {
                next = some.pop().map(|(blob, _)| blob);
            }
            for (blob, (since, rights)) in &some {
                if changes.is_none_or(|changes| !changes.rights.contains_key(blob)) {
                    out.record(&Record::Rights(*blob, *since, *rights))?;
                } else if self.state.lock().past.sees(*since, last) {
                    out.former_rights(blob, last, *since, rights)?;
                }
            }
        }
        for (blob, rights) in changes.iter().flat_map(|changes| &changes.rights) {
            rights.map_or(Ok(()), |rights| out.record(&Record::Rights(*blob, last, rights)))?;
        }
        let mut next = Some((BlobId::ZERO, 0));
        while let Some(from) = next.take() {
            let mut some = self.state.lock().past.rights(from, AT_ONCE + 1);
            if some.len() > AT_ONCE {
                next = some.pop().map(|(key, _)| key);
            }
            some.iter().try_for_each(|((blob, died), (since, rights))| out.former_rights(blob, *died, *since, rights))?;
        }

        let kept: Vec<_> = self.state.lock().past.blocks().collect();
        kept.into_iter().try_for_each(|(born, died, run)| out.record(&Record::Kept { born, died, run }))?;
        changes.iter().flat_map(|changes| changes.left.records()).try_for_each(|record| out.record(&record))?;
        space.runs().try_for_each(|run| out.record(&Record::Free(run)))?;
        out.end()?;
        self.disk.flush()
    }
}

/// Blocks that files leave, for a disk as it is and `more` bytes of records: a checkpoint is written while the one before it is
/// still there, and it may be larger. Then some lists of names.
pub(super) fn reserve(state: &State, more: u64) -> u64 {
    const LISTS: u64 = 16;
    let own = state.root.as_ref().map_or(0, |root| 2 * root.checkpoint_blocks);
    let next = 2 * (1 + state.checkpoint_blocks(more));
    next + next.saturating_sub(own) + LISTS
}

/// A save by the names of what it changes, for a checkpoint.
struct Changes<'a> {
    contents: BTreeMap<BlobId, Option<&'a Content>>,
    rights: BTreeMap<BlobId, Option<Attributes>>,
    left: &'a Left,
}

impl<'a> Changes<'a> {
    fn of(plan: &'a Plan, save: &Save) -> Self {
        let gone = save.gone.iter().map(|blob| (*blob, None));
        let contents = plan.contents.iter().map(|(blob, content)| (*blob, Some(content))).chain(gone).collect();
        Self { contents, rights: save.gone.iter().map(|blob| (*blob, None)).chain(save.rights.iter().copied()).collect(), left: &plan.left }
    }
}

struct CheckpointWriter<'a> {
    root: &'a Root,
    copies: [Writer<'a>; 2],
    batch: Vec<u8>,
    index: u64,
}

impl CheckpointWriter<'_> {
    /// `died`: it is a former one, that was there until so many points were made.
    ///
    /// After a record that is full there is always another one, that starts with the last place of it: if one of them is lost,
    /// the others show it (`Parts` in `load.rs`).
    fn content(&mut self, blob: &BlobId, content: &Content, died: Option<u32>) -> ExofsResult<()> {
        let mut places = (0..).zip(content.places.iter().copied()).filter(|(_, place)| *place != Place::NOWHERE);
        let mut last = None;
        loop {
            let some: Vec<_> = last.into_iter().chain(places.by_ref()).take(PLACES_AT_ONCE).collect();
            let next = some.last().copied().filter(|_| some.len() == PLACES_AT_ONCE);
            self.records(died, &Record::Content { blob: *blob, since: content.since, size: content.size, is_whole: last.is_none(), places: some })?;
            if next.is_none() {
                return Ok(());
            }
            last = next;
        }
    }

    fn former_rights(&mut self, blob: &BlobId, died: u32, since: u32, rights: &Attributes) -> ExofsResult<()> {
        self.records(Some(died), &Record::Rights(*blob, since, *rights))
    }

    /// A record, and what it needs before it, in the same block: another one may be lost.
    fn records(&mut self, died: Option<u32>, record: &Record) -> ExofsResult<()> {
        let until = died.map(Record::Until);
        if self.batch.len() + until.as_ref().map_or(0, Record::size) + record.size() > BLOCK {
            self.block()?;
        }
        until.iter().chain([record]).for_each(|record| record.write(&mut self.batch));
        Ok(())
    }

    fn record(&mut self, record: &Record) -> ExofsResult<()> {
        self.records(None, record)
    }

    /// Writes the block that is full, in both copies.
    fn block(&mut self) -> ExofsResult<()> {
        if self.index >= self.root.checkpoint_blocks {
            return Err(ExofsError::InternalError);
        }
        seal_checkpoint(&mut self.batch, self.root.generation, self.index)?;
        let bytes: &Bytes = self.batch[..].try_into().map_err(|_| ExofsError::InternalError)?;
        for (runs, copy) in self.root.checkpoint.iter().zip(&mut self.copies) {
            copy.write(nth(runs, self.index).ok_or(ExofsError::InternalError)?, bytes)?;
        }
        self.index += 1;
        self.batch = new_batch();
        Ok(())
    }

    /// Blocks that are not needed say so: none is left as it was.
    fn end(&mut self) -> ExofsResult<()> {
        while self.index < self.root.checkpoint_blocks {
            self.block()?;
        }
        self.copies.iter_mut().try_for_each(Writer::end)
    }
}
