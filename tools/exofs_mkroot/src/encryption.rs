//! A disk that only its password opens.

use std::error::Error;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use super::disk::DEVICE_BLOCK_SIZE;

/// Incompat flag ENCRYPTION (must match kernel `incompat_flags::ENCRYPTION`).
pub(super) const INCOMPAT_ENCRYPTION: u64 = 1 << 2;

pub(super) type ClosedKey = [u8; exo_fscrypt::WRAPPED_VK_LEN];

/// A random key, and the same closed by the password.
pub(super) fn new_volume_key(password: &[u8]) -> Result<([u8; 32], ClosedKey), Box<dyn Error>> {
    let (key, salt, nonce) = (random_bytes()?, random_bytes()?, random_bytes()?);
    let closed = exo_fscrypt::wrap_volume_key(&key, password, &salt, &nonce).map_err(|error| format!("password: {error:?}"))?;
    Ok((key, closed))
}

pub(super) fn random_bytes<const N: usize>() -> Result<[u8; N], Box<dyn Error>> {
    use std::io::Read;
    let mut bytes = [0u8; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Encrypts the whole disk, free blocks included: nobody can tell how much of it is used.
pub(super) fn encrypt_image(image: &mut File, size: u64, key: &[u8; 32]) -> Result<(), Box<dyn Error>> {
    use std::io::Read;
    use std::os::unix::fs::FileExt;
    const BLOCK: usize = DEVICE_BLOCK_SIZE as usize;
    const AT_ONCE: usize = 256;
    let cipher = exo_fscrypt::DiskCipher::new(key);
    let mut blocks = vec![0u8; BLOCK * AT_ONCE];
    image.seek(SeekFrom::Start(0))?;
    for first in (0..size / DEVICE_BLOCK_SIZE).step_by(AT_ONCE) {
        let count = (size / DEVICE_BLOCK_SIZE - first).min(AT_ONCE as u64) as usize;
        let blocks = &mut blocks[..count * BLOCK];
        image.read_exact(blocks)?;
        for (place, block) in (first..).zip(blocks.chunks_exact_mut(BLOCK)) {
            if !exo_fscrypt::DiskCipher::is_clear(place * DEVICE_BLOCK_SIZE, size, block) {
                cipher.encrypt(place, block);
            }
        }
        image.write_all_at(blocks, first * DEVICE_BLOCK_SIZE)?;
    }
    Ok(())
}
