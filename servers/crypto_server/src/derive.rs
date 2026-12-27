//! Keys made from what a client gives.
//!
//! The secret of the server, drawn at its start, goes into each of them, with their owner and their use: what a client
//! gives is not enough to have its key elsewhere, and the same words given by two clients make two keys.

use crate::keystore::{KeyType, KEY_SIZE};
use crate::wire::wipe_bytes;

static SECRET: spin::Mutex<Option<[u8; KEY_SIZE]>> = spin::Mutex::new(None);

/// `None` if there is no random number to make the secret from.
pub fn derive(
    material: &[u8],
    owner: u64,
    key_type: KeyType,
    get_random: fn(&mut [u8]) -> bool,
) -> Option<[u8; KEY_SIZE]> {
    let mut guard = SECRET.lock();
    if guard.is_none() {
        let mut fresh = [0u8; KEY_SIZE];
        if !get_random(&mut fresh) {
            return None;
        }
        *guard = Some(fresh);
    }
    let mut hasher = blake3::Hasher::new_derive_key("Exo-OS crypto_server derived key v2");
    hasher.update(guard.as_ref()?).update(&owner.to_le_bytes()).update(&[key_type as u8]).update(material);
    Some(*hasher.finalize().as_bytes())
}

/// Forgets the secret: no key made before can be made again.
pub fn renew() {
    if let Some(secret) = SECRET.lock().as_mut() {
        wipe_bytes(secret);
    }
    *SECRET.lock() = None;
}
