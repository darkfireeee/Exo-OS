//! A new disk with these contents, as the kernel writes one itself: see `store/format.rs` and `store/load.rs` there. A test of
//! the kernel (`store/tests.rs`) reads what is written here.

use std::io::{self, Error, ErrorKind, Seek, SeekFrom, Write};
// The kernel, that has a test with this file, does not import them by itself.
use std::vec::Vec;

pub const BLOCK: usize = 4096;
/// The smallest disk, in blocks.
pub const SMALLEST: u64 = 512;

/// Two places for each root, and eight roots before the first place is used again.
const ROOTS: std::ops::Range<u64> = 8..24;
/// First block that a content can have.
const FIRST: u64 = 24;
/// Blocks at the end that no content has.
const TAIL: u64 = 2;
/// Where systems before this one look for their list of contents. They find that this disk is not for them.
const MARKS: [u64; 3] = [64, 128, 192];
/// A content with more blocks than this has tables.
const DIRECT: usize = 8;
const PLACE: usize = 16;
const TABLE: usize = BLOCK / PLACE;

/// What is before the records of a block, and what the record of a content has besides its places.
const BATCH: usize = 24;
const CONTENT: usize = 46;
const PLACES_AT_ONCE: usize = (BLOCK - BATCH - CONTENT) / PLACE;
/// Of the record of a run of blocks.
const RUN: usize = 17;

const GENERATION: u64 = 1;

const CRC32C: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let (mut value, mut bit) = (i as u32, 0);
        while bit < 8 {
            value = (value >> 1) ^ (0x82F6_3B78 & (value & 1).wrapping_neg());
            bit += 1;
        }
        table[i] = value;
        i += 1;
    }
    table
};

/// CRC32C, never 0.
pub fn sum(bytes: &[u8]) -> u32 {
    let crc = bytes.iter().fold(u32::MAX, |crc, &byte| (crc >> 8) ^ CRC32C[usize::from(crc as u8 ^ byte)]);
    (!crc).max(1)
}

/// Where a block is, and its checksum.
type Place = (u64, u32);
/// First block, and how many.
type Run = (u64, u64);

struct Disk<'a, T> {
    image: &'a mut T,
    blocks: u64,
    /// In order.
    reserved: Vec<Run>,
    next: u64,
}

impl<T: Write + Seek> Disk<'_, T> {
    fn write(&mut self, block: u64, bytes: &[u8]) -> io::Result<()> {
        self.image.seek(SeekFrom::Start(block * BLOCK as u64))?;
        self.image.write_all(bytes)
    }

    /// The next free block of the disk.
    fn take(&mut self) -> io::Result<u64> {
        while let Some((start, count)) = self.reserved.iter().find(|(start, count)| (*start..start + count).contains(&self.next)) {
            self.next = start + count;
        }
        self.next += 1;
        if self.next > self.blocks - TAIL { Err(too_small()) } else { Ok(self.next - 1) }
    }

    fn block(&mut self, bytes: &[u8]) -> io::Result<Place> {
        let (mut whole, block) = ([0; BLOCK], self.take()?);
        whole[..bytes.len()].copy_from_slice(bytes);
        self.write(block, &whole)?;
        Ok((block, sum(&whole)))
    }

    /// What nobody has.
    fn free(&self) -> Vec<Run> {
        let mut out = Vec::new();
        let mut from = self.next;
        for &(start, count) in self.reserved.iter().chain([&(self.blocks - TAIL, 0)]).filter(|(start, count)| start + count >= self.next) {
            if start > from {
                out.push((from, start - from));
            }
            from = from.max(start + count);
        }
        out
    }
}

fn too_small() -> Error {
    Error::new(ErrorKind::StorageFull, "the image is too small for these files")
}

fn write_place(out: &mut Vec<u8>, (block, sum): Place, index: u32) {
    out.extend_from_slice(&block.to_le_bytes());
    out.extend_from_slice(&sum.to_le_bytes());
    out.extend_from_slice(&index.to_le_bytes());
}

/// How many places the record of a content has.
fn places_of(size: usize) -> usize {
    let blocks = size.div_ceil(BLOCK);
    if blocks > DIRECT { blocks.div_ceil(TABLE) } else { blocks }
}

/// The sizes of the records of a content.
fn records_of(size: usize) -> impl Iterator<Item = usize> {
    let places = places_of(size);
    (0..places.div_ceil(PLACES_AT_ONCE).max(1)).map(move |i| CONTENT + PLACE * (places - i * PLACES_AT_ONCE).min(PLACES_AT_ONCE))
}

/// The records of a checkpoint, each one whole in its block.
struct Batches(Vec<Vec<u8>>);

impl Batches {
    fn count(sizes: impl Iterator<Item = usize>) -> u64 {
        let (mut blocks, mut used) = (1, BATCH);
        for size in sizes {
            if used + size > BLOCK {
                (blocks, used) = (blocks + 1, BATCH);
            }
            used += size;
        }
        blocks
    }

    fn add(&mut self, record: &[u8]) {
        if self.0.last().is_none_or(|batch| batch.len() + record.len() > BLOCK) {
            self.0.push(Vec::from([0; BATCH]));
        }
        if let Some(batch) = self.0.last_mut() {
            batch.extend_from_slice(record);
        }
    }
}

/// Writes the contents, and all that says where they are. `secret`: random, of this disk only.
pub fn write_store<T: Write + Seek>(image: &mut T, blocks: u64, secret: [u64; 2], contents: &[([u8; 32], &[u8])]) -> io::Result<()> {
    if blocks < SMALLEST {
        return Err(too_small());
    }
    // The list first: how long it is only depends on the sizes. It has a copy of the root before it, and what is free after.
    let sizes = contents.iter().flat_map(|(_, content)| records_of(content.len())).chain([RUN; 8]);
    let checkpoint = 1 + Batches::count(sizes);
    let log = (blocks / 256).clamp(8, 2048);
    let rooms = [MARKS[2] + 1, blocks / 2].map(|start| ((start, log), (start + log, checkpoint)));
    let mut reserved: Vec<Run> = MARKS.map(|mark| (mark, 1)).into_iter().chain(rooms.iter().flat_map(|(log, checkpoint)| [*log, *checkpoint])).collect();
    reserved.sort_unstable();
    if reserved.windows(2).any(|two| two[0].0 + two[0].1 > two[1].0) || reserved.last().is_some_and(|(start, count)| start + count > blocks - TAIL) {
        return Err(too_small());
    }

    let mut disk = Disk { image, blocks, reserved, next: FIRST };
    let mut batches = Batches(Vec::new());
    for (blob, content) in contents {
        let mut places = content.chunks(BLOCK).map(|bytes| disk.block(bytes)).collect::<io::Result<Vec<Place>>>()?;
        if places.len() > DIRECT {
            let tables = places.chunks(TABLE).map(|places| {
                let mut table = Vec::with_capacity(BLOCK);
                places.iter().for_each(|&place| write_place(&mut table, place, 0));
                disk.block(&table)
            });
            places = tables.collect::<io::Result<_>>()?;
        }
        let mut indexed = (0u32..).zip(places).peekable();
        for is_first in std::iter::once(true).chain(std::iter::repeat(false)) {
            if !is_first && indexed.peek().is_none() {
                break;
            }
            let some: Vec<(u32, Place)> = indexed.by_ref().take(PLACES_AT_ONCE).collect();
            let mut record = Vec::from([1]);
            record.extend_from_slice(blob);
            record.extend_from_slice(&(content.len() as u64).to_le_bytes());
            record.push(u8::from(is_first));
            record.extend_from_slice(&(some.len() as u32).to_le_bytes());
            some.into_iter().for_each(|(index, place)| write_place(&mut record, place, index));
            batches.add(&record);
        }
    }
    for (start, count) in disk.free() {
        let mut record = Vec::from([6]);
        record.extend_from_slice(&start.to_le_bytes());
        record.extend_from_slice(&count.to_le_bytes());
        batches.add(&record);
    }

    let root = root(blocks, rooms.map(|(log, _)| log), rooms.map(|(_, checkpoint)| checkpoint), secret);
    batches.0.resize((checkpoint - 1) as usize, Vec::from([0; BATCH]));
    for (_, (start, _)) in rooms {
        disk.write(start, &root)?;
        for (index, batch) in (1..).zip(&batches.0) {
            disk.write(start + index, &sealed(batch, index))?;
        }
    }
    // Every place of a root has one: one that is missing would tell that a newer one was lost.
    ROOTS.into_iter().try_for_each(|place| disk.write(place, &root))?;
    MARKS.into_iter().try_for_each(|place| disk.write(place, &mark(secret)))
}

fn sealed(batch: &[u8], index: u64) -> [u8; BLOCK] {
    let mut out = [0; BLOCK];
    out[..batch.len()].copy_from_slice(batch);
    out[..4].copy_from_slice(b"EXC3");
    out[8..16].copy_from_slice(&(GENERATION << 32 | index).to_le_bytes());
    out[16..24].copy_from_slice(&(batch.len() as u64).to_le_bytes());
    let sum = sum(&out[8..]);
    out[4..8].copy_from_slice(&sum.to_le_bytes());
    out
}

fn root(blocks: u64, [first, second]: [Run; 2], checkpoints: [Run; 2], secret: [u64; 2]) -> [u8; BLOCK] {
    let mut out = b"EXOFS3RT\0\0\0\0\0\0\0\0".to_vec();
    let numbers = [GENERATION, blocks, first.0, first.1, second.0, second.1, 1, 0, checkpoints[0].1, secret[0], secret[1]];
    let copies = checkpoints.into_iter().flat_map(|(start, count)| [1, start, count]);
    numbers.into_iter().chain(copies).for_each(|number| out.extend_from_slice(&number.to_le_bytes()));
    out.resize(BLOCK, 0);
    let sum = sum(&out[12..]);
    out[8..12].copy_from_slice(&sum.to_le_bytes());
    std::array::from_fn(|i| out[i])
}

/// The list of contents of the systems before this one, with a version that they do not know.
fn mark(secret: [u64; 2]) -> [u8; BLOCK] {
    const HEADER: usize = 72;
    let mut out = [0; BLOCK];
    out[..4].copy_from_slice(&0x4558_4F49u32.to_le_bytes());
    out[4..6].copy_from_slice(&3u16.to_le_bytes());
    out[8..16].copy_from_slice(&1u64.to_le_bytes());
    out[32..40].copy_from_slice(&(HEADER as u64).to_le_bytes());
    let hash = blake3::hash(&out[..40]);
    out[40..HEADER].copy_from_slice(hash.as_bytes());
    let own = &mut out[HEADER..];
    own[..8].copy_from_slice(b"EXOFS3MK");
    for (at, number) in [(8, secret[0]), (16, secret[1]), (24, 1)] {
        own[at..at + 8].copy_from_slice(&number.to_le_bytes());
    }
    let sum = sum(&own[..32]);
    own[32..36].copy_from_slice(&sum.to_le_bytes());
    out
}
