//! Station side of 802.11 with WPA2-PSK (CCMP), without a radio.
//!
//! The driver of a card only has to send and receive whole 802.11 frames, tune to a channel and
//! give the time: everything else is here, the encryption included, and is tested against the real
//! `hostapd` (`scripts/wifi/run_wifi_check.py`).
//!
//! 1. [`Scanner`] collects the networks from the beacons.
//! 2. [`Station`] joins one of them, then turns Ethernet frames into 802.11 ones and back.
//!
//! What is left out, on purpose, because each of these has been a way in:
//!
//! - TKIP and WEP, even for broadcasts only: such a network is not joined;
//! - fragments and aggregates (FragAttacks): they are dropped, and never announced;
//! - putting a key back in place (KRACK): counters never go backwards for the same key.
//!
//! Not done: WPA3 (SAE), protected management frames, so anybody near can still disconnect the
//! station, and everything faster than 54 Mbit/s.

#![no_std]

extern crate alloc;

pub mod ccmp;
pub mod frame;
pub mod handshake;
pub mod scan;
pub mod station;

pub use frame::Mac;
pub use handshake::Pmk;
pub use scan::{Network, Scanner, Security};
pub use station::{Event, Failure, Station};
