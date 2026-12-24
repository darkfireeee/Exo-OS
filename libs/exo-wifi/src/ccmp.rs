//! CCMP: what protects each data frame, with AES-128 in CCM mode.

use alloc::vec::Vec;

use aes::Aes128;
use ccm::aead::generic_array::GenericArray;
use ccm::aead::{AeadInPlace, KeyInit};
use ccm::consts::{U13, U8};
use ccm::Ccm;
use zeroize::Zeroizing;

use crate::frame::{Mac, HEADER, PROTECTED};

pub type Key = Zeroizing<[u8; 16]>;

type Cipher = Ccm<Aes128, U8, U13>;

const CCMP_HEADER: usize = 8;
const TAG: usize = 8;
const EXTENDED_IV: u8 = 1 << 5;
/// Frame numbers have 48 bits.
const LAST_NUMBER: u64 = (1 << 48) - 1;

/// Subtype, retry, power and "more data", that the card may change on the way.
const CONTROL_MASK: u16 = !(0x0070 | 0x0800 | 0x1000 | 0x2000);

/// What is authenticated without being hidden.
fn associated_data(header: &[u8; HEADER]) -> [u8; HEADER - 2] {
    let control = u16::from_le_bytes([header[0], header[1]]) & CONTROL_MASK | PROTECTED;
    let mut data = [0; HEADER - 2];
    data[..2].copy_from_slice(&control.to_le_bytes());
    data[2..20].copy_from_slice(&header[4..22]);
    // The number of the fragment, without that of the frame.
    data[20] = header[22] & 0x0F;
    data
}

fn nonce(from: &[u8], number: u64) -> GenericArray<u8, U13> {
    let mut nonce = GenericArray::default();
    nonce[1..7].copy_from_slice(from);
    nonce[7..].copy_from_slice(&number.to_be_bytes()[2..]);
    nonce
}

/// Number of the key and number of the frame, as written in the frame.
pub fn read_header(body: &[u8]) -> Option<(u8, u64)> {
    let head = body.first_chunk::<CCMP_HEADER>()?;
    if head[3] & EXTENDED_IV == 0 {
        return None;
    }
    let number = u64::from_be_bytes([0, 0, head[7], head[6], head[5], head[4], head[1], head[0]]);
    Some((head[3] >> 6, number))
}

/// The key of what this station sends. A frame number is never used twice.
pub struct Sender {
    cipher: Cipher,
    last: u64,
}

impl Sender {
    pub fn new(key: &Key) -> Self {
        Self { cipher: Cipher::new(GenericArray::from_slice(&key[..])), last: 0 }
    }

    /// Makes the whole frame, from its header and its content. `None` once every number has been
    /// used: the station has to join again.
    pub fn seal(&mut self, header: &[u8], body: &[u8]) -> Option<Vec<u8>> {
        let header: &[u8; HEADER] = header.try_into().ok()?;
        if self.last == LAST_NUMBER {
            return None;
        }
        self.last += 1;
        let n = self.last.to_le_bytes();
        let mut hidden = body.to_vec();
        let nonce = nonce(&header[10..16], self.last);
        let tag = self.cipher.encrypt_in_place_detached(&nonce, &associated_data(header), &mut hidden).ok()?;
        let head = [n[0], n[1], 0, EXTENDED_IV, n[2], n[3], n[4], n[5]];
        Some([&header[..], &head, &hidden, &tag].concat())
    }
}

/// A key of what this station receives. A frame number is accepted once, and only upwards.
pub struct Receiver {
    cipher: Cipher,
    last: u64,
}

impl Receiver {
    /// `last`: number of the last frame already sent with this key.
    pub fn new(key: &Key, last: u64) -> Self {
        Self { cipher: Cipher::new(GenericArray::from_slice(&key[..])), last }
    }

    /// The content of a frame, `None` if it is not authentic or has already been received.
    pub fn open(&mut self, header: &[u8], body: &[u8], from: &Mac) -> Option<Vec<u8>> {
        let header: &[u8; HEADER] = header.try_into().ok()?;
        let (_, number) = read_header(body)?;
        if number <= self.last {
            return None;
        }
        let (hidden, tag) = body[CCMP_HEADER..].split_last_chunk::<TAG>()?;
        let mut content = hidden.to_vec();
        let nonce = nonce(from, number);
        self.cipher.decrypt_in_place_detached(&nonce, &associated_data(header), &mut content, tag.into()).ok()?;
        // Only an authentic frame moves the counter.
        self.last = number;
        Some(content)
    }
}
