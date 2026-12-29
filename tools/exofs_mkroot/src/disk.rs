//! What says whose disk this is, at its start: the kernel reads it, and never changes it. Where the contents are is in `store`.

use std::error::Error;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::time::{SystemTime, UNIX_EPOCH};
use super::encryption::INCOMPAT_ENCRYPTION;
use super::options::DEFAULT_VOLUME_NAME;

pub(super) const DEVICE_BLOCK_SIZE: u64 = 4096;
const EXOFS_BLOCK_SIZE: u64 = DEVICE_BLOCK_SIZE;
const HEAP_START_OFFSET: u64 = 1024 * 1024;
const EXOFS_MAGIC: u32 = 0x4558_4F46;
const INCOMPAT_REQUIRED: u64 = (1 << 3) | (1 << 4) | (1 << 5);
const SUPERBLOCK_SIZE: usize = 512;

pub(super) fn write_superblocks(
    image: &mut File,
    image_size: u64,
    object_count: u64,
    wrapped_vk: Option<&[u8; exo_fscrypt::WRAPPED_VK_LEN]>,
) -> Result<(), Box<dyn Error>> {
    let sb = build_superblock(image_size, object_count, wrapped_vk)?;
    for offset in [0, 3 * EXOFS_BLOCK_SIZE, image_size - EXOFS_BLOCK_SIZE] {
        image.seek(SeekFrom::Start(offset))?;
        image.write_all(&sb)?;
    }
    Ok(())
}

fn build_superblock(
    image_size: u64,
    object_count: u64,
    wrapped_vk: Option<&[u8; exo_fscrypt::WRAPPED_VK_LEN]>,
) -> Result<[u8; SUPERBLOCK_SIZE], Box<dyn Error>> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let heap_end = image_size.checked_sub(2 * EXOFS_BLOCK_SIZE).ok_or("image too small for reserved zones")?;
    let uuid_hash = blake3::hash(
        &[
            DEFAULT_VOLUME_NAME,
            &image_size.to_le_bytes(),
            &object_count.to_le_bytes(),
        ]
        .concat(),
    );
    let mut name = [0u8; 64];
    name[..DEFAULT_VOLUME_NAME.len()].copy_from_slice(DEFAULT_VOLUME_NAME);

    let mut out = [0u8; SUPERBLOCK_SIZE];
    let mut off = 0usize;
    let incompat = if wrapped_vk.is_some() {
        INCOMPAT_REQUIRED | INCOMPAT_ENCRYPTION
    } else {
        INCOMPAT_REQUIRED
    };
    put_u32(&mut out, &mut off, EXOFS_MAGIC);
    put_u16(&mut out, &mut off, 1);
    put_u16(&mut out, &mut off, 0);
    put_u64(&mut out, &mut off, incompat);
    put_u64(&mut out, &mut off, 0);
    put_u64(&mut out, &mut off, image_size);
    put_u64(&mut out, &mut off, HEAP_START_OFFSET);
    put_u64(&mut out, &mut off, heap_end);
    put_u64(&mut out, &mut off, 3 * EXOFS_BLOCK_SIZE);
    put_u64(&mut out, &mut off, image_size - EXOFS_BLOCK_SIZE);
    put_u64(&mut out, &mut off, now);
    put_bytes(&mut out, &mut off, &uuid_hash.as_bytes()[..16]);
    put_bytes(&mut out, &mut off, &name);
    put_u32(&mut out, &mut off, EXOFS_BLOCK_SIZE as u32);
    put_u8(&mut out, &mut off, 0);
    put_bytes(&mut out, &mut off, &[0; 3]);
    put_u64(&mut out, &mut off, object_count);
    put_u64(&mut out, &mut off, object_count);
    put_u64(
        &mut out,
        &mut off,
        heap_end.saturating_sub(HEAP_START_OFFSET),
    );
    put_u64(&mut out, &mut off, 1);
    put_u64(&mut out, &mut off, 0);
    put_u64(&mut out, &mut off, now);
    // The closed key of the disk, if it is encrypted. The rest is reserved.
    let mut pad1 = [0u8; 272];
    if let Some(w) = wrapped_vk {
        pad1[..w.len()].copy_from_slice(w);
    }
    put_bytes(&mut out, &mut off, &pad1);
    debug_assert_eq!(off, SUPERBLOCK_SIZE - 32);
    let checksum = blake3_hash(&out[..SUPERBLOCK_SIZE - 32]);
    out[SUPERBLOCK_SIZE - 32..].copy_from_slice(&checksum);
    Ok(out)
}

pub(super) fn blake3_hash(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

fn put_u8(buf: &mut [u8], off: &mut usize, value: u8) {
    buf[*off] = value;
    *off += 1;
}

fn put_u16(buf: &mut [u8], off: &mut usize, value: u16) {
    put_bytes(buf, off, &value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: &mut usize, value: u32) {
    put_bytes(buf, off, &value.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: &mut usize, value: u64) {
    put_bytes(buf, off, &value.to_le_bytes());
}

fn put_bytes(buf: &mut [u8], off: &mut usize, bytes: &[u8]) {
    let end = *off + bytes.len();
    buf[*off..end].copy_from_slice(bytes);
    *off = end;
}
