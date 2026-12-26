//! The key of a disk, closed by a password.

use alloc::vec::Vec;

use crate::chacha::xchacha20_xor;
use crate::{wipe, KEY_LEN, NONCE_LEN, TAG_LEN, WRAPPED_VK_LEN};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsCryptError {
    EmptyPassphrase,
    /// No memory for Argon2id.
    KdfFailure,
    BadFormat,
    /// The password is wrong, or somebody has changed the key.
    AuthFailed,
}

const VK_WRAP_MAGIC: [u8; 4] = *b"EXVK";
/// 1: the disks before `DiskCipher`, that nobody could make safely.
const VK_WRAP_VERSION: u8 = 2;
const VK_WRAP_AAD: &[u8] = b"exofs-volume-key-wrap-v2";
const MAC_CONTEXT: &str = "ExoOS-Kernel-XChaCha20-BLAKE3-MAC-v1";

fn tag_of(key: &[u8; KEY_LEN], nonce: &[u8; NONCE_LEN], sealed: &[u8]) -> [u8; TAG_LEN] {
    let mut material = [0u8; KEY_LEN + NONCE_LEN];
    material[..KEY_LEN].copy_from_slice(key);
    material[KEY_LEN..].copy_from_slice(nonce);
    let mut hasher = blake3::Hasher::new_keyed(&blake3::derive_key(MAC_CONTEXT, &material));
    for part in [VK_WRAP_AAD, sealed] {
        hasher.update(&(part.len() as u64).to_le_bytes()).update(part);
    }
    core::array::from_fn(|i| hasher.finalize().as_bytes()[i])
}

fn derive_kek(password: &[u8], salt: &[u8; 32]) -> Result<[u8; KEY_LEN], FsCryptError> {
    if password.is_empty() {
        return Err(FsCryptError::EmptyPassphrase);
    }
    let params = argon2::Params::new(65_536, 3, 4, Some(KEY_LEN)).map_err(|_| FsCryptError::KdfFailure)?;
    let argon2 = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let blocks = argon2.params().block_count();
    let mut memory: Vec<argon2::Block> = Vec::new();
    memory.try_reserve_exact(blocks).map_err(|_| FsCryptError::KdfFailure)?;
    memory.resize(blocks, argon2::Block::default());
    let mut key = [0u8; KEY_LEN];
    let made = argon2.hash_password_into_with_memory(password, salt, &mut key, memory.as_mut_slice());
    made.map(|()| key).map_err(|_| FsCryptError::KdfFailure)
}

/// Closes the key of a disk. `salt` and `nonce` are random.
pub fn wrap_volume_key(
    volume_key: &[u8; KEY_LEN],
    password: &[u8],
    salt: &[u8; 32],
    nonce: &[u8; NONCE_LEN],
) -> Result<[u8; WRAPPED_VK_LEN], FsCryptError> {
    let mut kek = derive_kek(password, salt)?;
    let mut sealed = *volume_key;
    xchacha20_xor(&kek, nonce, &mut sealed);
    let mut out = [0u8; WRAPPED_VK_LEN];
    out[..4].copy_from_slice(&VK_WRAP_MAGIC);
    out[4] = VK_WRAP_VERSION;
    out[6..38].copy_from_slice(salt);
    out[38..62].copy_from_slice(nonce);
    out[62..94].copy_from_slice(&sealed);
    out[94..].copy_from_slice(&tag_of(&kek, nonce, &sealed));
    wipe(&mut kek);
    Ok(out)
}

/// Opens the key of a disk.
pub fn unwrap_volume_key(wrapped: &[u8], password: &[u8]) -> Result<[u8; KEY_LEN], FsCryptError> {
    let wrapped: &[u8; WRAPPED_VK_LEN] = wrapped.get(..WRAPPED_VK_LEN).and_then(|w| w.try_into().ok()).ok_or(FsCryptError::BadFormat)?;
    if wrapped[..4] != VK_WRAP_MAGIC || wrapped[4] != VK_WRAP_VERSION || wrapped[5] != 0 {
        return Err(FsCryptError::BadFormat);
    }
    let salt = core::array::from_fn(|i| wrapped[6 + i]);
    let nonce = core::array::from_fn(|i| wrapped[38 + i]);
    let mut key: [u8; KEY_LEN] = core::array::from_fn(|i| wrapped[62 + i]);
    let mut kek = derive_kek(password, &salt)?;
    // Without stopping at the first difference.
    let differs = tag_of(&kek, &nonce, &key).iter().zip(&wrapped[94..]).fold(0, |all, (a, b)| all | (a ^ b));
    if differs == 0 {
        xchacha20_xor(&kek, &nonce, &mut key);
    }
    wipe(&mut kek);
    if differs == 0 { Ok(key) } else { Err(FsCryptError::AuthFailed) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    #[test]
    fn only_the_password_opens_the_key() {
        let (salt, nonce) = ([1; 32], [2; 24]);
        assert_eq!(wrap_volume_key(&KEY, b"", &salt, &nonce), Err(FsCryptError::EmptyPassphrase));
        let wrapped = wrap_volume_key(&KEY, "mot de passe é".as_bytes(), &salt, &nonce).unwrap();
        assert!(!wrapped.windows(8).any(|part| part == &KEY[..8]));
        assert_eq!(unwrap_volume_key(&wrapped, "mot de passe é".as_bytes()), Ok(KEY));
        assert_eq!(unwrap_volume_key(&wrapped, "mot de passe e".as_bytes()), Err(FsCryptError::AuthFailed));
        // One bit of each part. The first six bytes are not secret: a damaged one is said to be so.
        for at in [6, 40, 62, 93, 94, 109] {
            let mut changed = wrapped;
            changed[at] ^= 1;
            assert_eq!(unwrap_volume_key(&changed, "mot de passe é".as_bytes()), Err(FsCryptError::AuthFailed), "byte {at}");
        }
        for at in 0..6 {
            let mut changed = wrapped;
            changed[at] ^= 1;
            assert_eq!(unwrap_volume_key(&changed, b"x"), Err(FsCryptError::BadFormat));
        }
        assert_eq!(unwrap_volume_key(&wrapped[..109], b"x"), Err(FsCryptError::BadFormat));
    }
}
