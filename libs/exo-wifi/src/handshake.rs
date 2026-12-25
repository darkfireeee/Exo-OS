//! The four messages that prove, both ways, that the password is known, and that give the keys.
//! Then the two messages that change the key of the broadcasts.

use alloc::vec::Vec;

use aes_kw::KekAes128;
use hmac::{Hmac, KeyInit, Mac as _};
use sha1::Sha1;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::ccmp::Key;
use crate::frame::{self, Mac};

type HmacSha1 = Hmac<Sha1>;

const VERSION_HMAC_SHA1_AES: u16 = 2;
const PAIRWISE: u16 = 1 << 3;
const INSTALL: u16 = 1 << 6;
const ACK: u16 = 1 << 7;
const MIC: u16 = 1 << 8;
const SECURE: u16 = 1 << 9;
const ERROR: u16 = 1 << 10;
const REQUEST: u16 = 1 << 11;
const ENCRYPTED: u16 = 1 << 12;
/// What each message of the network has, and nothing else.
const FIRST: u16 = PAIRWISE | ACK;
const NEXT_FIRST: u16 = FIRST | SECURE;
const THIRD: u16 = PAIRWISE | INSTALL | ACK | MIC | SECURE | ENCRYPTED;
const NEW_GROUP_KEY: u16 = ACK | MIC | SECURE | ENCRYPTED;

const EAPOL_KEY: u8 = 3;
const DESCRIPTOR_RSN: u8 = 2;
/// Version, type and length, then the descriptor up to the key data.
const EAPOL_HEADER: usize = 4;
const FIXED: usize = EAPOL_HEADER + 95;
const MIC_AT: usize = EAPOL_HEADER + 77;
/// `00-0F-AC 01`: the key of the broadcasts, inside a vendor element.
const GROUP_KEY: [u8; 4] = [0x00, 0x0F, 0xAC, 1];

fn hmac_sha1(key: &[u8], parts: &[&[u8]]) -> [u8; 20] {
    // HMAC takes keys of any length.
    let mut mac = HmacSha1::new_from_slice(key).unwrap_or_else(|_| unreachable!());
    parts.iter().for_each(|part| mac.update(part));
    mac.finalize().into_bytes().into()
}

/// The secret shared by a network and its stations.
#[derive(Clone)]
pub struct Pmk(Zeroizing<[u8; 32]>);

impl Pmk {
    /// From the password that people type: 8 to 63 characters. Slow on purpose: about 16,000 SHA-1.
    pub fn from_password(password: &str, ssid: &[u8]) -> Option<Self> {
        let is_valid = (8..=63).contains(&password.len()) && password.bytes().all(|byte| (b' '..=b'~').contains(&byte));
        if !is_valid || ssid.is_empty() || ssid.len() > 32 {
            return None;
        }
        let mut key = Zeroizing::new([0; 32]);
        for (block, number) in key.chunks_mut(20).zip(1u32..) {
            let mut turn = Zeroizing::new(hmac_sha1(password.as_bytes(), &[ssid, &number.to_be_bytes()]));
            let mut sum = turn.clone();
            for _ in 1..4096 {
                *turn = hmac_sha1(password.as_bytes(), &[&turn[..]]);
                sum.iter_mut().zip(turn.iter()).for_each(|(sum, byte)| *sum ^= byte);
            }
            block.copy_from_slice(&sum[..block.len()]);
        }
        Some(Self(key))
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }
}

/// Keys of one association: to sign the handshake, to hide its keys, and for the data.
#[derive(Clone, PartialEq, Eq)]
struct Keys(Zeroizing<[u8; 48]>);

impl Keys {
    fn new(pmk: &Pmk, network: &Mac, me: &Mac, theirs: &[u8; 32], mine: &[u8; 32]) -> Self {
        let mut keys = Zeroizing::new([0; 48]);
        let (low, high) = (network.min(me), network.max(me));
        let (first, second) = (theirs.min(mine), theirs.max(mine));
        for (block, number) in keys.chunks_mut(20).zip(0u8..) {
            let label = b"Pairwise key expansion\0";
            let hash = Zeroizing::new(hmac_sha1(&pmk.0[..], &[label, low, high, first, second, &[number]]));
            block.copy_from_slice(&hash[..block.len()]);
        }
        Self(keys)
    }

    fn sign(&self, message: &[u8]) -> [u8; 16] {
        // The signature is computed with zeros in its place.
        let hash = hmac_sha1(&self.0[..16], &[&message[..MIC_AT], &[0; 16], &message[MIC_AT + 16..]]);
        let mut mic = [0; 16];
        mic.copy_from_slice(&hash[..16]);
        mic
    }

    fn unwrap(&self, wrapped: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        let mut key = Zeroizing::new([0; 16]);
        key.copy_from_slice(&self.0[16..32]);
        KekAes128::from(*key).unwrap_vec(wrapped).ok().map(Zeroizing::new)
    }

    fn data(&self) -> Key {
        let mut key = Zeroizing::new([0; 16]);
        key.copy_from_slice(&self.0[32..]);
        key
    }
}

/// A message, whose length has been checked.
struct Message<'a> {
    whole: &'a [u8],
    info: u16,
    counter: u64,
    nonce: &'a [u8; 32],
    /// Number of the last broadcast sent with the key given.
    broadcasts: u64,
    data: &'a [u8],
}

impl<'a> Message<'a> {
    fn parse(payload: &'a [u8]) -> Option<Self> {
        let length = u16::from_be_bytes([*payload.get(2)?, *payload.get(3)?]) as usize;
        // What follows is the padding of a short Ethernet frame.
        let whole = payload.get(..EAPOL_HEADER + length)?;
        if whole.len() < FIXED || whole[1] != EAPOL_KEY || whole[4] != DESCRIPTOR_RSN {
            return None;
        }
        let short = |at: usize| u16::from_be_bytes([whole[at], whole[at + 1]]);
        let info = short(5);
        let data = &whole[FIXED..];
        if info & 7 != VERSION_HMAC_SHA1_AES || info & (ERROR | REQUEST) != 0 || short(FIXED - 2) as usize != data.len() {
            return None;
        }
        let rsc = &whole[EAPOL_HEADER + 61..];
        Some(Self {
            whole,
            info,
            counter: u64::from_be_bytes(whole[9..17].try_into().ok()?),
            nonce: whole[17..].first_chunk()?,
            broadcasts: u64::from_le_bytes([rsc[0], rsc[1], rsc[2], rsc[3], rsc[4], rsc[5], 0, 0]),
            data,
        })
    }

    fn is_signed_by(&self, keys: &Keys) -> bool {
        keys.sign(self.whole)[..].ct_eq(&self.whole[MIC_AT..MIC_AT + 16]).into()
    }
}

/// The key of the broadcasts.
#[derive(Clone, PartialEq, Eq)]
pub struct GroupKey {
    pub number: u8,
    pub key: Key,
    pub last: u64,
}

fn group_key(data: &[u8], last: u64) -> Option<GroupKey> {
    let content = frame::elements(data).filter(|(number, _)| *number == frame::ELEMENT_VENDOR);
    let content = content.filter_map(|(_, content)| content.strip_prefix(&GROUP_KEY[..])).next()?;
    let &[flags, _, ref key @ ..] = content else { return None };
    let number = flags & 3;
    // Zero is the number of the key of this station alone.
    if number == 0 {
        return None;
    }
    Some(GroupKey { number, key: Zeroizing::new(key.try_into().ok()?), last })
}

/// What a message leads to.
pub enum Step {
    /// Send this answer.
    Answer(Vec<u8>),
    /// Send this answer, then use these keys. `pair` is `None` when the station already uses it.
    Ready { answer: Vec<u8>, pair: Option<Key>, group: GroupKey },
    /// The network does not say here what it says in its beacons: somebody changed them.
    Deceived,
}

pub struct Handshake {
    pmk: Pmk,
    network: Mac,
    me: Mac,
    mine: [u8; 32],
    own_rsn: Vec<u8>,
    network_rsn: Vec<u8>,
    /// Derived from a message that proves nothing yet.
    offered: Option<Keys>,
    /// Confirmed by a signed message.
    keys: Option<Keys>,
    /// The last message with a right signature: the next one must be higher.
    counter: Option<u64>,
}

impl Handshake {
    /// `nonce` must be random, and used for this association only.
    pub fn new(pmk: Pmk, network: Mac, me: Mac, nonce: [u8; 32], own_rsn: Vec<u8>, network_rsn: Vec<u8>) -> Self {
        Self { pmk, network, me, mine: nonce, own_rsn, network_rsn, offered: None, keys: None, counter: None }
    }

    /// Handles a message of the network. `None`: it is ignored, whatever the reason.
    pub fn receive(&mut self, payload: &[u8]) -> Option<Step> {
        let message = Message::parse(payload)?;
        if self.counter.is_some_and(|last| message.counter <= last) {
            return None;
        }
        match message.info & (PAIRWISE | INSTALL | ACK | MIC | SECURE | ENCRYPTED) {
            FIRST => self.first(&message, 0),
            // The network changes the keys of a connection.
            NEXT_FIRST if self.keys.is_some() => self.first(&message, SECURE),
            THIRD => self.third(&message),
            NEW_GROUP_KEY => self.new_group_key(&message),
            _ => None,
        }
    }

    /// Anybody can send this one: nothing in use changes.
    fn first(&mut self, message: &Message, secure: u16) -> Option<Step> {
        let keys = Keys::new(&self.pmk, &self.network, &self.me, message.nonce, &self.mine);
        let mut rsn = Vec::new();
        frame::push_element(&mut rsn, frame::ELEMENT_RSN, &self.own_rsn);
        let answer = answer(&keys, PAIRWISE | MIC | secure, message.counter, &self.mine, &rsn);
        self.offered = Some(keys);
        Some(Step::Answer(answer))
    }

    fn third(&mut self, message: &Message) -> Option<Step> {
        // The network sends it again if the last answer was lost: the keys are then those in use.
        let keys = [&self.offered, &self.keys].into_iter().flatten().find(|keys| message.is_signed_by(keys))?.clone();
        let data = keys.unwrap(message.data)?;
        self.counter = Some(message.counter);
        if frame::element(&data, frame::ELEMENT_RSN) != Some(&self.network_rsn[..]) {
            return Some(Step::Deceived);
        }
        let group = group_key(&data, message.broadcasts)?;
        let answer = answer(&keys, PAIRWISE | MIC | SECURE, message.counter, &[0; 32], &[]);
        // The same keys must not be put in place again: their counters would start again.
        let is_new = self.keys.as_ref() != Some(&keys);
        let pair = is_new.then(|| keys.data());
        self.keys = Some(keys);
        self.offered = None;
        Some(Step::Ready { answer, pair, group })
    }

    fn new_group_key(&mut self, message: &Message) -> Option<Step> {
        let keys = self.keys.as_ref().filter(|keys| message.is_signed_by(keys))?;
        let data = keys.unwrap(message.data)?;
        self.counter = Some(message.counter);
        let group = group_key(&data, message.broadcasts)?;
        Some(Step::Ready { answer: answer(keys, MIC | SECURE, message.counter, &[0; 32], &[]), pair: None, group })
    }
}

fn answer(keys: &Keys, info: u16, counter: u64, nonce: &[u8; 32], data: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(FIXED + data.len());
    message.extend_from_slice(&[1, EAPOL_KEY]);
    message.extend_from_slice(&((FIXED - EAPOL_HEADER + data.len()) as u16).to_be_bytes());
    message.push(DESCRIPTOR_RSN);
    message.extend_from_slice(&(info | VERSION_HMAC_SHA1_AES).to_be_bytes());
    message.extend_from_slice(&[0, 0]);
    message.extend_from_slice(&counter.to_be_bytes());
    message.extend_from_slice(nonce);
    // Initial vector (16), number of the last broadcast (8), reserved (8), signature (16).
    message.extend_from_slice(&[0; 48]);
    message.extend_from_slice(&(data.len() as u16).to_be_bytes());
    message.extend_from_slice(data);
    let mic = keys.sign(&message);
    message[MIC_AT..MIC_AT + 16].copy_from_slice(&mic);
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Annex J of IEEE 802.11.
    #[test]
    fn passwords_of_the_standard() {
        let hex = |pmk: Option<Pmk>| pmk.unwrap().0.iter().map(|byte| alloc::format!("{byte:02x}")).collect::<alloc::string::String>();
        assert_eq!(hex(Pmk::from_password("password", b"IEEE")), "f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e");
        assert_eq!(hex(Pmk::from_password("ThisIsAPassword", b"ThisIsASSID")), "0dc0d6eb90555ed6419756b9a15ec3e3209b63df707dd508d14581f8982721af");
    }

    #[test]
    fn impossible_passwords() {
        for (password, ssid) in [("1234567", &b"a"[..]), (&"x".repeat(64), b"a"), ("pass\nword", b"a"), ("motdepassé", b"a"), ("password", b""), ("password", &[b'a'; 33])] {
            assert!(Pmk::from_password(password, ssid).is_none());
        }
    }
}
