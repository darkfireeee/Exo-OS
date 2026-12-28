//! A disk that is noise without its key (`exo-fscrypt`). ExoFS works on it as on any other one, and nothing of what it writes
//! can be forgotten in clear.
//!
//! The kernel never sees the password: `exo-boot` has asked for it, has checked it, and has given the key of the disk, that
//! is erased from there as soon as it is taken.

use alloc::sync::Arc;
use exo_fscrypt::{closed_key, superblock, wipe, DiskCipher};

use crate::fs::exofs::cache::blob_cache::contiguous_buffer;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::storage::superblock::{incompat_flags, ExoSuperblockDisk};
use crate::fs::exofs::store::BLOCK;
use crate::scheduler::sync::spinlock::SpinLock;

use super::virtio_adapter;

const _: () = {
    use core::mem::offset_of;
    assert!(superblock::MAGIC.as_slice().len() == 4 && offset_of!(ExoSuperblockDisk, magic) == 0);
    assert!(offset_of!(ExoSuperblockDisk, incompat_flags) == superblock::FLAGS_AT);
    assert!(offset_of!(ExoSuperblockDisk, _pad1) == superblock::KEY_AT);
    assert!(incompat_flags::ENCRYPTION == superblock::ENCRYPTED);
    assert!(core::mem::size_of::<ExoSuperblockDisk>() == superblock::SIZE);
};

/// The key that `exo-boot` has given, until the root disk is found.
static KEY: SpinLock<Option<[u8; 32]>> = SpinLock::new(None);

pub fn keep_key(key: [u8; 32]) {
    *KEY.lock() = Some(key);
}

struct EncryptedDisk {
    disk: Arc<dyn BlockDevice>,
    cipher: DiskCipher,
}

impl EncryptedDisk {
    fn is_clear(&self, lba: u64, block: &[u8]) -> bool {
        let size = u64::from(self.disk.block_size());
        DiskCipher::is_clear(lba.saturating_mul(size), self.disk.total_blocks().saturating_mul(size), block)
    }
}

impl BlockDevice for EncryptedDisk {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        self.disk.read_block(lba, buf)?;
        if !self.is_clear(lba, buf) {
            self.cipher.decrypt(lba, buf);
        }
        Ok(())
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        if self.is_clear(lba, buf) {
            return self.disk.write_block(lba, buf);
        }
        let mut block = contiguous_buffer(buf.len())?;
        block.extend_from_slice(buf);
        self.cipher.encrypt(lba, &mut block);
        self.disk.write_block(lba, &block)
    }

    fn read_blocks(&self, lba: u64, out: &mut [u8]) -> ExofsResult<()> {
        self.disk.read_blocks(lba, out)?;
        for (lba, block) in (lba..).zip(out.chunks_exact_mut(self.disk.block_size() as usize)) {
            if !self.is_clear(lba, block) {
                self.cipher.decrypt(lba, block);
            }
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, bytes: &[u8]) -> ExofsResult<()> {
        let mut blocks = contiguous_buffer(bytes.len())?;
        blocks.extend_from_slice(bytes);
        for (lba, block) in (lba..).zip(blocks.chunks_exact_mut(self.disk.block_size() as usize)) {
            if !self.is_clear(lba, block) {
                self.cipher.encrypt(lba, block);
            }
        }
        self.disk.write_blocks(lba, &blocks)
    }

    fn block_size(&self) -> u32 {
        self.disk.block_size()
    }

    fn total_blocks(&self) -> u64 {
        self.disk.total_blocks()
    }

    fn flush(&self) -> ExofsResult<()> {
        self.disk.flush()
    }
}

fn is_encrypted(disk: &dyn BlockDevice) -> ExofsResult<bool> {
    const SECOND: u64 = 12 * 1024;
    let size = disk.block_size();
    let mut block = contiguous_buffer(size.max(superblock::SIZE as u32) as usize)?;
    block.resize(size as usize, 0);
    // The first superblock, or the second one if it is damaged.
    for offset in [0, SECOND] {
        let lba = offset / u64::from(size);
        if lba < disk.total_blocks() {
            disk.read_block(lba, &mut block)?;
            if block.starts_with(&superblock::MAGIC) {
                return Ok(closed_key(&block).is_some());
            }
        }
    }
    Ok(false)
}

/// Puts the key between ExoFS and the root disk, if it is encrypted. Without the key, the disk is refused: it would look like
/// an empty one, and be written over.
pub fn unlock_root() -> ExofsResult<()> {
    let key = KEY.lock().take();
    let Some(disk) = virtio_adapter::current_global_disk() else { return Ok(()) };
    if is_encrypted(&*disk)? {
        // The blocks are numbered as the tool that has made the disk did.
        if disk.block_size() as usize != BLOCK {
            return Err(ExofsError::InvalidState);
        }
        let mut key = key.ok_or(ExofsError::PermissionDenied)?;
        virtio_adapter::replace_global_disk(Arc::new(EncryptedDisk { disk, cipher: DiskCipher::new(&key) }));
        wipe(&mut key);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    struct Ram(SpinLock<Vec<u8>>);

    const BLOCK: usize = 4096;
    const BLOCKS: usize = 600;

    impl BlockDevice for Ram {
        fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
            buf.copy_from_slice(&self.0.lock()[lba as usize * BLOCK..][..BLOCK]);
            Ok(())
        }
        fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
            self.0.lock()[lba as usize * BLOCK..][..BLOCK].copy_from_slice(buf);
            Ok(())
        }
        fn block_size(&self) -> u32 {
            BLOCK as u32
        }
        fn total_blocks(&self) -> u64 {
            BLOCKS as u64
        }
        fn flush(&self) -> ExofsResult<()> {
            Ok(())
        }
    }

    /// Whoever takes the disk out of the machine sees no name and no content, wherever they were written.
    #[test]
    fn nothing_is_forgotten_in_clear() {
        let raw = Arc::new(Ram(SpinLock::new(vec![0; BLOCK * BLOCKS])));
        let disk = EncryptedDisk { disk: raw.clone(), cipher: DiskCipher::new(&[3; 32]) };
        let secret = vec![b'S'; BLOCK];
        for lba in 0..BLOCKS as u64 {
            disk.write_block(lba, &secret).unwrap();
        }
        assert!(!raw.0.lock().windows(4).any(|part| part == b"SSSS"));
        let mut block = vec![0; BLOCK];
        for lba in 0..BLOCKS as u64 {
            disk.read_block(lba, &mut block).unwrap();
            assert_eq!(block, secret, "{lba}");
        }
        // A superblock stays readable at its three places, and only there.
        let mut superblock = vec![0u8; BLOCK];
        superblock[..4].copy_from_slice(&superblock::MAGIC);
        for (lba, is_clear) in [(0, true), (3, true), (BLOCKS as u64 - 1, true), (1, false), (77, false)] {
            disk.write_block(lba, &superblock).unwrap();
            raw.read_block(lba, &mut block).unwrap();
            assert_eq!(block == superblock, is_clear, "{lba}");
            disk.read_block(lba, &mut block).unwrap();
            assert_eq!(block, superblock);
        }
    }
}
