//! Contents, catalog and superblocks, where the kernel looks for them.

use std::error::Error;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::time::{SystemTime, UNIX_EPOCH};
use super::encryption::INCOMPAT_ENCRYPTION;
use super::options::DEFAULT_VOLUME_NAME;
use super::tree::PayloadBlob;

pub(super) const DEVICE_BLOCK_SIZE: u64 = 4096;
const EXOFS_BLOCK_SIZE: u64 = DEVICE_BLOCK_SIZE;
const HEAP_START_OFFSET: u64 = 1024 * 1024;
const DATA_LBA_START: u64 = 2048;
const RESERVED_LBA_END: u64 = 0x0301;
pub(super) const OBJECT_INDEX_LBA: u64 = 64;
pub(super) const OBJECT_INDEX_COPY_B_LBA: u64 = 192;
pub(super) const OBJECT_INDEX_BLOCKS: u64 = 128;
const OBJECT_INDEX_MAGIC: u32 = 0x4558_4F49;
const OBJECT_INDEX_VERSION_V2: u16 = 2;
pub(super) const OBJECT_INDEX_HEADER_SIZE_V2: usize = 72;
pub(super) const OBJECT_INDEX_ENTRY_SIZE: usize = 64;
const EXOFS_MAGIC: u32 = 0x4558_4F46;
const INCOMPAT_REQUIRED: u64 = (1 << 3) | (1 << 4) | (1 << 5);
const SUPERBLOCK_SIZE: usize = 512;

pub(super) struct Mapping {
    pub(super) blob_id: [u8; 32],
    pub(super) base_lba: u64,
    pub(super) allocated_blocks: u64,
    pub(super) size_bytes: u64,
    /// CRC32C of the content, never 0 (`object_store`).
    pub(super) checksum: u32,
}

/// Returns the first LBA beyond the heap (start of epoch slot C).
/// Both `write_payload_blobs` and `build_superblock` derive their upper bound
/// from this single function.
pub(super) fn heap_end_lba(image_size: u64) -> Result<u64, Box<dyn Error>> {
    let slot_c_offset = image_size
        .checked_sub(2 * EXOFS_BLOCK_SIZE)
        .ok_or("image too small for reserved zones")?;
    Ok(slot_c_offset / DEVICE_BLOCK_SIZE)
}

pub(super) fn write_payload_blobs(
    image: &mut File,
    image_size: u64,
    payloads: &[PayloadBlob],
) -> Result<Vec<Mapping>, Box<dyn Error>> {
    let heap_end = heap_end_lba(image_size)?;
    let mut next_lba = data_lba_start(heap_end);
    let mut mappings = Vec::with_capacity(payloads.len());

    for payload in payloads {
        let blocks = blocks_for(payload.data.len() as u64);
        let end_lba = next_lba
            .checked_add(blocks)
            .ok_or("LBA overflow while writing rootfs")?;
        if end_lba > heap_end {
            return Err(format!("rootfs image is too small for {}", payload.image_path).into());
        }

        let offset = next_lba
            .checked_mul(DEVICE_BLOCK_SIZE)
            .ok_or("byte offset overflow while writing rootfs")?;
        // BlobId = blake3(path) — identical to the kernel convention.
        let blob_id = blake3_hash(payload.image_path.as_bytes());

        write_padded(image, offset, &payload.data, blocks * DEVICE_BLOCK_SIZE)?;

        mappings.push(Mapping {
            blob_id,
            base_lba: next_lba,
            allocated_blocks: blocks,
            size_bytes: payload.data.len() as u64,
            checksum: if blocks == 0 { 0 } else { content_checksum(&payload.data) },
        });
        next_lba = end_lba;
    }

    Ok(mappings)
}

/// CRC32C, where 0 would mean "unknown".
pub(super) fn content_checksum(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82F6_3B78 & (crc & 1).wrapping_neg());
        }
    }
    if crc == u32::MAX { u32::MAX } else { !crc }
}

fn data_lba_start(heap_end_lba: u64) -> u64 {
    if heap_end_lba > DATA_LBA_START {
        DATA_LBA_START
    } else if heap_end_lba > RESERVED_LBA_END {
        RESERVED_LBA_END
    } else if heap_end_lba > OBJECT_INDEX_LBA + OBJECT_INDEX_BLOCKS {
        OBJECT_INDEX_LBA + OBJECT_INDEX_BLOCKS
    } else {
        1
    }
}

fn blocks_for(size: u64) -> u64 {
    if size == 0 {
        0
    } else {
        (size + DEVICE_BLOCK_SIZE - 1) / DEVICE_BLOCK_SIZE
    }
}

fn write_padded(
    image: &mut File,
    offset: u64,
    data: &[u8],
    padded_len: u64,
) -> Result<(), Box<dyn Error>> {
    image.seek(SeekFrom::Start(offset))?;
    image.write_all(data)?;
    let padding = padded_len
        .checked_sub(data.len() as u64)
        .ok_or("padding underflow")?;
    write_zeroes(image, padding)?;
    Ok(())
}

fn write_zeroes(image: &mut File, mut len: u64) -> Result<(), Box<dyn Error>> {
    const ZEROES: [u8; 4096] = [0u8; 4096];
    while len > 0 {
        let chunk = len.min(ZEROES.len() as u64) as usize;
        image.write_all(&ZEROES[..chunk])?;
        len -= chunk as u64;
    }
    Ok(())
}

pub(super) fn serialize_object_catalog_v2(
    mappings: &[Mapping],
    next_lba: u64,
    generation: u64,
) -> Result<Vec<u8>, Box<dyn Error>> {
    if generation == 0 {
        return Err("catalog v2 generation must be non-zero".into());
    }
    let total = (OBJECT_INDEX_BLOCKS * DEVICE_BLOCK_SIZE) as usize;
    let entries_len = mappings
        .len()
        .checked_mul(OBJECT_INDEX_ENTRY_SIZE)
        .ok_or("object catalog size overflow")?;
    let payload_len = OBJECT_INDEX_HEADER_SIZE_V2
        .checked_add(entries_len)
        .ok_or("object catalog size overflow")?;
    if payload_len > total {
        return Err("object catalog does not fit in reserved index area".into());
    }
    let mapping_count = u32::try_from(mappings.len())
        .map_err(|_| "object catalog mapping count exceeds u32")?;

    let mut buf = Vec::with_capacity(total);
    push_u32(&mut buf, OBJECT_INDEX_MAGIC);
    push_u16(&mut buf, OBJECT_INDEX_VERSION_V2);
    push_u16(&mut buf, 0);
    push_u64(&mut buf, generation);
    push_u32(&mut buf, mapping_count);
    push_u32(&mut buf, 0);
    push_u64(&mut buf, next_lba);
    push_u64(&mut buf, payload_len as u64);
    buf.extend_from_slice(&[0u8; 32]);

    for mapping in mappings {
        buf.extend_from_slice(&mapping.blob_id);
        push_u64(&mut buf, mapping.base_lba);
        push_u64(&mut buf, mapping.allocated_blocks);
        push_u64(&mut buf, mapping.size_bytes);
        push_u32(&mut buf, DEVICE_BLOCK_SIZE as u32);
        push_u32(&mut buf, mapping.checksum);
    }
    debug_assert_eq!(buf.len(), payload_len);

    let mut hasher = blake3::Hasher::new();
    hasher.update(&buf[0..40]);
    hasher.update(&buf[OBJECT_INDEX_HEADER_SIZE_V2..payload_len]);
    buf[40..72].copy_from_slice(hasher.finalize().as_bytes());

    buf.resize(total, 0);
    Ok(buf)
}

pub(super) fn write_object_catalog(
    image: &mut File,
    mappings: &[Mapping],
    image_size: u64,
) -> Result<(), Box<dyn Error>> {
    let heap_end = heap_end_lba(image_size)?;
    let next_lba = mappings
        .iter()
        .map(|mapping| mapping.base_lba + mapping.allocated_blocks)
        .max()
        .unwrap_or_else(|| data_lba_start(heap_end));

    // Write Copy B (generation 1) then Copy A (generation 2) with full 128-block
    // buffers so stale bytes on a non-zero backing image can never survive.
    let copy_b = serialize_object_catalog_v2(mappings, next_lba, 1)?;
    image.seek(SeekFrom::Start(OBJECT_INDEX_COPY_B_LBA * DEVICE_BLOCK_SIZE))?;
    image.write_all(&copy_b)?;

    let copy_a = serialize_object_catalog_v2(mappings, next_lba, 2)?;
    image.seek(SeekFrom::Start(OBJECT_INDEX_LBA * DEVICE_BLOCK_SIZE))?;
    image.write_all(&copy_a)?;
    Ok(())
}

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
    let heap_end = heap_end_lba(image_size)?
        .checked_mul(DEVICE_BLOCK_SIZE)
        .ok_or("heap_end byte offset overflow")?;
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

pub(super) fn push_u16(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

pub(super) fn push_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

pub(super) fn push_u64(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_le_bytes());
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
