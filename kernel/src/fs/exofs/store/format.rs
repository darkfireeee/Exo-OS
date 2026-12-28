//! What the disk holds, block by block. Every block says what it is and has a checksum: nothing that is read is believed.
//!
//! ```text
//! root        where the checkpoint and the log are. Eight places, used in turn, each one twice.
//! checkpoint  everything the store knows, in blocks that stand alone. Written twice.
//! log         what each save has changed since then, in turn in the same room. Written twice.
//! table       where 256 blocks of a large content are.
//! ```

use alloc::vec::Vec;

use super::past::Point;
use crate::fs::exofs::core::blob_id::crc32c::crc32c_update;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::syscall::attributes::{decode_record, encode_record, Attributes, RECORD};

pub const BLOCK: usize = 4096;

/// Bytes of the rights of a file, with its number and that of its names.
pub(super) const RIGHTS: usize = RECORD + 4;

pub(super) type Bytes = [u8; BLOCK];

/// CRC32C, never 0.
pub(super) fn sum(bytes: &[u8]) -> u32 {
    crc32c_update(0, bytes).max(1)
}

/// Where a block is, and its checksum. Place 0: nowhere, the block is all zeros.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    pub block: u64,
    pub sum: u32,
    /// How many points there were when it was written (`past.rs`).
    pub born: u32,
}

pub(super) const PLACE: usize = 16;

impl Place {
    pub const NOWHERE: Self = Self { block: 0, sum: 0, born: 0 };
    /// There was one, and nobody knows where it is any more. Whoever reads it gets an error, not zeros.
    pub const LOST: Self = Self { block: 0, sum: 1, born: 0 };
    /// Bits of the number of a block: 4 PiB. `born` has the others: a point each hour for a thousand years.
    const BLOCK_BITS: u32 = 40;

    fn write(self, out: &mut Vec<u8>, index: u32) {
        out.extend_from_slice(&(self.block | u64::from(self.born) << Self::BLOCK_BITS).to_le_bytes());
        out.extend_from_slice(&self.sum.to_le_bytes());
        out.extend_from_slice(&index.to_le_bytes());
    }

    fn read(bytes: &[u8; PLACE]) -> (Self, u32) {
        let [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p] = *bytes;
        let both = u64::from_le_bytes([a, b, c, d, e, f, g, h]);
        let (block, born) = (both & ((1 << Self::BLOCK_BITS) - 1), (both >> Self::BLOCK_BITS) as u32);
        let place = Self { block, sum: u32::from_le_bytes([i, j, k, l]), born };
        (place, u32::from_le_bytes([m, n, o, p]))
    }
}

/// Blocks one after the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Run {
    pub start: u64,
    pub count: u64,
}

impl Run {
    pub fn end(&self) -> u64 {
        self.start + self.count
    }
}

/// Reads what is written in little-endian, and never past the end.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, count: usize) -> ExofsResult<&'a [u8]> {
        let (now, later) = self.0.split_at_checked(count).ok_or(ExofsError::CorruptedStructure)?;
        self.0 = later;
        Ok(now)
    }

    fn array<const N: usize>(&mut self) -> ExofsResult<&'a [u8; N]> {
        self.bytes(N)?.try_into().map_err(|_| ExofsError::CorruptedStructure)
    }

    fn byte(&mut self) -> ExofsResult<u8> {
        self.array::<1>().map(|byte| byte[0])
    }

    fn u32(&mut self) -> ExofsResult<u32> {
        self.array().map(|bytes| u32::from_le_bytes(*bytes))
    }

    fn u64(&mut self) -> ExofsResult<u64> {
        self.array().map(|bytes| u64::from_le_bytes(*bytes))
    }

    fn blob(&mut self) -> ExofsResult<BlobId> {
        self.array().map(|bytes| BlobId(*bytes))
    }

    fn run(&mut self) -> ExofsResult<Run> {
        Ok(Run { start: self.u64()?, count: self.u64()? })
    }
}

// ── What a save changes ───────────────────────────────────────────────────────

/// One thing that is new. All of them say how it is from now on, not how it differs: twice is the same as once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Record {
    /// A content has this size, and these places. `is_whole`: and no other, those that are not told are empty. `since`: how many
    /// points there were when it was saved.
    Content { blob: BlobId, since: u32, size: u64, is_whole: bool, places: Vec<(u32, Place)> },
    Gone(BlobId),
    Rights(BlobId, u32, Attributes),
    NoRights(BlobId),
    Taken(Run),
    Free(Run),
    /// Blocks that only the points from `born` to `died` need.
    Kept { born: u32, died: u32, run: Run },
    /// The clock of the store, in seconds.
    Clock(u64),
    Point(u32, Point),
    /// This one is over, with all that only it was seeing.
    PointOver(u32),
    /// The next one is of the past: it was there until `died` points were made.
    Until(u32),
    /// Some blocks are said to be taken, and nobody knows which: they are to be looked for.
    Look,
}

const CONTENT: u8 = 1;
const GONE: u8 = 2;
const RIGHTS_OF: u8 = 3;
const NO_RIGHTS: u8 = 4;
const TAKEN: u8 = 5;
const FREE: u8 = 6;
const KEPT: u8 = 7;
const CLOCK: u8 = 8;
const POINT: u8 = 9;
const POINT_OVER: u8 = 10;
const UNTIL: u8 = 11;
const LOOK: u8 = 12;

/// Of a content, without its places.
const CONTENT_SIZE: usize = 1 + 32 + 4 + 8 + 1 + 4;
/// A record never has more places than this: it fits in one block with the rest.
pub(super) const PLACES_AT_ONCE: usize = (BLOCK - BATCH - CONTENT_SIZE) / PLACE;

impl Record {
    pub fn size(&self) -> usize {
        match self {
            Self::Content { places, .. } => CONTENT_SIZE + places.len() * PLACE,
            Self::Gone(_) | Self::NoRights(_) => 1 + 32,
            Self::Rights(..) => 1 + 4 + RIGHTS,
            Self::Taken(_) | Self::Free(_) => 1 + 16,
            Self::Kept { .. } => 1 + 8 + 16,
            Self::Clock(_) => 1 + 8,
            Self::Point(..) => 1 + 4 + 24,
            Self::PointOver(_) | Self::Until(_) => 1 + 4,
            Self::Look => 1,
        }
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        let run = |out: &mut Vec<u8>, tag: u8, run: &Run| {
            out.push(tag);
            out.extend_from_slice(&run.start.to_le_bytes());
            out.extend_from_slice(&run.count.to_le_bytes());
        };
        match self {
            Self::Content { blob, since, size, is_whole, places } => {
                out.push(CONTENT);
                out.extend_from_slice(&blob.0);
                out.extend_from_slice(&since.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
                out.push(u8::from(*is_whole));
                out.extend_from_slice(&(places.len() as u32).to_le_bytes());
                places.iter().for_each(|(index, place)| place.write(out, *index));
            }
            Self::Gone(blob) => {
                out.push(GONE);
                out.extend_from_slice(&blob.0);
            }
            Self::Rights(blob, since, rights) => {
                out.push(RIGHTS_OF);
                out.extend_from_slice(&since.to_le_bytes());
                encode_record(out, blob, rights);
                out.extend_from_slice(&rights.more_names.to_le_bytes());
            }
            Self::NoRights(blob) => {
                out.push(NO_RIGHTS);
                out.extend_from_slice(&blob.0);
            }
            Self::Taken(blocks) => run(out, TAKEN, blocks),
            Self::Free(blocks) => run(out, FREE, blocks),
            Self::Kept { born, died, run: blocks } => {
                run(out, KEPT, blocks);
                out.extend_from_slice(&born.to_le_bytes());
                out.extend_from_slice(&died.to_le_bytes());
            }
            Self::Clock(seconds) => {
                out.push(CLOCK);
                out.extend_from_slice(&seconds.to_le_bytes());
            }
            Self::Point(number, Point { made, at, until }) => {
                out.push(POINT);
                out.extend_from_slice(&number.to_le_bytes());
                [made, at, until].into_iter().for_each(|time| out.extend_from_slice(&time.to_le_bytes()));
            }
            Self::PointOver(number) => {
                out.push(POINT_OVER);
                out.extend_from_slice(&number.to_le_bytes());
            }
            Self::Until(died) => {
                out.push(UNTIL);
                out.extend_from_slice(&died.to_le_bytes());
            }
            Self::Look => out.push(LOOK),
        }
    }
}

/// Gives each record to `f`. Zeros end them.
fn each_record(bytes: &[u8], f: &mut dyn FnMut(Record) -> ExofsResult<()>) -> ExofsResult<()> {
    let mut reader = Reader(bytes);
    while let Some(&tag) = reader.0.first() {
        if tag == 0 {
            break;
        }
        reader.byte()?;
        f(match tag {
            CONTENT => {
                let (blob, since, size) = (reader.blob()?, reader.u32()?, reader.u64()?);
                let (is_whole, count) = (reader.byte()? != 0, reader.u32()? as usize);
                let mut places = Vec::new();
                if count > PLACES_AT_ONCE {
                    return Err(ExofsError::CorruptedStructure);
                }
                places.try_reserve_exact(count).map_err(|_| ExofsError::NoMemory)?;
                for _ in 0..count {
                    let (place, index) = Place::read(reader.array()?);
                    places.push((index, place));
                }
                Record::Content { blob, since, size, is_whole, places }
            }
            GONE => Record::Gone(reader.blob()?),
            RIGHTS_OF => {
                let since = reader.u32()?;
                let (blob, rights) = decode_record(reader.bytes(RECORD)?);
                Record::Rights(blob, since, Attributes { more_names: reader.u32()? as i32, ..rights })
            }
            NO_RIGHTS => Record::NoRights(reader.blob()?),
            TAKEN => Record::Taken(reader.run()?),
            FREE => Record::Free(reader.run()?),
            KEPT => {
                let run = reader.run()?;
                Record::Kept { born: reader.u32()?, died: reader.u32()?, run }
            }
            CLOCK => Record::Clock(reader.u64()?),
            POINT => Record::Point(reader.u32()?, Point { made: reader.u64()?, at: reader.u64()?, until: reader.u64()? }),
            POINT_OVER => Record::PointOver(reader.u32()?),
            UNTIL => Record::Until(reader.u32()?),
            LOOK => Record::Look,
            _ => return Err(ExofsError::CorruptedStructure),
        })?;
    }
    Ok(())
}

// ── Groups of records: one save in the log, or one block of a checkpoint ──────

const LOG: u32 = u32::from_le_bytes(*b"EXL3");
const CHECKPOINT: u32 = u32::from_le_bytes(*b"EXC3");

/// What is before the records: what this is, the checksum of all that follows, a number, how many bytes there are.
pub(super) const BATCH: usize = 4 + 4 + 8 + 8;

fn seal(bytes: &mut Vec<u8>, kind: u32, number: u64) -> ExofsResult<()> {
    let size = bytes.len() as u64;
    let whole = bytes.len().next_multiple_of(BLOCK);
    bytes.try_reserve_exact(whole - bytes.len()).map_err(|_| ExofsError::NoMemory)?;
    bytes.resize(whole, 0);
    bytes[..4].copy_from_slice(&kind.to_le_bytes());
    bytes[8..16].copy_from_slice(&number.to_le_bytes());
    bytes[16..24].copy_from_slice(&size.to_le_bytes());
    let sum = sum(&bytes[8..]);
    bytes[4..8].copy_from_slice(&sum.to_le_bytes());
    Ok(())
}

/// An empty group, to which records are added.
pub(super) fn new_batch() -> Vec<u8> {
    alloc::vec![0; BATCH]
}

/// Ends the save number `sequence`: whole blocks, ready for the log.
pub(super) fn seal_log(bytes: &mut Vec<u8>, sequence: u64) -> ExofsResult<()> {
    seal(bytes, LOG, sequence)
}

/// How many blocks the save `sequence` has, if one starts here. Its checksum is not known yet.
pub(super) fn log_blocks(first: &Bytes, sequence: u64) -> Option<u64> {
    let mut reader = Reader(first);
    let (kind, _, number, size) = (reader.u32().ok()?, reader.u32().ok()?, reader.u64().ok()?, reader.u64().ok()?);
    (kind == LOG && number == sequence && size >= BATCH as u64).then(|| size.div_ceil(BLOCK as u64))
}

/// Gives the records of a group to `f`, only if all of it is what was written.
fn open(bytes: &[u8], kind: u32, number: u64, f: &mut dyn FnMut(Record) -> ExofsResult<()>) -> ExofsResult<()> {
    let mut reader = Reader(bytes);
    let (found, checksum, own, size) = (reader.u32()?, reader.u32()?, reader.u64()?, reader.u64()?);
    if found != kind || own != number || checksum != sum(&bytes[8..]) {
        return Err(ExofsError::ChecksumMismatch);
    }
    let size = usize::try_from(size).map_err(|_| ExofsError::CorruptedStructure)?;
    each_record(bytes.get(BATCH..size).ok_or(ExofsError::CorruptedStructure)?, f)
}

pub(super) fn is_log(bytes: &[u8], sequence: u64) -> bool {
    open(bytes, LOG, sequence, &mut |_| Ok(())).is_ok()
}

pub(super) fn open_log(bytes: &[u8], sequence: u64, f: &mut dyn FnMut(Record) -> ExofsResult<()>) -> ExofsResult<()> {
    open(bytes, LOG, sequence, f)
}

/// The number of a block of a checkpoint: that of the root, and its own.
fn checkpoint_number(generation: u64, index: u64) -> u64 {
    generation << 32 | index
}

pub(super) fn seal_checkpoint(bytes: &mut Vec<u8>, generation: u64, index: u64) -> ExofsResult<()> {
    seal(bytes, CHECKPOINT, checkpoint_number(generation, index))
}

pub(super) fn open_checkpoint(bytes: &Bytes, generation: u64, index: u64, f: &mut dyn FnMut(Record) -> ExofsResult<()>) -> ExofsResult<()> {
    open(bytes, CHECKPOINT, checkpoint_number(generation, index), f)
}

// ── Tables ────────────────────────────────────────────────────────────────────

/// Places in a table: one for each block of a MiB.
pub const TABLE: usize = BLOCK / PLACE;

pub(super) fn write_table(places: &[Place; TABLE]) -> Vec<u8> {
    let mut out = Vec::with_capacity(BLOCK);
    places.iter().for_each(|place| place.write(&mut out, 0));
    out
}

pub(super) fn read_table(bytes: &Bytes) -> [Place; TABLE] {
    let (places, _) = bytes.as_chunks::<PLACE>();
    core::array::from_fn(|i| Place::read(&places[i]).0)
}

// ── Root ──────────────────────────────────────────────────────────────────────

const ROOT: [u8; 8] = *b"EXOFS3RT";
/// Pieces that one copy of a checkpoint can be in.
pub(super) const PIECES: usize = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Root {
    pub generation: u64,
    /// Blocks of the disk when it was made: it may have grown since.
    pub blocks: u64,
    /// The two rooms of the log, of the same size.
    pub log: [Run; 2],
    /// First save that the checkpoint does not have: its number, and where it is in the log.
    pub sequence: u64,
    pub log_at: u64,
    /// Blocks of a copy of the checkpoint, and where they are.
    pub checkpoint_blocks: u64,
    pub checkpoint: [Vec<Run>; 2],
    /// Of this disk: what a file has can never pass for a root.
    pub secret: Secret,
}

pub(super) type Secret = [u64; 2];

impl Root {
    pub fn write(&self) -> ExofsResult<Vec<u8>> {
        if self.checkpoint.iter().any(|pieces| pieces.len() > PIECES) {
            return Err(ExofsError::NoSpace);
        }
        let mut out = Vec::new();
        out.try_reserve_exact(BLOCK).map_err(|_| ExofsError::NoMemory)?;
        out.extend_from_slice(&ROOT);
        out.extend_from_slice(&[0; 8]);
        let numbers = [self.generation, self.blocks, self.log[0].start, self.log[0].count, self.log[1].start, self.log[1].count,
            self.sequence, self.log_at, self.checkpoint_blocks, self.secret[0], self.secret[1]];
        numbers.iter().for_each(|number| out.extend_from_slice(&number.to_le_bytes()));
        for pieces in &self.checkpoint {
            out.extend_from_slice(&(pieces.len() as u64).to_le_bytes());
            for piece in pieces {
                out.extend_from_slice(&piece.start.to_le_bytes());
                out.extend_from_slice(&piece.count.to_le_bytes());
            }
        }
        out.resize(BLOCK, 0);
        let sum = sum(&out[12..]);
        out[8..12].copy_from_slice(&sum.to_le_bytes());
        Ok(out)
    }

    /// `None`: this is not a root, or not a good one.
    pub fn read(bytes: &Bytes) -> Option<Self> {
        let mut reader = Reader(bytes);
        if *reader.array().ok()? != ROOT || reader.u32().ok()? != sum(&bytes[12..]) {
            return None;
        }
        reader.u32().ok()?;
        let mut number = || reader.u64().ok();
        let (generation, blocks) = (number()?, number()?);
        let log = [Run { start: number()?, count: number()? }, Run { start: number()?, count: number()? }];
        let (sequence, log_at, checkpoint_blocks, secret) = (number()?, number()?, number()?, [number()?, number()?]);
        let mut pieces = || {
            let count = usize::try_from(reader.u64().ok()?).ok().filter(|&count| count <= PIECES)?;
            (0..count).map(|_| reader.run().ok()).collect::<Option<Vec<Run>>>()
        };
        let checkpoint = [pieces()?, pieces()?];
        Some(Self { generation, blocks, log, sequence, log_at, checkpoint_blocks, checkpoint, secret })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records() -> Vec<Record> {
        let blob = |number| BlobId([number; 32]);
        let place = |number: u64| Place { block: 1000 + number, sum: number as u32 + 7, born: number as u32 % 3 * 0x7F_FFFF };
        alloc::vec![
            Record::Content { blob: blob(1), since: 0, size: 0, is_whole: true, places: Vec::new() },
            Record::Content { blob: blob(2), since: 9, size: 1 << 40, is_whole: false, places: (0..PLACES_AT_ONCE as u32).map(|i| (i * 3, place(i.into()))).collect() },
            Record::Gone(blob(3)),
            Record::Rights(blob(4), 70_000, Attributes { mode: 0o100_640, uid: 1000, gid: 7, label: 0x0303, ..Attributes::default() }),
            Record::NoRights(blob(5)),
            Record::Taken(Run { start: 5, count: 1 }),
            Record::Free(Run { start: u64::MAX, count: 9 }),
            Record::Kept { born: 1, died: 2, run: Run { start: 77, count: 3 } },
            Record::Clock(1 << 33),
            Record::Point(5, Point { made: 1_800_000_000, at: 3600, until: 7200 }),
            Record::PointOver(4),
            Record::Until(3),
            Record::Look,
        ]
    }

    #[test]
    fn a_save_is_read_as_it_was_written() {
        let mut batch = new_batch();
        for record in records() {
            let before = batch.len();
            record.write(&mut batch);
            assert_eq!(batch.len() - before, record.size());
        }
        seal_log(&mut batch, 77).unwrap();
        let first: &Bytes = batch[..BLOCK].try_into().unwrap();
        assert_eq!((log_blocks(first, 77), log_blocks(first, 78)), (Some(batch.len() as u64 / BLOCK as u64), None));
        let mut read = Vec::new();
        open_log(&batch, 77, &mut |record| {
            read.push(record);
            Ok(())
        })
        .unwrap();
        assert_eq!(read, records());
        assert!(!is_log(&batch, 76));
        // Any change is seen.
        for at in (0..batch.len()).step_by(97) {
            batch[at] ^= 0x10;
            assert!(!is_log(&batch, 77), "{at}");
            batch[at] ^= 0x10;
        }
    }

    #[test]
    fn a_root_and_a_table_are_read_as_they_were_written() {
        let run = |start| Run { start, count: start * 2 };
        let root = Root {
            generation: 9, blocks: 1 << 30, log: [run(100), run(200)], sequence: 55, log_at: 3, checkpoint_blocks: 12,
            checkpoint: [(1..=PIECES as u64).map(run).collect(), alloc::vec![run(7)]], secret: [11, 12],
        };
        let bytes = root.write().unwrap();
        let bytes: &Bytes = bytes[..].try_into().unwrap();
        assert_eq!(Root::read(bytes).as_ref(), Some(&root));
        let mut damaged = *bytes;
        damaged[2000] ^= 1;
        assert_eq!(Root::read(&damaged), None);
        assert_eq!(Root::read(&[0; BLOCK]), None);
        assert_eq!(Root { checkpoint: [(0..=PIECES as u64).map(run).collect(), Vec::new()], ..root }.write(), Err(ExofsError::NoSpace));

        let places = core::array::from_fn(|i| Place { block: i as u64 * 5, sum: i as u32, born: 0 });
        let table = write_table(&places);
        assert_eq!(read_table(table[..].try_into().unwrap()), places);
    }
}
