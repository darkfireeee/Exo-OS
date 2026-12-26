//! XChaCha20-Poly1305 (RustCrypto), for the keys that the server holds.
//!
//! What it seals: `nonce[24] || ciphertext || tag[16]`. The nonce is random: with 24 bytes, two of them never meet, even
//! after a restart, and there is no counter to keep.

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};

use crate::wire::wipe_bytes;

pub const KEY_SIZE: usize = 32;
pub const NONCE_SIZE: usize = 24;
pub const TAG_SIZE: usize = 16;
/// What is added to a message.
pub const OVERHEAD: usize = NONCE_SIZE + TAG_SIZE;

/// Seals `message` into `out`, for a use that `context` names. Returns the size. `None`: no room, or no random number.
pub fn seal(
    key: &[u8; KEY_SIZE],
    message: &[u8],
    context: &[u8],
    get_random: fn(&mut [u8]) -> bool,
    out: &mut [u8],
) -> Option<usize> {
    let size = message.len().checked_add(OVERHEAD)?;
    let (nonce, rest) = out.get_mut(..size)?.split_at_mut(NONCE_SIZE);
    if !get_random(nonce) {
        return None;
    }
    let (text, tag) = rest.split_at_mut(message.len());
    text.copy_from_slice(message);
    match XChaCha20Poly1305::new(key.into()).encrypt_in_place_detached(XNonce::from_slice(nonce), context, text) {
        Ok(made) => {
            tag.copy_from_slice(&made);
            Some(size)
        }
        Err(_) => {
            wipe_bytes(text);
            None
        }
    }
}

/// Opens what [`seal`] has made. Returns the size of the message, that may be 0. `None`: something was changed.
pub fn open(key: &[u8; KEY_SIZE], sealed: &[u8], context: &[u8], out: &mut [u8]) -> Option<usize> {
    let size = sealed.len().checked_sub(OVERHEAD)?;
    let (nonce, rest) = sealed.split_at(NONCE_SIZE);
    let (text, tag) = rest.split_at(size);
    let out = out.get_mut(..size)?;
    out.copy_from_slice(text);
    let cipher = XChaCha20Poly1305::new(key.into());
    if cipher.decrypt_in_place_detached(XNonce::from_slice(nonce), context, out, Tag::from_slice(tag)).is_err() {
        wipe_bytes(out);
        return None;
    }
    Some(size)
}
