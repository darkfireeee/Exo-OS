//! The points of the store, and the numbers of what they see.
//!
//! A content that is seen from a point has a number of its own: it is read like any other one, and can never be written
//! (`syscall/fs_bridge/path_ops/former.rs` gives these numbers names).

use alloc::vec::Vec;

use super::engine::Store;
use super::format::{new_batch, Record};
use super::load::apply_to_good;
use super::past::Point;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::syscall::attributes::Attributes;

const MARK: [u8; 4] = *b"VEXO";

/// The point that this number of a content is about, `None` for an ordinary one.
#[inline]
pub fn point_of(blob: &BlobId) -> Option<u32> {
    let [mark @ .., a, b, c, d] = blob.0.first_chunk::<8>()?;
    (*mark == MARK).then(|| u32::from_le_bytes([*a, *b, *c, *d]))
}

/// The number that `blob` has as the point `number` sees it.
fn number_of(number: u32, blob: &BlobId) -> BlobId {
    let mut out = [0; 32];
    out[..4].copy_from_slice(&MARK);
    out[4..8].copy_from_slice(&number.to_le_bytes());
    out[8..].copy_from_slice(&blob.0[8..]);
    BlobId(out)
}

impl Store {
    /// The points that are there, the oldest one first.
    pub fn points(&self) -> Vec<(u32, Point)> {
        self.state.lock().past.points().collect()
    }

    /// The clock of the points, in seconds.
    pub fn clock(&self) -> u64 {
        self.state.lock().clock_now()
    }

    /// Blocks that only the points keep.
    pub fn kept_blocks(&self) -> u64 {
        self.state.lock().past.count
    }

    /// The number of a content for the point `number`, and its rights then. `None` if it was not there, or if there is no such
    /// point.
    pub fn version(&self, number: u32, blob: &BlobId) -> Option<(BlobId, Option<Attributes>)> {
        let mut state = self.state.lock();
        state.at(number, blob)?;
        let own = number_of(number, blob);
        state.versions.insert(own, *blob);
        let rights = state.rights.get(blob).filter(|(since, _)| *since < number).map(|(_, rights)| *rights);
        Some((own, rights.or_else(|| state.past.rights_of(number, blob))))
    }

    /// Forgets the numbers that nobody uses, once there are many of them.
    pub fn forget_versions(&self, is_used: impl Fn(&BlobId) -> bool) -> Vec<BlobId> {
        const MANY: usize = 1 << 14;
        let mut state = self.state.lock();
        if state.versions.len() < MANY {
            return Vec::new();
        }
        let gone: Vec<BlobId> = state.versions.keys().filter(|blob| !is_used(blob)).copied().collect();
        state.versions.retain(|blob, _| is_used(blob));
        gone
    }

    /// Makes a point of all that the disk has now, that stays for `keep` seconds of the clock of the store. `None` if nothing is
    /// new since the last one, or if the disk is nearly full: what a point keeps would take the room of the files.
    ///
    /// One save at a time, this one included.
    pub fn make_point(&self, made: u64, keep: u64) -> ExofsResult<Option<u32>> {
        self.is_whole()?;
        let (number, point) = {
            let state = self.state.lock();
            if state.root.is_none() || !state.past.is_other || state.space.free() < self.disk.blocks() / 10 {
                return Ok(None);
            }
            let at = state.clock_now();
            (state.past.last + 1, Point { made, at, until: at.saturating_add(keep) })
        };
        self.note(&[Record::Point(number, point)])?;
        Ok(Some(number))
    }

    /// Ends the points whose date has come. Returns how many. One save at a time, as above.
    pub fn end_points(&self) -> ExofsResult<usize> {
        let over = {
            let state = self.state.lock();
            state.past.over(state.clock_now())
        };
        if !over.is_empty() {
            self.is_whole()?;
            self.note(&over.iter().copied().map(Record::PointOver).collect::<Vec<_>>())?;
        }
        Ok(over.len())
    }

    /// Records that change no content: they are done here as they will be when the disk is read again.
    fn note(&self, records: &[Record]) -> ExofsResult<()> {
        let (turn, clock) = {
            let state = self.state.lock();
            (state.turn, Record::Clock(state.clock_now()))
        };
        let mut batch = new_batch();
        batch.try_reserve(records.iter().chain([&clock]).map(Record::size).sum()).map_err(|_| ExofsError::NoMemory)?;
        records.iter().chain([&clock]).for_each(|record| record.write(&mut batch));
        let result = match self.write_log(batch.clone(), turn) {
            // A checkpoint empties the log.
            Ok(false) => self.checkpoint_with(None).and_then(|()| self.write_log(batch, turn)),
            result => result,
        };
        let mut state = self.state.lock();
        match result {
            Ok(true) => records.iter().chain([&clock]).try_for_each(|record| apply_to_good(&mut state, record.clone(), self.disk.blocks())),
            Ok(false) => Err(ExofsError::NoSpace),
            Err((error, is_known)) => {
                state.is_in_doubt |= !is_known;
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_tells_its_point() {
        let blob = BlobId(core::array::from_fn(|i| i as u8 * 7));
        assert_eq!(point_of(&blob), None);
        for number in [0, 1, 70_000, u32::MAX] {
            let own = number_of(number, &blob);
            assert_eq!(point_of(&own), Some(number));
            assert!(!own.is_volatile() && own.0[8..] == blob.0[8..]);
        }
    }
}
