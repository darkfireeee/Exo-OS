//! Bytes of a volume. The table of clusters and the directories go through a small cache, that is
//! written when the caller says so; the contents of the files go straight to the disk.

use crate::{Error, Result};
use alloc::vec::Vec;

pub trait Disk {
    /// Bytes of a block: a power of two, from 512 to 4096.
    fn block_size(&self) -> usize;
    fn blocks(&self) -> u64;
    /// `out` is made of whole blocks.
    fn read(&mut self, block: u64, out: &mut [u8]) -> Result<()>;
    fn write(&mut self, block: u64, data: &[u8]) -> Result<()>;
    /// Returns once everything written is safe from a power cut.
    fn flush(&mut self) -> Result<()>;
    fn is_read_only(&self) -> bool {
        false
    }
}

/// Size of a piece of the cache, and how many there are.
const PIECE: u64 = 4096;
const PIECES: usize = 64;
/// Read at once for a program that reads a file from one end to the other in smaller parts.
const AHEAD: usize = 64 * 1024;

struct Piece {
    at: u64,
    bytes: Vec<u8>,
    is_changed: bool,
    used: u64,
}

pub(crate) struct Store<D: Disk> {
    pub disk: D,
    /// Where the volume starts on the disk, and its size, in bytes.
    start: u64,
    size: u64,
    cache: Vec<Piece>,
    turn: u64,
    /// Contents that were read before they were asked for, and where they are.
    ahead: (u64, Vec<u8>),
    /// Where the last read of a file ended.
    next: u64,
}

impl<D: Disk> Store<D> {
    pub fn new(disk: D) -> Self {
        let size = disk.blocks().saturating_mul(disk.block_size() as u64);
        Self { disk, start: 0, size, cache: Vec::new(), turn: 0, ahead: (0, Vec::new()), next: 0 }
    }

    /// Goes to another part of the disk.
    pub fn move_to(&mut self, start: u64, size: u64) -> Result<()> {
        let whole = self.disk.blocks().saturating_mul(self.disk.block_size() as u64);
        if start % self.disk.block_size() as u64 != 0 || start.checked_add(size).is_none_or(|end| end > whole) {
            return Err(Error::Damaged);
        }
        self.cache.clear();
        self.ahead.1.clear();
        (self.start, self.size) = (start, size);
        Ok(())
    }

    pub const fn size(&self) -> u64 {
        self.size
    }

    fn check(&self, at: u64, size: usize) -> Result<()> {
        at.checked_add(size as u64).filter(|end| *end <= self.size).map(drop).ok_or(Error::Damaged)
    }

    /// Blocks that hold `size` bytes at `at`: the first one, the number of bytes before `at`, and the
    /// size of all of them.
    fn blocks_around(&self, at: u64, size: usize) -> (u64, usize, usize) {
        let block = self.disk.block_size();
        let on_disk = self.start + at;
        let before = (on_disk % block as u64) as usize;
        (on_disk / block as u64, before, (before + size).next_multiple_of(block))
    }

    fn piece(&mut self, at: u64) -> Result<&mut Piece> {
        self.turn += 1;
        if let Some(i) = self.cache.iter().position(|piece| piece.at == at) {
            self.cache[i].used = self.turn;
            return Ok(&mut self.cache[i]);
        }
        let size = PIECE.min(self.size - at) as usize;
        let mut bytes = alloc::vec![0; size];
        self.read_data(at, &mut bytes)?;
        if self.cache.len() == PIECES {
            let oldest = (0..PIECES).min_by_key(|&i| self.cache[i].used).unwrap_or(0);
            if self.cache[oldest].is_changed {
                // The order only matters between two calls to `write_back`.
                self.write_back()?;
            }
            self.cache.swap_remove(oldest);
        }
        self.cache.push(Piece { at, bytes, is_changed: false, used: self.turn });
        self.cache.last_mut().ok_or(Error::Damaged)
    }

    pub fn read(&mut self, at: u64, out: &mut [u8]) -> Result<()> {
        self.check(at, out.len())?;
        let mut done = 0;
        while done < out.len() {
            let (here, inside) = (at + done as u64, ((at + done as u64) % PIECE) as usize);
            let piece = self.piece(here - inside as u64)?;
            let part = (piece.bytes.len() - inside).min(out.len() - done);
            out[done..done + part].copy_from_slice(&piece.bytes[inside..inside + part]);
            done += part;
        }
        Ok(())
    }

    /// Stays in memory until [`Self::write_back`].
    pub fn write(&mut self, at: u64, data: &[u8]) -> Result<()> {
        self.check(at, data.len())?;
        let mut done = 0;
        while done < data.len() {
            let (here, inside) = (at + done as u64, ((at + done as u64) % PIECE) as usize);
            let piece = self.piece(here - inside as u64)?;
            let part = (piece.bytes.len() - inside).min(data.len() - done);
            piece.is_changed |= piece.bytes[inside..inside + part] != data[done..done + part];
            piece.bytes[inside..inside + part].copy_from_slice(&data[done..done + part]);
            done += part;
        }
        Ok(())
    }

    /// What was changed before this call is on the disk before what changes after it.
    pub fn write_back(&mut self) -> Result<()> {
        self.cache.sort_unstable_by_key(|piece| piece.at);
        for i in 0..self.cache.len() {
            if self.cache[i].is_changed {
                let (at, bytes) = (self.cache[i].at, core::mem::take(&mut self.cache[i].bytes));
                let written = self.write_data(at, &bytes);
                self.cache[i].bytes = bytes;
                written?;
                self.cache[i].is_changed = false;
            }
        }
        Ok(())
    }

    /// Reads the content of a file.
    pub fn read_file(&mut self, at: u64, out: &mut [u8]) -> Result<()> {
        let is_next = at == self.next;
        self.next = at.saturating_add(out.len() as u64);
        let mut inside = |(start, bytes): &(u64, Vec<u8>)| {
            let from = usize::try_from(at.checked_sub(*start)?).ok()?;
            out.copy_from_slice(bytes.get(from..from.checked_add(out.len())?)?);
            Some(())
        };
        if inside(&self.ahead).is_some() {
            return Ok(());
        }
        let size = self.size.saturating_sub(at).min(AHEAD as u64) as usize;
        if !is_next || out.len() >= size {
            return self.read_data(at, out);
        }
        let mut bytes = core::mem::take(&mut self.ahead.1);
        bytes.resize(size, 0);
        self.read_data(at, &mut bytes)?;
        out.copy_from_slice(&bytes[..out.len()]);
        self.ahead = (at, bytes);
        Ok(())
    }

    pub fn read_data(&mut self, at: u64, out: &mut [u8]) -> Result<()> {
        self.check(at, out.len())?;
        let (block, before, size) = self.blocks_around(at, out.len());
        if before == 0 && size == out.len() {
            return self.disk.read(block, out);
        }
        let mut blocks = alloc::vec![0; size];
        self.disk.read(block, &mut blocks)?;
        out.copy_from_slice(&blocks[before..before + out.len()]);
        Ok(())
    }

    /// Writes the content of a file. A small cluster may share a piece of the cache with a directory.
    pub fn write_file(&mut self, at: u64, data: &[u8]) -> Result<()> {
        self.check(at, data.len())?;
        let end = at + data.len() as u64;
        for piece in &mut self.cache {
            let (from, to) = (at.max(piece.at), end.min(piece.at + piece.bytes.len() as u64));
            if from < to {
                let (inside, wanted) = ((from - piece.at) as usize, (from - at) as usize);
                let size = (to - from) as usize;
                piece.bytes[inside..inside + size].copy_from_slice(&data[wanted..wanted + size]);
            }
        }
        self.write_data(at, data)
    }

    fn write_data(&mut self, at: u64, data: &[u8]) -> Result<()> {
        self.check(at, data.len())?;
        if at < self.ahead.0 + self.ahead.1.len() as u64 && self.ahead.0 < at + data.len() as u64 {
            self.ahead.1.clear();
        }
        let (block, before, size) = self.blocks_around(at, data.len());
        if before == 0 && size == data.len() {
            return self.disk.write(block, data);
        }
        let mut blocks = alloc::vec![0; size];
        self.disk.read(block, &mut blocks)?;
        blocks[before..before + data.len()].copy_from_slice(data);
        self.disk.write(block, &blocks)
    }
}
