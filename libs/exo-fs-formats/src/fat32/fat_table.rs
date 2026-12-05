// drivers/fs/src/fat32/fat_table.rs
//
// FAT32 — FAT table  (exo-os-driver-fs)
// RULE FS-FAT32-05: Always write to both FAT1 + FAT2.

pub const FAT_MASK:  u32 = 0x0FFF_FFFF;
pub const FAT_FREE:  u32 = 0x0000_0000;
pub const FAT_BAD:   u32 = 0x0FFF_FFF7;
pub const FAT_EOC:   u32 = 0x0FFF_FFF8;

/// True if the entry is an end-of-chain marker.
#[inline] pub fn is_eoc(entry: u32) -> bool { (entry & FAT_MASK) >= FAT_EOC }
/// True if the cluster is free.
#[inline] pub fn is_free(entry: u32) -> bool { (entry & FAT_MASK) == FAT_FREE }
/// True if the cluster is bad.
#[inline] pub fn is_bad(entry: u32) -> bool  { (entry & FAT_MASK) == FAT_BAD }

/// Computes the byte offset of a FAT entry for a cluster.
/// Returns (byte_offset_from_fat_start).
#[inline]
pub fn fat_entry_byte_offset(cluster: u32) -> u64 {
    cluster as u64 * 4
}

/// Extracts the FAT32 entry from a `fat_buf` buffer (FAT sector data).
/// `byte_in_sector`: offset within the fat_buf sector.
pub fn read_entry_from_buf(fat_buf: &[u8], byte_in_sector: usize) -> u32 {
    if byte_in_sector + 4 > fat_buf.len() {
        return FAT_BAD;
    }
    let raw = u32::from_le_bytes([
        fat_buf[byte_in_sector],
        fat_buf[byte_in_sector + 1],
        fat_buf[byte_in_sector + 2],
        fat_buf[byte_in_sector + 3],
    ]);
    raw & FAT_MASK
}

/// Writes a FAT32 entry into a buffer (FAT1 or FAT2 — call twice).
/// Preserves the reserved bits 31..28.
pub fn write_entry_to_buf(fat_buf: &mut [u8], byte_in_sector: usize, value: u32) {
    if byte_in_sector + 4 > fat_buf.len() {
        return;
    }
    let old = u32::from_le_bytes([
        fat_buf[byte_in_sector], fat_buf[byte_in_sector + 1],
        fat_buf[byte_in_sector + 2], fat_buf[byte_in_sector + 3],
    ]);
    let new_val = (old & !FAT_MASK) | (value & FAT_MASK);
    let bytes = new_val.to_le_bytes();
    fat_buf[byte_in_sector..byte_in_sector + 4].copy_from_slice(&bytes);
}
