//! Clusters: which ones are free, and which one follows which.

use crate::store::{Disk, Store};
use crate::{Error, Result};
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Fat12,
    Fat16,
    Fat32,
    ExFat,
}

/// Where things are, in bytes from the start of the volume. Checked by `mount`.
#[derive(Clone, Debug)]
pub(crate) struct Layout {
    pub kind: Kind,
    pub cluster: u32,
    /// Clusters are numbered from 2.
    pub clusters: u32,
    pub table: u64,
    pub table_size: u64,
    /// Copies of the table that are kept the same.
    pub copies: u8,
    pub data: u64,
    /// FAT32: a sector with the number of free clusters.
    pub info: Option<u64>,
}

/// The clusters of a file or of a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Chain {
    /// 0: none.
    pub first: u32,
    /// exFAT: they follow each other, and the table says nothing about them.
    pub in_a_row: bool,
}

pub(crate) struct Room<D: Disk> {
    pub store: Store<D>,
    pub layout: Layout,
    /// exFAT: one bit for each cluster.
    pub bitmap: Vec<u8>,
    pub bitmap_at: Vec<u64>,
    pub free: Option<u32>,
    next: u32,
}

impl<D: Disk> Room<D> {
    pub fn new(store: Store<D>, layout: Layout) -> Self {
        Self { store, layout, bitmap: Vec::new(), bitmap_at: Vec::new(), free: None, next: 2 }
    }

    pub fn cluster_at(&self, cluster: u32) -> Result<u64> {
        if cluster < 2 || cluster - 2 >= self.layout.clusters {
            return Err(Error::Damaged);
        }
        Ok(self.layout.data + u64::from(cluster - 2) * u64::from(self.layout.cluster))
    }

    /// Place of an entry in the first copy of the table, and its size.
    fn entry_at(&self, cluster: u32) -> (u64, usize) {
        let cluster = u64::from(cluster);
        match self.layout.kind {
            Kind::Fat12 => (self.layout.table + cluster * 3 / 2, 2),
            Kind::Fat16 => (self.layout.table + cluster * 2, 2),
            Kind::Fat32 | Kind::ExFat => (self.layout.table + cluster * 4, 4),
        }
    }

    pub fn get(&mut self, cluster: u32) -> Result<u32> {
        let (at, size) = self.entry_at(cluster);
        let mut bytes = [0u8; 4];
        self.store.read(at, &mut bytes[..size])?;
        let value = u32::from_le_bytes(bytes);
        Ok(match self.layout.kind {
            Kind::Fat12 if cluster % 2 == 1 => value >> 4,
            Kind::Fat12 => value & 0xFFF,
            Kind::Fat32 => value & 0x0FFF_FFFF,
            Kind::Fat16 | Kind::ExFat => value,
        })
    }

    pub fn set(&mut self, cluster: u32, value: u32) -> Result<()> {
        let (at, size) = self.entry_at(cluster);
        let mut bytes = [0u8; 4];
        self.store.read(at, &mut bytes[..size])?;
        let old = u32::from_le_bytes(bytes);
        let new = match self.layout.kind {
            Kind::Fat12 if cluster % 2 == 1 => old & 0xF | (value & 0xFFF) << 4,
            Kind::Fat12 => old & 0xF000 | value & 0xFFF,
            // The four high bits are not ours.
            Kind::Fat32 => old & 0xF000_0000 | value & 0x0FFF_FFFF,
            Kind::Fat16 | Kind::ExFat => value,
        };
        for copy in 0..u64::from(self.layout.copies) {
            self.store.write(at + copy * self.layout.table_size, &new.to_le_bytes()[..size])?;
        }
        Ok(())
    }

    /// Any value from here up ends a chain; the seven before are bad clusters or reserved.
    const fn last(&self) -> u32 {
        match self.layout.kind {
            Kind::Fat12 => 0xFF8,
            Kind::Fat16 => 0xFFF8,
            Kind::Fat32 => 0x0FFF_FFF8,
            Kind::ExFat => 0xFFFF_FFF8,
        }
    }

    const END: u32 = u32::MAX;

    /// The cluster after this one in its chain.
    pub fn after(&mut self, cluster: u32) -> Result<Option<u32>> {
        let next = self.get(cluster)?;
        if next >= self.last() {
            return Ok(None);
        }
        self.cluster_at(next).map(|_| Some(next))
    }

    /// The clusters of a chain, at most `most`. A chain in a row has no end of its own. One that comes back on itself is
    /// seen after a few turns of its loop, and one that does not fit in the memory is an error: someone else has made this
    /// volume.
    pub fn list(&mut self, chain: Chain, most: u32) -> Result<Vec<u32>> {
        let mut found = Vec::new();
        if chain.first == 0 || most == 0 {
            return Ok(found);
        }
        self.cluster_at(chain.first)?;
        if chain.in_a_row {
            self.cluster_at(chain.first.checked_add(most - 1).ok_or(Error::Damaged)?)?;
            found.try_reserve_exact(most as usize).map_err(|_| Error::NoMemory)?;
            found.extend(chain.first..chain.first + most);
            return Ok(found);
        }
        found.push(chain.first);
        // Brent: the mark moves further and further, and a loop comes back to it.
        let (mut mark, mut moves_at) = (chain.first, 2);
        while found.len() < most as usize {
            let Some(next) = self.after(found[found.len() - 1])? else { break };
            if next == mark {
                return Err(Error::Damaged);
            }
            found.try_reserve(1).map_err(|_| Error::NoMemory)?;
            found.push(next);
            if found.len() == moves_at {
                mark = next;
                moves_at *= 2;
            }
        }
        Ok(found)
    }

    /// The whole chain. A chain with a loop is longer than the disk.
    pub fn whole(&mut self, first: u32) -> Result<Vec<u32>> {
        let most = self.layout.clusters + 1;
        let found = self.list(Chain { first, in_a_row: false }, most)?;
        if found.len() == most as usize { Err(Error::Damaged) } else { Ok(found) }
    }

    /// The whole chain of a directory. The formats say how big it can be: a longer one is there to exhaust who reads it.
    pub fn whole_directory(&mut self, first: u32) -> Result<Vec<u32>> {
        let most = (crate::volume::LARGEST_DIRECTORY as u32).div_ceil(self.layout.cluster) + 1;
        let found = self.list(Chain { first, in_a_row: false }, most)?;
        if found.len() == most as usize { Err(Error::Damaged) } else { Ok(found) }
    }

    fn is_free(&mut self, cluster: u32) -> Result<bool> {
        if self.layout.kind == Kind::ExFat {
            let bit = (cluster - 2) as usize;
            return self.bitmap.get(bit / 8).map(|byte| byte >> (bit % 8) & 1 == 0).ok_or(Error::Damaged);
        }
        Ok(self.get(cluster)? == 0)
    }

    fn mark(&mut self, cluster: u32, is_used: bool) -> Result<()> {
        let bit = (cluster - 2) as usize;
        let byte = self.bitmap.get_mut(bit / 8).ok_or(Error::Damaged)?;
        *byte = *byte & !(1 << (bit % 8)) | u8::from(is_used) << (bit % 8);
        let (value, cluster) = (*byte, self.layout.cluster as usize);
        let at = *self.bitmap_at.get(bit / 8 / cluster).ok_or(Error::Damaged)?;
        self.store.write(at + (bit / 8 % cluster) as u64, &[value])
    }

    /// Takes `count` free clusters, linked to each other, and to `before` if it is not 0. Nothing is
    /// taken if there are not enough.
    pub fn take(&mut self, count: u32, before: u32) -> Result<Vec<u32>> {
        let clusters = self.layout.clusters;
        let mut found = Vec::new();
        // The next ones first: a file is faster to read in one piece.
        let start = if before == 0 { self.next } else { before + 1 };
        for i in 0..clusters {
            if found.len() == count as usize {
                break;
            }
            let cluster = 2 + (start.wrapping_sub(2) % clusters + i) % clusters;
            if self.is_free(cluster)? {
                found.push(cluster);
            }
        }
        if found.len() < count as usize {
            return Err(Error::NoSpace);
        }
        for (i, &cluster) in found.iter().enumerate() {
            self.set(cluster, found.get(i + 1).copied().unwrap_or(Self::END))?;
            if self.layout.kind == Kind::ExFat {
                self.mark(cluster, true)?;
            }
        }
        if let (true, Some(&first)) = (before != 0, found.first()) {
            self.set(before, first)?;
        }
        self.free = self.free.map(|free| free.saturating_sub(count));
        self.next = found.last().map_or(self.next, |last| last + 1);
        Ok(found)
    }

    /// Gives clusters back.
    pub fn give_back(&mut self, clusters: &[u32]) -> Result<()> {
        for &cluster in clusters {
            self.cluster_at(cluster)?;
            if self.layout.kind == Kind::ExFat {
                self.mark(cluster, false)?;
            } else {
                self.set(cluster, 0)?;
            }
        }
        self.free = self.free.map(|free| free.saturating_add(clusters.len() as u32).min(self.layout.clusters));
        self.next = clusters.iter().copied().min().map_or(self.next, |lowest| lowest.min(self.next));
        Ok(())
    }

    /// Makes `cluster` the last one of its chain.
    pub fn end_at(&mut self, cluster: u32) -> Result<()> {
        self.set(cluster, Self::END)
    }

    /// Writes in the table a chain that was in a row, so that it can grow anywhere.
    pub fn link(&mut self, clusters: &[u32]) -> Result<()> {
        for (i, &cluster) in clusters.iter().enumerate() {
            self.set(cluster, clusters.get(i + 1).copied().unwrap_or(Self::END))?;
        }
        Ok(())
    }

    pub fn count_free(&mut self) -> Result<u32> {
        if let Some(free) = self.free {
            return Ok(free);
        }
        let mut free = 0;
        for cluster in 2..self.layout.clusters + 2 {
            free += u32::from(self.is_free(cluster)?);
        }
        self.free = Some(free);
        Ok(free)
    }

    /// Fills a new cluster of a directory with zeros.
    pub fn clear(&mut self, cluster: u32) -> Result<()> {
        let at = self.cluster_at(cluster)?;
        self.store.write_file(at, &alloc::vec![0; self.layout.cluster as usize])
    }
}
