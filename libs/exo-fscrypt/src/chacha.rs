//! ChaCha20 (RFC 8439) and XChaCha20, with numbers of 32 bits only: the usual crate wants registers of 128 bits, that the
//! kernel does not touch.

fn quarter_round(s: &mut [u32; 16], [a, b, c, d]: [usize; 4]) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

fn twenty_rounds(work: &mut [u32; 16]) {
    for _ in 0..10 {
        for column in 0..4 {
            quarter_round(work, [column, column + 4, column + 8, column + 12]);
        }
        for diagonal in 0..4 {
            quarter_round(work, [diagonal, (diagonal + 1) % 4 + 4, (diagonal + 2) % 4 + 8, (diagonal + 3) % 4 + 12]);
        }
    }
}

fn start(key: &[u8; 32], tail: [u32; 4]) -> [u32; 16] {
    let word = |i: usize| u32::from_le_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
    let mut state = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    (0..8).for_each(|i| state[4 + i] = word(i));
    state[12..].copy_from_slice(&tail);
    state
}

/// Mixes `data` with the keystream of `state`, whose word 12 counts the blocks.
fn xor(mut state: [u32; 16], data: &mut [u8]) {
    for chunk in data.chunks_mut(64) {
        let mut work = state;
        twenty_rounds(&mut work);
        for (i, bytes) in chunk.chunks_mut(4).enumerate() {
            let word = work[i].wrapping_add(state[i]).to_le_bytes();
            bytes.iter_mut().zip(word).for_each(|(byte, key)| *byte ^= key);
        }
        state[12] = state[12].wrapping_add(1);
    }
}

/// For a key that serves once.
pub fn chacha20_xor(key: &[u8; 32], data: &mut [u8]) {
    xor(start(key, [0; 4]), data);
}

#[cfg(any(test, feature = "password"))]
pub fn xchacha20_xor(key: &[u8; 32], nonce: &[u8; 24], data: &mut [u8]) {
    let word = |i: usize| u32::from_le_bytes([nonce[i * 4], nonce[i * 4 + 1], nonce[i * 4 + 2], nonce[i * 4 + 3]]);
    let mut work = start(key, [word(0), word(1), word(2), word(3)]);
    twenty_rounds(&mut work);
    let mut subkey = [0u8; 32];
    for (bytes, i) in subkey.chunks_mut(4).zip([0, 1, 2, 3, 12, 13, 14, 15]) {
        bytes.copy_from_slice(&work[i].to_le_bytes());
    }
    xor(start(&subkey, [1, 0, word(4), word(5)]), data);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8439, 2.3.2 and 2.4.2.
    #[test]
    fn the_examples_of_the_standard() {
        let key: [u8; 32] = core::array::from_fn(|i| i as u8);
        let mut block = [0u8; 64];
        xor(start(&key, [1, 0x0900_0000, 0x4a00_0000, 0]), &mut block);
        assert_eq!(block[..16], [0x10, 0xf1, 0xe7, 0xe4, 0xd1, 0x3b, 0x59, 0x15, 0x50, 0x0f, 0xdd, 0x1f, 0xa3, 0x20, 0x71, 0xc4]);
        assert_eq!(block[60..], [0xa2, 0x50, 0x3c, 0x4e]);
        let mut text = *b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        xor(start(&key, [1, 0, 0x4a00_0000, 0]), &mut text);
        assert_eq!(text[..8], [0x6e, 0x2e, 0x35, 0x9a, 0x25, 0x68, 0xf9, 0x80]);
        assert_eq!(text[112..], [0x87, 0x4d]);
    }

    /// draft-irtf-cfrg-xchacha-03, 2.2.1 (HChaCha20) through the keystream of A.3.2.
    #[test]
    fn the_example_of_xchacha20() {
        let key: [u8; 32] = core::array::from_fn(|i| 0x80 + i as u8);
        let nonce: [u8; 24] = core::array::from_fn(|i| if i == 23 { 0x58 } else { 0x40 + i as u8 });
        let mut text = *b"The dhole (pronounced \"dole\") is";
        xchacha20_xor(&key, &nonce, &mut text);
        assert_eq!(text[..16], [0x7d, 0x0a, 0x2e, 0x6b, 0x7f, 0x7c, 0x65, 0xa2, 0x36, 0x54, 0x26, 0x30, 0x29, 0x4e, 0x06, 0x3b]);
    }
}
