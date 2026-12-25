//! The networks around, read from their beacons.

use alloc::vec::Vec;

use crate::frame::{self, Frame, Kind, Mac};

/// Suites of the standard, after `00-0F-AC`.
const SUITES: [u8; 3] = [0x00, 0x0F, 0xAC];
const CIPHER_CCMP: u8 = 4;
const ACCESS_PSK: u8 = 2;
/// Protected management frames, required by the network.
const PROTECTED_MANAGEMENT_REQUIRED: u16 = 1 << 6;
const MAX_NETWORKS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Security {
    /// WPA2 with a password and AES: what [`crate::Station`] joins. Holds what the network said, that
    /// it must repeat under the protection of the password.
    Wpa2(Vec<u8>),
    Open,
    /// WPA3, companies, WEP, TKIP…
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Network {
    /// Any bytes, and possibly none for a hidden network.
    pub ssid: Vec<u8>,
    pub bssid: Mac,
    pub channel: u8,
    pub security: Security,
    /// In dBm, as the card measured it.
    pub signal: i8,
}

/// What this station asks for: CCMP for everything, and a password.
pub fn own_rsn() -> Vec<u8> {
    let suite = |kind| [SUITES[0], SUITES[1], SUITES[2], kind];
    let one = [1, 0];
    [&one[..], &suite(CIPHER_CCMP), &one, &suite(CIPHER_CCMP), &one, &suite(ACCESS_PSK), &[0, 0]].concat()
}

/// True if a network with this RSN element accepts [`own_rsn`].
fn accepts_us(rsn: &[u8]) -> bool {
    let is = |suite: &[u8], kind| suite[..3] == SUITES && suite[3] == kind;
    let mut left = rsn;
    let mut take = |size: usize| {
        let (taken, rest) = left.split_at_checked(size)?;
        left = rest;
        Some(taken)
    };
    let mut parts = || {
        if take(2)? != [1, 0] || !is(take(4)?, CIPHER_CCMP) {
            return None;
        }
        for wanted in [CIPHER_CCMP, ACCESS_PSK] {
            let count = u16::from_le_bytes(take(2)?.try_into().ok()?);
            if !take(4 * count as usize)?.chunks_exact(4).any(|suite| is(suite, wanted)) {
                return None;
            }
        }
        let capabilities = take(2).map_or(0, |bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
        (capabilities & PROTECTED_MANAGEMENT_REQUIRED == 0).then_some(())
    };
    parts().is_some()
}

/// Reads a beacon, or the answer to a probe.
pub fn parse_beacon(received: &Frame, signal: i8, tuned: u8) -> Option<Network> {
    if !matches!(received.kind, Kind::Beacon | Kind::ProbeResponse) || received.from != received.third {
        return None;
    }
    // Time (8), interval (2), capabilities (2).
    let (fixed, elements) = received.body.split_at_checked(12)?;
    let ssid = frame::element(elements, frame::ELEMENT_SSID)?;
    if ssid.len() > 32 {
        return None;
    }
    // Cards also hear the channels next to theirs.
    let said = [frame::ELEMENT_CHANNEL, frame::ELEMENT_HT_OPERATION]
        .into_iter()
        .find_map(|number| frame::element(elements, number)?.first().copied());
    let is_private = u16::from_le_bytes([fixed[10], fixed[11]]) & frame::CAPABILITY_PRIVACY != 0;
    let security = match frame::element(elements, frame::ELEMENT_RSN) {
        Some(rsn) if accepts_us(rsn) => Security::Wpa2(rsn.to_vec()),
        None if !is_private => Security::Open,
        _ => Security::Unsupported,
    };
    let is_hidden = ssid.iter().all(|&byte| byte == 0);
    Some(Network {
        ssid: if is_hidden { Vec::new() } else { ssid.to_vec() },
        bssid: received.from,
        channel: said.unwrap_or(tuned),
        security,
        signal,
    })
}

/// Collects the networks heard while the driver goes through the channels.
#[derive(Default)]
pub struct Scanner {
    networks: Vec<Network>,
}

impl Scanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Any received frame, its strength, and the channel to which the card was tuned.
    pub fn receive(&mut self, bytes: &[u8], signal: i8, tuned: u8) {
        let Some(found) = Frame::parse(bytes).and_then(|received| parse_beacon(&received, signal, tuned)) else {
            return;
        };
        if let Some(known) = self.networks.iter_mut().find(|known| known.bssid == found.bssid) {
            // The answer to a probe names a network that its beacons hide.
            if !(found.ssid.is_empty() && !known.ssid.is_empty()) {
                *known = found;
            }
        } else if self.networks.len() < MAX_NETWORKS {
            self.networks.push(found);
        }
    }

    /// Strongest first.
    pub fn networks(&self) -> Vec<Network> {
        let mut networks = self.networks.clone();
        networks.sort_by_key(|network| core::cmp::Reverse(network.signal));
        networks
    }

    /// The strongest access point of the network `ssid` that can be joined.
    pub fn best(&self, ssid: &[u8]) -> Option<Network> {
        self.networks().into_iter().find(|network| network.ssid == ssid && matches!(network.security, Security::Wpa2(_)))
    }
}
