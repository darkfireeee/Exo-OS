//! 802.11 frames: headers, elements, and the few management frames that a station uses.

use alloc::vec::Vec;

pub type Mac = [u8; 6];

pub const BROADCAST: Mac = [0xFF; 6];
/// Length of a header without a fourth address nor quality of service.
pub const HEADER: usize = 24;
pub const ETHERTYPE_EAPOL: u16 = 0x888E;

const TO_DS: u16 = 0x0100;
const FROM_DS: u16 = 0x0200;
const MORE_FRAGMENTS: u16 = 0x0400;
pub const PROTECTED: u16 = 0x4000;
/// Comes before the type of an Ethernet frame.
const LLC_SNAP: [u8; 6] = [0xAA, 0xAA, 0x03, 0, 0, 0];

pub const ELEMENT_SSID: u8 = 0;
pub const ELEMENT_RATES: u8 = 1;
pub const ELEMENT_CHANNEL: u8 = 3;
pub const ELEMENT_RSN: u8 = 48;
pub const ELEMENT_MORE_RATES: u8 = 50;
pub const ELEMENT_HT_OPERATION: u8 = 61;
pub const ELEMENT_VENDOR: u8 = 221;

/// In units of 500 kbit/s; the high bit marks those that every station must know.
const RATES: [u8; 8] = [0x82, 0x84, 0x8B, 0x96, 0x0C, 0x12, 0x18, 0x24];
const RATES_5_GHZ: [u8; 8] = [0x8C, 0x12, 0x98, 0x24, 0xB0, 0x48, 0x60, 0x6C];
const MORE_RATES: [u8; 4] = [0x30, 0x48, 0x60, 0x6C];

const CAPABILITY_NETWORK: u16 = 1;
pub const CAPABILITY_PRIVACY: u16 = 1 << 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    AssociationRequest,
    AssociationResponse,
    ProbeRequest,
    ProbeResponse,
    Beacon,
    Disassociation,
    Authentication,
    Deauthentication,
    Data,
}

impl Kind {
    const ALL: [(Self, u16); 9] = [
        (Self::AssociationRequest, 0x00),
        (Self::AssociationResponse, 0x10),
        (Self::ProbeRequest, 0x40),
        (Self::ProbeResponse, 0x50),
        (Self::Beacon, 0x80),
        (Self::Disassociation, 0xA0),
        (Self::Authentication, 0xB0),
        (Self::Deauthentication, 0xC0),
        (Self::Data, 0x08),
    ];

    fn bits(self) -> u16 {
        Self::ALL.iter().find(|(kind, _)| *kind == self).map_or(0, |(_, bits)| *bits)
    }
}

/// A received frame, whose header has been checked.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    pub kind: Kind,
    pub control: u16,
    pub to: Mac,
    pub from: Mac,
    /// The network of a management frame; the source of a data frame.
    pub third: Mac,
    pub header: &'a [u8],
    pub body: &'a [u8],
}

fn mac(bytes: &[u8], at: usize) -> Mac {
    let mut mac = [0; 6];
    mac.copy_from_slice(&bytes[at..at + 6]);
    mac
}

impl<'a> Frame<'a> {
    /// `None` for what a station does not handle: other kinds of frame, fragments, and data that
    /// does not come from an access point.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (header, body) = bytes.split_at_checked(HEADER)?;
        let control = u16::from_le_bytes([header[0], header[1]]);
        let (kind, _) = Kind::ALL.into_iter().find(|(_, bits)| *bits == control & 0xFF)?;
        let fragment = header[22] & 0x0F;
        if control & MORE_FRAGMENTS != 0 || fragment != 0 {
            return None;
        }
        let ways = control & (TO_DS | FROM_DS);
        if ways != if kind == Kind::Data { FROM_DS } else { 0 } {
            return None;
        }
        Some(Self { kind, control, to: mac(header, 4), from: mac(header, 10), third: mac(header, 16), header, body })
    }

    pub fn is_protected(&self) -> bool {
        self.control & PROTECTED != 0
    }
}

/// The elements at the end of a management frame: number, length, content.
pub fn elements(mut bytes: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    core::iter::from_fn(move || {
        let (&[number, length], rest) = bytes.split_first_chunk::<2>()?;
        let (content, rest) = rest.split_at_checked(length as usize)?;
        bytes = rest;
        Some((number, content))
    })
}

pub fn element(bytes: &[u8], wanted: u8) -> Option<&[u8]> {
    elements(bytes).find(|(number, _)| *number == wanted).map(|(_, content)| content)
}

pub fn push_element(frame: &mut Vec<u8>, number: u8, content: &[u8]) {
    let content = &content[..content.len().min(255)];
    frame.extend_from_slice(&[number, content.len() as u8]);
    frame.extend_from_slice(content);
}

fn header(kind: Kind, flags: u16, to: Mac, from: Mac, third: Mac, sequence: u16) -> Vec<u8> {
    let mut frame = Vec::with_capacity(HEADER + 64);
    frame.extend_from_slice(&(kind.bits() | flags).to_le_bytes());
    // How long the answer takes: the card writes it.
    frame.extend_from_slice(&[0, 0]);
    for address in [to, from, third] {
        frame.extend_from_slice(&address);
    }
    frame.extend_from_slice(&(sequence << 4).to_le_bytes());
    frame
}

/// "Who is there?", on the channel in use.
pub fn probe_request(me: Mac, sequence: u16) -> Vec<u8> {
    let mut frame = header(Kind::ProbeRequest, 0, BROADCAST, me, BROADCAST, sequence);
    push_element(&mut frame, ELEMENT_SSID, &[]);
    push_element(&mut frame, ELEMENT_RATES, &RATES);
    push_element(&mut frame, ELEMENT_MORE_RATES, &MORE_RATES);
    frame
}

/// The first step, that proves nothing: the handshake does.
pub fn authentication(me: Mac, bssid: Mac, sequence: u16) -> Vec<u8> {
    let mut frame = header(Kind::Authentication, 0, bssid, me, bssid, sequence);
    for field in [0u16, 1, 0] {
        frame.extend_from_slice(&field.to_le_bytes());
    }
    frame
}

pub fn association_request(me: Mac, bssid: Mac, sequence: u16, ssid: &[u8], channel: u8, rsn: &[u8]) -> Vec<u8> {
    let mut frame = header(Kind::AssociationRequest, 0, bssid, me, bssid, sequence);
    frame.extend_from_slice(&(CAPABILITY_NETWORK | CAPABILITY_PRIVACY).to_le_bytes());
    // Beacons between two listens.
    frame.extend_from_slice(&10u16.to_le_bytes());
    push_element(&mut frame, ELEMENT_SSID, ssid);
    if channel > 14 {
        push_element(&mut frame, ELEMENT_RATES, &RATES_5_GHZ);
    } else {
        push_element(&mut frame, ELEMENT_RATES, &RATES);
        push_element(&mut frame, ELEMENT_MORE_RATES, &MORE_RATES);
    }
    push_element(&mut frame, ELEMENT_RSN, rsn);
    frame
}

pub fn deauthentication(me: Mac, bssid: Mac, sequence: u16, reason: u16) -> Vec<u8> {
    let mut frame = header(Kind::Deauthentication, 0, bssid, me, bssid, sequence);
    frame.extend_from_slice(&reason.to_le_bytes());
    frame
}

/// Header of a data frame for `to`, sent through the access point.
pub fn data_header(me: Mac, bssid: Mac, to: Mac, sequence: u16, is_protected: bool) -> Vec<u8> {
    let flags = TO_DS | if is_protected { PROTECTED } else { 0 };
    header(Kind::Data, flags, bssid, me, to, sequence)
}

/// What follows the header of a data frame, in the clear.
pub fn data_body(ethertype: u16, payload: &[u8]) -> Vec<u8> {
    [&LLC_SNAP[..], &ethertype.to_be_bytes(), payload].concat()
}

/// Type and content of what [`data_body`] makes.
pub fn parse_data_body(body: &[u8]) -> Option<(u16, &[u8])> {
    let rest = body.strip_prefix(&LLC_SNAP[..])?;
    let (ethertype, payload) = rest.split_first_chunk::<2>()?;
    Some((u16::from_be_bytes(*ethertype), payload))
}
