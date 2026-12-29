//! Unit tests: an image, read back.

use std::fs::{self, File};
use std::path::PathBuf;
use super::disk::{DEVICE_BLOCK_SIZE, write_superblocks};
use super::encryption::{encrypt_image, new_volume_key};
use super::options::InputFile;
use exofs_mkroot::store::sum;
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

/// The kernel reads such disks in its own tests. Here: what does not fit is refused, whatever its size.
#[test]
fn files_that_do_not_fit_are_refused() {
    const SIZE: u64 = 16 << 20;
    let (_guard, mut image) = TempImageFile::create("full", SIZE);
    let mut write = |blocks: usize| {
        let data = vec![0x5A; blocks * DEVICE_BLOCK_SIZE as usize];
        write_contents(&mut image, SIZE, &[PayloadBlob { image_path: "/large.bin".into(), data }]).map_err(|error| error.to_string())
    };
    // 4,096 blocks, without 24 for the roots, 3 marks, 2 at the end, 2 logs of 16, 2 lists of 2, and 16 tables.
    const MOST: usize = 4096 - 24 - 3 - 2 - 32 - 4 - 16;
    assert_eq!(write(MOST), Ok(()));
    for blocks in [MOST + 1, 5000] {
        assert!(write(blocks).is_err_and(|error| error.contains("too small")), "{blocks}");
    }
}

/// Whoever has the disk without the password learns nothing from it, not even how much of it is used.
#[test]
fn an_encrypted_disk_says_nothing() {
    const SIZE: u64 = 4 * 1024 * 1024;
    const TEXT: &[u8] = b"a letter that nobody else reads";
    let (guard, mut image) = TempImageFile::create("encrypted", SIZE);
    let payloads = [PayloadBlob { image_path: "/home/user/letter.txt".into(), data: TEXT.repeat(300) }];
    write_contents(&mut image, SIZE, &payloads).unwrap();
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
    // Test vector of RFC 3720, and the one that is never used.
    assert_eq!(sum(b"123456789"), 0xE306_9283);
    assert_ne!(sum(b""), 0);
}
