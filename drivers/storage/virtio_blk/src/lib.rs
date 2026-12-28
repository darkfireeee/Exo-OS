#![no_std]

#[cfg(test)]
extern crate alloc;

pub mod hal;
pub mod legacy_pci;
pub mod virtqueue;

use hal::{ExoHal, Region};
use legacy_pci::LegacyPciTransport;
use virtio_drivers::device::blk::{VirtIOBlk, SECTOR_SIZE};
use virtio_drivers::Error as VirtioError;

const EXOFS_BLOCK_SIZE: usize = 4096;
const SECTORS_PER_EXOFS_BLOCK: u64 = (EXOFS_BLOCK_SIZE / SECTOR_SIZE) as u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExoVirtioBlkError {
    InvalidBuffer,
    OutOfBounds,
    ReadOnly,
    CapacityOverflow,
    Transport(VirtioError),
    /// No memory that the device can reach.
    NoMemory,
}

impl From<VirtioError> for ExoVirtioBlkError {
    fn from(value: VirtioError) -> Self {
        Self::Transport(value)
    }
}

/// Pages of the largest request: 256 KiB.
const REGION_PAGES: usize = 64;
const REGION_BYTES: usize = REGION_PAGES * virtio_drivers::PAGE_SIZE;

enum Backend {
    LegacyPci(VirtIOBlk<ExoHal, LegacyPciTransport>, Region, u16),
    #[cfg(test)]
    Sparse(test_backend::SparseBackend),
}

pub struct ExoVirtioBlkDevice {
    backend: Backend,
}

impl ExoVirtioBlkDevice {
    pub fn new_legacy_pci(io_base: u16) -> Result<Self, ExoVirtioBlkError> {
        let block = VirtIOBlk::<ExoHal, _>::new(LegacyPciTransport::new(io_base))?;
        if block.readonly() {
            return Err(ExoVirtioBlkError::ReadOnly);
        }
        let region = Region::new(REGION_PAGES).ok_or(ExoVirtioBlkError::NoMemory)?;
        Ok(Self { backend: Backend::LegacyPci(block, region, io_base) })
    }

    /// Whoever used it has stopped anywhere, maybe while the device was at work: it forgets all that it was asked, and starts
    /// again with a new queue.
    pub fn start_again(&mut self) -> Result<(), ExoVirtioBlkError> {
        match &mut self.backend {
            Backend::LegacyPci(block, _, io_base) => {
                // The first thing that it does is to stop the device.
                let new = VirtIOBlk::new(LegacyPciTransport::new(*io_base))?;
                // The former queue may be in any state, and its end would stop the device: its few pages are lost.
                core::mem::forget(core::mem::replace(block, new));
                hal::give_back_shared();
                Ok(())
            }
            #[cfg(test)]
            Backend::Sparse(_) => Ok(()),
        }
    }

    #[cfg(test)]
    pub fn new_test_sparse(base_address: usize, disk_capacity_bytes: usize) -> Self {
        Self {
            backend: Backend::Sparse(test_backend::SparseBackend::new(
                base_address,
                disk_capacity_bytes,
            )),
        }
    }

    pub fn block_size(&self) -> u32 {
        EXOFS_BLOCK_SIZE as u32
    }

    pub fn total_blocks(&self) -> u64 {
        match &self.backend {
            Backend::LegacyPci(block, ..) => block.capacity() / SECTORS_PER_EXOFS_BLOCK,
            #[cfg(test)]
            Backend::Sparse(sparse) => sparse.total_blocks(),
        }
    }

    /// The first sector of these blocks, if all of them are on the disk.
    fn sector_of(&self, block_id: u64, bytes: usize) -> Result<usize, ExoVirtioBlkError> {
        if bytes == 0 || bytes % EXOFS_BLOCK_SIZE != 0 {
            return Err(ExoVirtioBlkError::InvalidBuffer);
        }
        let end = block_id.checked_add((bytes / EXOFS_BLOCK_SIZE) as u64);
        if end.is_none_or(|end| end > self.total_blocks()) {
            return Err(ExoVirtioBlkError::OutOfBounds);
        }
        let sector = block_id.checked_mul(SECTORS_PER_EXOFS_BLOCK).ok_or(ExoVirtioBlkError::CapacityOverflow)?;
        usize::try_from(sector).map_err(|_| ExoVirtioBlkError::OutOfBounds)
    }

    /// Reads blocks that follow each other, as many as `buf` holds.
    pub fn read_blocks(&mut self, block_id: u64, buf: &mut [u8]) -> Result<(), ExoVirtioBlkError> {
        let mut sector = self.sector_of(block_id, buf.len())?;
        match &mut self.backend {
            Backend::LegacyPci(block, region, _) => {
                for part in buf.chunks_mut(region.len()) {
                    let bytes = region.bytes(part.len());
                    block.read_blocks(sector, bytes)?;
                    part.copy_from_slice(bytes);
                    sector += part.len() / SECTOR_SIZE;
                }
                Ok(())
            }
            #[cfg(test)]
            Backend::Sparse(sparse) => (block_id..).zip(buf.chunks_mut(EXOFS_BLOCK_SIZE)).try_for_each(|(id, part)| sparse.read_block(id, part)),
        }
    }

    /// Writes blocks that follow each other.
    pub fn write_blocks(&mut self, block_id: u64, buf: &[u8]) -> Result<(), ExoVirtioBlkError> {
        let mut sector = self.sector_of(block_id, buf.len())?;
        match &mut self.backend {
            Backend::LegacyPci(block, region, _) => {
                for part in buf.chunks(region.len()) {
                    let bytes = region.bytes(part.len());
                    bytes.copy_from_slice(part);
                    block.write_blocks(sector, bytes)?;
                    sector += part.len() / SECTOR_SIZE;
                }
                Ok(())
            }
            #[cfg(test)]
            Backend::Sparse(sparse) => (block_id..).zip(buf.chunks(EXOFS_BLOCK_SIZE)).try_for_each(|(id, part)| sparse.write_block(id, part)),
        }
    }

    pub fn flush(&mut self) -> Result<(), ExoVirtioBlkError> {
        match &mut self.backend {
            Backend::LegacyPci(block, ..) => {
                block.flush()?;
                Ok(())
            }
            #[cfg(test)]
            Backend::Sparse(_) => Ok(()),
        }
    }
}


#[cfg(test)]
mod test_backend {
    use super::{ExoVirtioBlkError, EXOFS_BLOCK_SIZE};
    use alloc::boxed::Box;
    use alloc::collections::BTreeMap;
    use spin::Mutex;

    pub struct SparseBackend {
        capacity_bytes: usize,
        block_size: usize,
        internal_storage: Mutex<BTreeMap<u64, Box<[u8]>>>,
        _base_address: usize,
    }

    impl SparseBackend {
        pub fn new(base_address: usize, disk_capacity_bytes: usize) -> Self {
            Self {
                capacity_bytes: disk_capacity_bytes,
                block_size: EXOFS_BLOCK_SIZE,
                internal_storage: Mutex::new(BTreeMap::new()),
                _base_address: base_address,
            }
        }

        pub fn total_blocks(&self) -> u64 {
            (self.capacity_bytes / self.block_size) as u64
        }

        pub fn read_block(
            &mut self,
            block_id: u64,
            buf: &mut [u8],
        ) -> Result<(), ExoVirtioBlkError> {
            let bs = self.block_size;
            if buf.len() != bs {
                return Err(ExoVirtioBlkError::InvalidBuffer);
            }
            let offset = (block_id as usize)
                .checked_mul(bs)
                .ok_or(ExoVirtioBlkError::OutOfBounds)?;

            let storage = self.internal_storage.lock();
            if offset
                .checked_add(bs)
                .ok_or(ExoVirtioBlkError::OutOfBounds)?
                > self.capacity_bytes
            {
                return Err(ExoVirtioBlkError::OutOfBounds);
            }

            if let Some(block) = storage.get(&block_id) {
                buf.copy_from_slice(block);
            } else {
                buf.fill(0);
            }
            Ok(())
        }

        pub fn write_block(&mut self, block_id: u64, buf: &[u8]) -> Result<(), ExoVirtioBlkError> {
            let bs = self.block_size;
            if buf.len() != bs {
                return Err(ExoVirtioBlkError::InvalidBuffer);
            }
            let offset = (block_id as usize)
                .checked_mul(bs)
                .ok_or(ExoVirtioBlkError::OutOfBounds)?;

            let mut storage = self.internal_storage.lock();
            if offset
                .checked_add(bs)
                .ok_or(ExoVirtioBlkError::OutOfBounds)?
                > self.capacity_bytes
            {
                return Err(ExoVirtioBlkError::OutOfBounds);
            }

            let block = storage
                .entry(block_id)
                .or_insert_with(|| alloc::vec![0u8; bs].into_boxed_slice());
            block.copy_from_slice(buf);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ExoVirtioBlkDevice, ExoVirtioBlkError};

    #[test]
    fn sparse_backend_reads_zero_for_unwritten_blocks() {
        let mut dev = ExoVirtioBlkDevice::new_test_sparse(0x1000_0000, 16 * 4096);
        let mut buf = [0xAA; 4096];
        dev.read_blocks(3, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn sparse_backend_roundtrip_persists_written_block() {
        let mut dev = ExoVirtioBlkDevice::new_test_sparse(0x1000_0000, 16 * 4096);
        let mut write = [0u8; 4096];
        for (i, byte) in write.iter_mut().enumerate() {
            *byte = (i & 0xFF) as u8;
        }
        dev.write_blocks(2, &write).unwrap();

        let mut read = [0u8; 4096];
        dev.read_blocks(2, &mut read).unwrap();
        assert_eq!(read, write);
    }

    #[test]
    fn sparse_backend_stress_multiple_blocks_roundtrip() {
        const BLOCKS: u64 = 256;

        let mut dev = ExoVirtioBlkDevice::new_test_sparse(0x1000_0000, BLOCKS as usize * 4096);

        for block_id in 0..BLOCKS {
            let fill = (block_id & 0xFF) as u8;
            let write = [fill; 4096];
            dev.write_blocks(block_id, &write).unwrap();
        }

        for block_id in 0..BLOCKS {
            let fill = (block_id & 0xFF) as u8;
            let mut read = [0u8; 4096];
            dev.read_blocks(block_id, &mut read).unwrap();
            assert!(read.iter().all(|&b| b == fill));
        }
    }

    #[test]
    fn many_blocks_at_once_and_never_past_the_end() {
        let mut dev = ExoVirtioBlkDevice::new_test_sparse(0x1000_0000, 300 * 4096);
        let content: alloc::vec::Vec<u8> = (0..200 * 4096).map(|i| (i / 4096 + i) as u8).collect();
        dev.write_blocks(100, &content).unwrap();
        let mut read = alloc::vec![0; content.len()];
        dev.read_blocks(100, &mut read).unwrap();
        assert!(read == content);
        assert_eq!(dev.write_blocks(101, &content), Err(ExoVirtioBlkError::OutOfBounds));
        assert_eq!(dev.read_blocks(u64::MAX, &mut read), Err(ExoVirtioBlkError::OutOfBounds));
        assert_eq!(dev.read_blocks(0, &mut read[..100]), Err(ExoVirtioBlkError::InvalidBuffer));
        assert_eq!(dev.write_blocks(0, &[]), Err(ExoVirtioBlkError::InvalidBuffer));
    }
}
