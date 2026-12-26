#![no_std]
//! exo-fscrypt — makes an ExoFS disk unreadable without its password.
//!
//! One source for the three that need it: `exo-boot`, that asks for the password; the kernel, that reads and writes the
//! disk; `exofs-mkroot`, that makes it.
//!
//! # The blocks
//! Each block is encrypted as a whole, with its place on the disk: [`DiskCipher`]. The file system above knows nothing about
//! it, so that nothing of it can be forgotten in clear: contents, names, sizes and lists are the same noise. A block that is
//! changed, or put at another place, becomes noise from its first byte to its last one, that the checksums of ExoFS refuse.
//! They are inside of the encryption: nobody can make them right again.
//!
//! The construction is LIONESS (Anderson and Biham, 1996), proven as strong as its two parts: ChaCha20 and keyed BLAKE3. No
//! room is needed for a number or a tag, and no two writes can share a keystream: the keystream depends on the whole block.
//!
//! What it does not hide: that a block has come back to exactly what it was before, at the same place; and that the whole
//! disk, or a block, was replaced by an older copy of itself. Nothing on a disk can prove how recent it is.
//!
//! # The password
//! It never encrypts the disk: it opens the key of the disk, that is random ([`unwrap_volume_key`]). Argon2id makes each try
//! cost 64 MiB and three passes over them.

#[cfg(any(test, feature = "password"))]
extern crate alloc;

mod chacha;
pub use chacha::chacha20_xor;

pub const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;

/// The least that a block can hold.
pub const MIN_BLOCK: usize = 64;

/// Encrypts and decrypts the blocks of one disk.
#[derive(Clone)]
pub struct DiskCipher {
    stream: [[u8; KEY_LEN]; 2],
    hash: [[u8; KEY_LEN]; 2],
}

impl DiskCipher {
    pub fn new(volume_key: &[u8; KEY_LEN]) -> Self {
        let key = |context| blake3::derive_key(context, volume_key);
        Self {
            stream: [key("Exo-OS disk v1 stream 1"), key("Exo-OS disk v1 stream 2")],
            hash: [key("Exo-OS disk v1 hash 1"), key("Exo-OS disk v1 hash 2")],
        }
    }

    /// The right part is changed by a keystream that the left one gives.
    fn mix_right(&self, step: usize, left: &[u8], right: &mut [u8]) {
        let mut key = self.stream[step];
        key.iter_mut().zip(left).for_each(|(key, left)| *key ^= left);
        chacha20_xor(&key, right);
    }

    /// The left part is changed by a hash of the right one and of the place.
    fn mix_left(&self, step: usize, place: u64, left: &mut [u8], right: &[u8]) {
        let mut hasher = blake3::Hasher::new_keyed(&self.hash[step]);
        hasher.update(&place.to_le_bytes()).update(right);
        left.iter_mut().zip(hasher.finalize().as_bytes()).for_each(|(left, hash)| *left ^= hash);
    }

    /// `place`: the number of the block on the disk. `block` has at least [`MIN_BLOCK`] bytes.
    pub fn encrypt(&self, place: u64, block: &mut [u8]) {
        assert!(block.len() >= MIN_BLOCK);
        let (left, right) = block.split_at_mut(KEY_LEN);
        self.mix_right(0, left, right);
        self.mix_left(0, place, left, right);
        self.mix_right(1, left, right);
        self.mix_left(1, place, left, right);
    }

    pub fn decrypt(&self, place: u64, block: &mut [u8]) {
        assert!(block.len() >= MIN_BLOCK);
        let (left, right) = block.split_at_mut(KEY_LEN);
        self.mix_left(1, place, left, right);
        self.mix_right(1, left, right);
        self.mix_left(0, place, left, right);
        self.mix_right(0, left, right);
    }
}

impl Drop for DiskCipher {
    fn drop(&mut self) {
        self.stream.iter_mut().chain(&mut self.hash).for_each(wipe);
    }
}

/// Erases a key, for real.
pub fn wipe(key: &mut [u8; KEY_LEN]) {
    for byte in key {
        // SAFETY: a valid reference.
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
}

/// Magic (4), version (1), 0 (1), salt (32), nonce (24), key (32), tag (16).
pub const WRAPPED_VK_LEN: usize = 4 + 1 + 1 + 32 + NONCE_LEN + KEY_LEN + TAG_LEN;

/// Where the superblock of ExoFS has what the others need to know: its magic number, the bit that says that the disk is
/// encrypted, and the closed key. The kernel checks that its own structure agrees.
pub mod superblock {
    pub const SIZE: usize = 512;
    pub const MAGIC: [u8; 4] = 0x4558_4F46u32.to_le_bytes();
    pub const FLAGS_AT: usize = 8;
    pub const ENCRYPTED: u64 = 1 << 2;
    pub const KEY_AT: usize = 208;
}

impl DiskCipher {
    /// Whether this block stays readable: a superblock, at one of its three places. They hold the closed key.
    ///
    /// Anything else that would be put there is encrypted: only the content tells, for a reader as for a writer.
    pub fn is_clear(offset: u64, disk_size: u64, block: &[u8]) -> bool {
        const SECOND: u64 = 12 * 1024;
        const LAST_FROM_END: u64 = 4 * 1024;
        block.starts_with(&superblock::MAGIC) && [0, SECOND, disk_size.saturating_sub(LAST_FROM_END)].contains(&offset)
    }
}

/// The closed key of the disk that starts with these bytes. `None`: it is not encrypted, or not ours.
pub fn closed_key(first_block: &[u8]) -> Option<&[u8; WRAPPED_VK_LEN]> {
    use superblock::*;
    let flags = first_block.get(FLAGS_AT..FLAGS_AT + 8)?.try_into().map(u64::from_le_bytes).ok()?;
    let is_encrypted = first_block.starts_with(&MAGIC) && flags & ENCRYPTED != 0;
    first_block.get(KEY_AT..KEY_AT + WRAPPED_VK_LEN).filter(|_| is_encrypted)?.try_into().ok()
}

#[cfg(feature = "password")]
mod password;
#[cfg(feature = "password")]
pub use password::{unwrap_volume_key, wrap_volume_key, FsCryptError};

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    const KEY: [u8; 32] = [7; 32];

    fn different_bits(a: &[u8], b: &[u8]) -> u32 {
        a.iter().zip(b).map(|(a, b)| (a ^ b).count_ones()).sum()
    }

    #[test]
    fn every_size_comes_back() {
        let cipher = DiskCipher::new(&KEY);
        for size in [64, 65, 512, 4095, 4096, 65_536] {
            let clear: Vec<u8> = (0..size).map(|i| (i * 7) as u8).collect();
            let mut block = clear.clone();
            cipher.encrypt(5, &mut block);
            assert!(different_bits(&clear, &block) > size as u32 * 3);
            cipher.decrypt(5, &mut block);
            assert_eq!(block, clear);
        }
    }

    /// Somebody who has the disk changes one bit, moves a block, or puts half of another one. Nothing of what they wanted is
    /// left: each bit of the block is a coin toss.
    #[test]
    fn a_change_makes_noise_of_the_whole_block() {
        let cipher = DiskCipher::new(&KEY);
        let clear = vec![0u8; 4096];
        let mut block = clear.clone();
        cipher.encrypt(9, &mut block);
        let is_noise = |changed: &[u8]| {
            // Each 64 bytes on their own: about 256 bits of 512.
            changed.chunks(64).all(|part| (170..=342).contains(&different_bits(part, &clear[..64])))
        };
        for at in [0, 31, 32, 33, 2000, 4095] {
            for bit in [0, 7] {
                let mut other = block.clone();
                other[at] ^= 1 << bit;
                cipher.decrypt(9, &mut other);
                assert!(is_noise(&other), "byte {at}");
            }
        }
        let mut moved = block.clone();
        cipher.decrypt(10, &mut moved);
        assert!(is_noise(&moved));
        let mut newer = vec![1u8; 4096];
        cipher.encrypt(9, &mut newer);
        newer[2048..].copy_from_slice(&block[2048..]);
        cipher.decrypt(9, &mut newer);
        assert!(is_noise(&newer));
    }

    /// What ruined the format before this one: two contents at the same place had the same keystream, and their difference
    /// was the difference of the contents.
    #[test]
    fn two_writes_at_the_same_place_tell_nothing_about_each_other() {
        let cipher = DiskCipher::new(&KEY);
        let (mut a, mut b) = (vec![0u8; 4096], vec![0u8; 4096]);
        b[4095] = 1;
        cipher.encrypt(3, &mut a);
        cipher.encrypt(3, &mut b);
        for (a, b) in a.chunks(64).zip(b.chunks(64)) {
            assert!((170..=342).contains(&different_bits(a, b)));
        }
        // Nor do two blocks that are the same.
        let mut c = vec![0u8; 4096];
        cipher.encrypt(4, &mut c);
        assert!(a.chunks(32).all(|part| !c.chunks(32).any(|other| part == other)));
        assert!(a.chunks(32).enumerate().all(|(i, part)| !a.chunks(32).skip(i + 1).any(|other| part == other)));
    }

    #[test]
    fn another_key_opens_nothing() {
        let mut block = vec![0u8; 512];
        DiskCipher::new(&KEY).encrypt(0, &mut block);
        let mut key = KEY;
        key[31] ^= 0x80;
        DiskCipher::new(&key).decrypt(0, &mut block);
        assert!(block.iter().any(|&byte| byte != 0));
        assert!((1700..=2400).contains(&different_bits(&block, &[0; 512])));
    }

    /// The disks that exist must stay readable: this answer never changes.
    #[test]
    fn the_format_does_not_change() {
        let mut block = [0u8; 64];
        DiskCipher::new(&[0; 32]).encrypt(1, &mut block);
        let first = u64::from_le_bytes(core::array::from_fn(|i| block[i]));
        let last = u64::from_le_bytes(core::array::from_fn(|i| block[56 + i]));
        assert_eq!((first, last), FORMAT);
    }
    const FORMAT: (u64, u64) = (6_522_298_332_751_166_640, 8_549_661_097_634_858_884);

    #[test]
    fn only_superblocks_stay_readable() {
        const SIZE: u64 = 1 << 20;
        let superblock = superblock::MAGIC;
        for offset in [0, 12 * 1024, SIZE - 4096] {
            assert!(DiskCipher::is_clear(offset, SIZE, &superblock));
            assert!(!DiskCipher::is_clear(offset, SIZE, b"secret"));
        }
        // A file that starts like a superblock is a file.
        for offset in [512, 4096, 8192, 16 * 1024, SIZE - 8192, SIZE] {
            assert!(!DiskCipher::is_clear(offset, SIZE, &superblock));
        }
    }

    #[test]
    fn the_closed_key_is_found_in_a_superblock_only() {
        let mut block = [0u8; superblock::SIZE];
        block[superblock::KEY_AT] = 9;
        assert!(closed_key(&block).is_none());
        block[..4].copy_from_slice(&superblock::MAGIC);
        assert!(closed_key(&block).is_none());
        block[superblock::FLAGS_AT] = superblock::ENCRYPTED as u8;
        assert_eq!(closed_key(&block).map(|key| key[0]), Some(9));
        assert!(closed_key(&block[..200]).is_none() && closed_key(&[]).is_none());
        block[0] ^= 1;
        assert!(closed_key(&block).is_none());
    }

}
