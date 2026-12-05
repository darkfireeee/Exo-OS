// drivers/fs/src/ext4/extent.rs — Extent tree ext4  (exo-os-driver-fs)
//
// RULE FS-EXT4-04: NO reflink, NO CoW here (classic ext4 only).

#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct Ext4ExtentHeader {
    pub eh_magic:  u16,  // 0xF30A
    pub eh_entries: u16,
    pub eh_max:    u16,
    pub eh_depth:  u16,  // 0 = leaf
    pub eh_generation: u32,
}

pub const EXT4_EXT_MAGIC: u16 = 0xF30A;

#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct Ext4ExtentIdx {
    pub ei_block:   u32,
    pub ei_leaf_lo: u32,
    pub ei_leaf_hi: u16,
    pub ei_unused:  u16,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct Ext4Extent {
    pub ee_block:   u32,   // first logical block
    pub ee_len:     u16,   // number of blocks (bit 15 = preallocated)
    pub ee_start_hi: u16,  // bits 32..47 of the physical block
    pub ee_start_lo: u32,  // bits 0..31 of the physical block
}

impl Ext4Extent {
    pub fn physical_block(&self) -> u64 {
        (self.ee_start_lo as u64) | ((self.ee_start_hi as u64) << 32)
    }

    pub fn len(&self) -> u16 {
        self.ee_len & 0x7FFF
    }
}

/// Searches for the extent covering `logical_block` in an inode buffer.
/// `iblock`: the 15 u32 values of the inode i_block field.
/// Returns (physical_block, covered_block_count) or None.
pub fn find_extent(iblock: &[u32; 15], logical_block: u32) -> Option<(u64, u16)> {
    let hdr = unsafe { &*(iblock.as_ptr() as *const Ext4ExtentHeader) };
    if hdr.eh_magic != EXT4_EXT_MAGIC {
        return None;
    }
    search_level(iblock.as_ptr() as *const u8, logical_block, hdr.eh_depth)
}

fn search_level(base: *const u8, logical: u32, depth: u16) -> Option<(u64, u16)> {
    let hdr = unsafe { &*(base as *const Ext4ExtentHeader) };
    if hdr.eh_magic != EXT4_EXT_MAGIC {
        return None;
    }
    if depth == 0 {
        // Leaf: list of Ext4Extent (at most 4 in the 60 bytes of i_block)
        let entries = base.wrapping_add(12) as *const Ext4Extent;
        let max_entries = (hdr.eh_max as usize).min(4);
        let count = (hdr.eh_entries as usize).min(max_entries);
        for i in 0..count {
            let ext = unsafe { &*entries.add(i) };
            let start = ext.ee_block;
            let len   = ext.len() as u32;
            if let Some(end) = start.checked_add(len) {
                if logical >= start && logical < end {
                    let offset = logical - start;
                    return Some((ext.physical_block() + offset as u64, (len - offset) as u16));
                }
            }
        }
        None
    } else {
        // Internal node: list of Ext4ExtentIdx (disk traversal is not performed here)
        None
    }
}
