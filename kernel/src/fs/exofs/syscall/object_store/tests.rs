//! Unit tests of the store.

use alloc::vec::Vec;

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::virtio_adapter;

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::load::load_catalog_from_global_disk;
use super::read::{load_blob_data_if_available, load_blob_pages_if_available, lookup_mapping};
use super::store::OBJECT_STORE;
use super::write::{free_blob_mapping, persist_blob_data_if_disk};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use alloc::sync::Arc;
use alloc::vec;
use spin::Mutex;

struct MockBlockDevice {
    storage: Mutex<Vec<u8>>,
    block_size: u32,
}

impl MockBlockDevice {
    fn new(block_size: u32, blocks: usize) -> Self {
        Self {
            storage: Mutex::new(vec![0u8; block_size as usize * blocks]),
            block_size,
        }
    }
}

impl BlockDevice for MockBlockDevice {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        let block_size = self.block_size as usize;
        if buf.len() != block_size {
            return Err(ExofsError::InvalidArgument);
        }
        let start = lba as usize * block_size;
        let end = start.saturating_add(block_size);
        let storage = self.storage.lock();
        if end > storage.len() {
            return Err(ExofsError::IoError);
        }
        buf.copy_from_slice(&storage[start..end]);
        Ok(())
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        let block_size = self.block_size as usize;
        if buf.len() != block_size {
            return Err(ExofsError::InvalidArgument);
        }
        let start = lba as usize * block_size;
        let end = start.saturating_add(block_size);
        let mut storage = self.storage.lock();
        if end > storage.len() {
            return Err(ExofsError::IoError);
        }
        storage[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn total_blocks(&self) -> u64 {
        self.storage.lock().len() as u64 / self.block_size as u64
    }

    fn flush(&self) -> ExofsResult<()> {
        Ok(())
    }
}

#[test]
fn persist_then_reload_roundtrip() {
    let device: Arc<dyn BlockDevice> = Arc::new(MockBlockDevice::new(512, 256));
    virtio_adapter::set_global_disk_for_test(device);
    OBJECT_STORE.reset_all();

    let blob_id = BlobId([0x5A; 32]);
    let payload = b"persisted object payload for exofs".to_vec();

    assert!(persist_blob_data_if_disk(blob_id, &payload, true).test_unwrap());
    let reloaded = load_blob_data_if_available(&blob_id).test_unwrap();
    assert_eq!(reloaded.test_unwrap(), payload);

    OBJECT_STORE.reset_all();
    assert!(load_catalog_from_global_disk().test_unwrap());
    let reloaded_after_catalog = load_blob_data_if_available(&blob_id).test_unwrap();
    assert_eq!(reloaded_after_catalog.test_unwrap(), payload);

    virtio_adapter::clear_global_disk_for_test();
    OBJECT_STORE.reset_all();
}

#[test]
fn a_damaged_file_is_refused_instead_of_read_wrong() {
    let device = Arc::new(MockBlockDevice::new(512, 256));
    virtio_adapter::set_global_disk_for_test(device.clone());
    OBJECT_STORE.reset_all();
    let blob_id = BlobId([0x5C; 32]);
    let payload: Vec<u8> = (0..1300u32).map(|i| (i * 31 >> 3) as u8).collect();
    assert!(persist_blob_data_if_disk(blob_id, &payload, true).test_unwrap());
    let mapping = lookup_mapping(&blob_id).test_unwrap().test_unwrap();
    assert_ne!(mapping.checksum, 0);
    let start = mapping.base_lba as usize * 512;

    // One bit, anywhere, whichever way the file is read.
    for at in (0..payload.len()).step_by(97).chain([0, 511, 512, payload.len() - 1]) {
        device.storage.lock()[start + at] ^= 1 << (at % 8);
        assert!(matches!(load_blob_data_if_available(&blob_id), Err(ExofsError::ChecksumMismatch)), "byte {at}");
        assert!(matches!(load_blob_pages_if_available(&blob_id, &|| ()), Err(ExofsError::ChecksumMismatch)));
        device.storage.lock()[start + at] ^= 1 << (at % 8);
    }
    assert_eq!(load_blob_data_if_available(&blob_id).test_unwrap().test_unwrap(), payload);
    // After the end, there is nothing to protect.
    device.storage.lock()[start + payload.len()] ^= 1;
    assert!(load_blob_data_if_available(&blob_id).is_ok());

    // The checksum survives a restart.
    OBJECT_STORE.reset_all();
    assert!(load_catalog_from_global_disk().test_unwrap());
    assert_eq!(lookup_mapping(&blob_id).test_unwrap().test_unwrap().checksum, mapping.checksum);
    device.storage.lock()[start] ^= 1;
    assert!(load_blob_data_if_available(&blob_id).is_err());

    virtio_adapter::clear_global_disk_for_test();
    OBJECT_STORE.reset_all();
}

#[test]
fn freed_extent_is_reused() {
    let device: Arc<dyn BlockDevice> = Arc::new(MockBlockDevice::new(512, 1024));
    virtio_adapter::set_global_disk_for_test(device);
    OBJECT_STORE.reset_all();

    let first = BlobId([0x21; 32]);
    let second = BlobId([0x22; 32]);
    persist_blob_data_if_disk(first, b"first payload", true).test_unwrap();
    let first_mapping = lookup_mapping(&first).test_unwrap().test_unwrap();
    free_blob_mapping(&first).test_unwrap();
    persist_blob_data_if_disk(second, b"second", true).test_unwrap();
    let second_mapping = lookup_mapping(&second).test_unwrap().test_unwrap();

    assert_eq!(first_mapping.base_lba, second_mapping.base_lba);

    virtio_adapter::clear_global_disk_for_test();
    OBJECT_STORE.reset_all();
}

#[test]
fn missing_disk_skips_persist() {
    virtio_adapter::clear_global_disk_for_test();
    OBJECT_STORE.reset_all();

    let blob_id = BlobId([0x1C; 32]);
    let wrote = persist_blob_data_if_disk(blob_id, b"cache-only", true).test_unwrap();
    assert!(!wrote);
    assert!(load_blob_data_if_available(&blob_id)
        .test_unwrap()
        .is_none());
}
