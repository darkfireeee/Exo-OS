//! Unit tests: an image, read back.

use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use super::disk::{
    DEVICE_BLOCK_SIZE, Mapping, OBJECT_INDEX_BLOCKS, OBJECT_INDEX_COPY_B_LBA,
    OBJECT_INDEX_ENTRY_SIZE, OBJECT_INDEX_HEADER_SIZE_V2, OBJECT_INDEX_LBA, content_checksum,
    heap_end_lba, serialize_object_catalog_v2, write_object_catalog, write_payload_blobs,
    write_superblocks,
};
use super::encryption::{encrypt_image, new_volume_key};
use super::options::InputFile;
use super::tree::{PayloadBlob, build_payload_blobs, collect_files};
use super::*;

struct TempImageFile {
    path: PathBuf,
}

impl TempImageFile {
    fn create(test_name: &str, size: u64) -> (Self, File) {
        let path = std::env::temp_dir().join(format!(
            "exofs_mkroot_{}_{}.img",
            std::process::id(),
            test_name
        ));
        let file = create_image(&path).expect("failed to create temp image file");
        file.set_len(size).expect("failed to size temp image file");
        (Self { path }, file)
    }
}

impl Drop for TempImageFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[test]
fn test_mkroot_heap_end_lba_exact() {
    let image_size = 16 * 1024 * 1024u64;
    let expected_end = heap_end_lba(image_size).expect("heap_end_lba for 16 MiB");
    assert_eq!(expected_end, 4094);

    let (_guard, mut image) = TempImageFile::create("exact", image_size);
    let payloads = [PayloadBlob {
        image_path: "/exact.bin".to_string(),
        data: vec![0x5Au8; (2046 * DEVICE_BLOCK_SIZE) as usize],
    }];

    let mappings = write_payload_blobs(&mut image, image_size, &payloads)
        .expect("payload ending exactly at heap_end_lba must succeed");
    assert_eq!(mappings.len(), 1);
    assert_eq!(
        mappings[0].base_lba + mappings[0].allocated_blocks,
        expected_end
    );
}

#[test]
fn test_mkroot_heap_end_lba_overflow() {
    let image_size = 16 * 1024 * 1024u64;
    let (_guard, mut image) = TempImageFile::create("overflow", image_size);
    let payloads = [PayloadBlob {
        image_path: "/overflow.bin".to_string(),
        data: vec![0xA5u8; (2047 * DEVICE_BLOCK_SIZE) as usize],
    }];

    let err = match write_payload_blobs(&mut image, image_size, &payloads) {
        Ok(_) => panic!("payload exceeding heap_end_lba must fail"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("rootfs image is too small for"),
        "unexpected error message: {err}"
    );
}

#[test]
fn test_mkroot_catalog_v2_reference_bytes() {
    use std::io::Read;

    let mappings = [
        Mapping {
            blob_id: [0x11; 32],
            base_lba: 2048,
            allocated_blocks: 1,
            size_bytes: 123,
            checksum: 0,
        },
        Mapping {
            blob_id: [0x22; 32],
            base_lba: 2049,
            allocated_blocks: 2,
            size_bytes: 5000,
            checksum: 0,
        },
        Mapping {
            blob_id: [0x33; 32],
            base_lba: 2051,
            allocated_blocks: 3,
            size_bytes: 12288,
            checksum: 0,
        },
    ];
    let next_lba = 2054u64;
    let generation = 7u64;
    let payload_len = OBJECT_INDEX_HEADER_SIZE_V2 + 3 * OBJECT_INDEX_ENTRY_SIZE;
    assert_eq!(payload_len, 264);

    let buf = serialize_object_catalog_v2(&mappings, next_lba, generation)
        .expect("serialize_object_catalog_v2 failed");

    // Header fields (offsets 0..40) must match the kernel v2 layout byte-for-byte.
    let mut expected_header_prefix = [0u8; 40];
    expected_header_prefix[0..4].copy_from_slice(&0x4558_4F49u32.to_le_bytes());
    expected_header_prefix[4..6].copy_from_slice(&2u16.to_le_bytes());
    expected_header_prefix[6..8].copy_from_slice(&0u16.to_le_bytes());
    expected_header_prefix[8..16].copy_from_slice(&generation.to_le_bytes());
    expected_header_prefix[16..20].copy_from_slice(&3u32.to_le_bytes());
    expected_header_prefix[20..24].copy_from_slice(&0u32.to_le_bytes());
    expected_header_prefix[24..32].copy_from_slice(&next_lba.to_le_bytes());
    expected_header_prefix[32..40].copy_from_slice(&(payload_len as u64).to_le_bytes());
    assert_eq!(&buf[0..40], &expected_header_prefix);

    // Verify BLAKE3 checksum covers [0..40) || [72..payload_len) and matches
    // the exact reference vector mirrored in kernel `test_v2_reference_bytes`.
    let mut hasher = blake3::Hasher::new();
    hasher.update(&buf[0..40]);
    hasher.update(&buf[72..payload_len]);
    const EXPECTED_CHECKSUM: [u8; 32] = [
        0xdd, 0xdb, 0x9f, 0xf6, 0x43, 0x92, 0x2c, 0x34, 0x7a, 0xe1, 0x06, 0x11, 0xea, 0x3b,
        0xb8, 0xec, 0x85, 0xc2, 0x87, 0x19, 0xae, 0x15, 0xc9, 0x6c, 0x02, 0xc0, 0xca, 0x73,
        0x48, 0x2a, 0xa8, 0x6e,
    ];
    let expected_checksum = *hasher.finalize().as_bytes();
    assert_eq!(expected_checksum, EXPECTED_CHECKSUM);
    assert_eq!(&buf[40..72], &EXPECTED_CHECKSUM);

    // Verify entry bytes at offsets 72..264.
    for (idx, m) in mappings.iter().enumerate() {
        let off = 72 + idx * 64;
        assert_eq!(&buf[off..off + 32], &m.blob_id);
        assert_eq!(&buf[off + 32..off + 40], &m.base_lba.to_le_bytes());
        assert_eq!(&buf[off + 40..off + 48], &m.allocated_blocks.to_le_bytes());
        assert_eq!(&buf[off + 48..off + 56], &m.size_bytes.to_le_bytes());
        assert_eq!(&buf[off + 56..off + 60], &4096u32.to_le_bytes());
        assert_eq!(&buf[off + 60..off + 64], &0u32.to_le_bytes());
    }
    assert!(buf[payload_len..].iter().all(|&b| b == 0));

    // Verify write_object_catalog writes both copies (Copy B gen 1, Copy A gen 2)
    // even onto non-zero pre-filled backing storage.
    let image_size = 16 * 1024 * 1024u64;
    let (guard, mut image) = TempImageFile::create("v2_ref", image_size);
    let garbage = vec![0xA5u8; (OBJECT_INDEX_BLOCKS * DEVICE_BLOCK_SIZE) as usize];
    image
        .seek(SeekFrom::Start(OBJECT_INDEX_LBA * DEVICE_BLOCK_SIZE))
        .unwrap();
    image.write_all(&garbage).unwrap();
    image
        .seek(SeekFrom::Start(OBJECT_INDEX_COPY_B_LBA * DEVICE_BLOCK_SIZE))
        .unwrap();
    image.write_all(&garbage).unwrap();

    write_object_catalog(&mut image, &mappings, image_size)
        .expect("write_object_catalog failed");
    drop(image);

    let mut reader = File::open(&guard.path).expect("reopen temp image for read");
    let mut read_b = vec![0u8; (OBJECT_INDEX_BLOCKS * DEVICE_BLOCK_SIZE) as usize];
    reader
        .seek(SeekFrom::Start(OBJECT_INDEX_COPY_B_LBA * DEVICE_BLOCK_SIZE))
        .unwrap();
    reader.read_exact(&mut read_b).unwrap();
    let expected_b = serialize_object_catalog_v2(&mappings, next_lba, 1).unwrap();
    assert_eq!(read_b, expected_b);

    let mut read_a = vec![0u8; (OBJECT_INDEX_BLOCKS * DEVICE_BLOCK_SIZE) as usize];
    reader
        .seek(SeekFrom::Start(OBJECT_INDEX_LBA * DEVICE_BLOCK_SIZE))
        .unwrap();
    reader.read_exact(&mut read_a).unwrap();
    let expected_a = serialize_object_catalog_v2(&mappings, next_lba, 2).unwrap();
    assert_eq!(read_a, expected_a);
}

/// Whoever has the disk without the password learns nothing from it, not even how much of it is used.
#[test]
fn an_encrypted_disk_says_nothing() {
    const SIZE: u64 = 4 * 1024 * 1024;
    const TEXT: &[u8] = b"a letter that nobody else reads";
    let (guard, mut image) = TempImageFile::create("encrypted", SIZE);
    let payloads = [PayloadBlob { image_path: "/home/user/letter.txt".into(), data: TEXT.repeat(300) }];
    let mappings = write_payload_blobs(&mut image, SIZE, &payloads).unwrap();
    write_object_catalog(&mut image, &mappings, SIZE).unwrap();
    let (key, closed) = new_volume_key(b"open sesame").unwrap();
    write_superblocks(&mut image, SIZE, 1, Some(&closed)).unwrap();
    let clear = fs::read(&guard.path).unwrap();
    encrypt_image(&mut image, SIZE, &key).unwrap();
    let disk = fs::read(&guard.path).unwrap();

    assert_eq!(disk.len() as u64, SIZE);
    assert!(clear.windows(TEXT.len()).any(|part| part == TEXT));
    assert!(!disk.windows(TEXT.len()).any(|part| part == TEXT));
    let last = SIZE / DEVICE_BLOCK_SIZE - 1;
    let cipher = exo_fscrypt::DiskCipher::new(&key);
    for (place, (block, clear)) in disk.chunks(4096).zip(clear.chunks(4096)).enumerate() {
        if [0, 3, last].contains(&(place as u64)) {
            assert_eq!(block, clear);
            assert_eq!(exo_fscrypt::closed_key(block), Some(&closed));
            assert_eq!(exo_fscrypt::unwrap_volume_key(&closed, b"open sesame"), Ok(key));
            assert!(exo_fscrypt::unwrap_volume_key(&closed, b"open sesam").is_err());
            continue;
        }
        // A free block looks like any other one: about half of its bits are set.
        let bits: u32 = block.iter().map(|byte| byte.count_ones()).sum();
        assert!((15_500..17_300).contains(&bits), "block {place}: {bits} bits");
        let mut opened = block.to_vec();
        cipher.decrypt(place as u64, &mut opened);
        assert_eq!(opened, clear);
    }
    // The same disk, made again, has nothing in common with this one.
    assert_ne!(new_volume_key(b"open sesame").unwrap().0, key);
}

#[test]
fn empty_folders_are_kept() {
    let root = std::env::temp_dir().join(format!("exofs-mkroot-empty-{}", std::process::id()));
    fs::create_dir_all(root.join("tmp/deep")).unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("bin/ls"), "x").unwrap();
    let files = collect_files(&root).unwrap();
    fs::remove_dir_all(&root).unwrap();
    // The file can no longer be read: only the folders are looked at.
    let folders: Vec<InputFile> = files.into_iter().filter(|file| file.is_folder).collect();
    let payloads = build_payload_blobs(&folders).unwrap();
    let paths: Vec<&str> = payloads.iter().map(|payload| payload.image_path.as_str()).collect();
    assert_eq!(paths, ["/", "/bin", "/tmp", "/tmp/deep"]);
    let has = |folder: usize, name: &[u8]| payloads[folder].data.windows(name.len()).any(|bytes| bytes == name);
    assert!(has(0, b"tmp") && has(0, b"bin") && has(2, b"deep"));
}

#[test]
fn checksums_are_those_of_the_kernel() {
    // Test vector of RFC 3720, and the value kept for "unknown".
    assert_eq!(content_checksum(b"123456789"), 0xE306_9283);
    assert_ne!(content_checksum(b""), 0);
}
