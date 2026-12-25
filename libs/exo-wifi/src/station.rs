//! Joins one network, then carries Ethernet frames over it.

use alloc::vec;
use alloc::vec::Vec;

use crate::ccmp::{self, Receiver, Sender};
use crate::frame::{self, Frame, Kind, Mac, ETHERTYPE_EAPOL};
use crate::handshake::{GroupKey, Handshake, Pmk, Step};
use crate::scan::{own_rsn, Network, Security};

/// Time given to the network to answer, in milliseconds, and how many times it is asked.
const ANSWER_MS: u64 = 300;
const TRIES: u32 = 4;
const HANDSHAKE_MS: u64 = 5_000;
/// An access point speaks ten times a second.
const SILENCE_MS: u64 = 5_000;
/// The lowest type of an Ethernet frame: below, it is a length.
const FIRST_ETHERTYPE: u16 = 0x0600;
const REASON_LEAVING: u16 = 3;
const REASON_ELEMENT_CHANGED: u16 = 17;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Not heard, or not any more.
    NoAnswer,
    /// Refused by the network, with its reason (`status code`).
    Refused(u16),
    /// The network ended the handshake after our answer.
    WrongPassword,
    /// The beacons do not say what the network says once the password protects it.
    Deceived,
    /// The network ended the connection, with its reason. Anybody can send this.
    Disconnected(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A frame for the radio.
    Send(Vec<u8>),
    /// Ethernet frames can be sent.
    Connected,
    /// An Ethernet frame for this station.
    Received(Vec<u8>),
    /// The end: this station is of no use any more.
    Lost(Failure),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Authenticating,
    Associating,
    /// `true` once this station has answered.
    Handshake(bool),
    Connected,
    Over,
}

pub struct Station {
    network: Network,
    me: Mac,
    phase: Phase,
    /// When to ask again, or to give up.
    deadline: u64,
    tries: u32,
    heard: u64,
    sequence: u16,
    handshake: Handshake,
    sender: Option<Sender>,
    receiver: Option<Receiver>,
    /// By number. The one before is still used while the others get the new one.
    groups: [Option<(GroupKey, Receiver)>; 4],
}

impl Station {
    /// `nonce` must be random, and new each time. `None` for a network that is not WPA2 with AES.
    /// The card is already tuned to the channel. Gives the first frame to send.
    pub fn join(network: Network, pmk: Pmk, me: Mac, nonce: [u8; 32], now: u64) -> Option<(Self, Vec<Event>)> {
        let Security::Wpa2(rsn) = &network.security else { return None };
        let handshake = Handshake::new(pmk, network.bssid, me, nonce, own_rsn(), rsn.clone());
        let mut station = Self {
            network,
            me,
            phase: Phase::Authenticating,
            deadline: 0,
            tries: 0,
            heard: now,
            sequence: 0,
            handshake,
            sender: None,
            receiver: None,
            groups: [const { None }; 4],
        };
        let events = station.ask(now);
        Some((station, events))
    }

    pub fn is_connected(&self) -> bool {
        self.phase == Phase::Connected
    }

    fn next_sequence(&mut self) -> u16 {
        self.sequence = (self.sequence + 1) & 0xFFF;
        self.sequence
    }

    /// Sends the question of the current phase, once more.
    fn ask(&mut self, now: u64) -> Vec<Event> {
        let (bssid, sequence) = (self.network.bssid, self.next_sequence());
        self.tries += 1;
        self.deadline = now + ANSWER_MS;
        vec![Event::Send(if self.phase == Phase::Authenticating {
            frame::authentication(self.me, bssid, sequence)
        } else {
            frame::association_request(self.me, bssid, sequence, &self.network.ssid, self.network.channel, &own_rsn())
        })]
    }

    fn lose(&mut self, why: Failure) -> Vec<Event> {
        self.phase = Phase::Over;
        // The keys go with them.
        (self.sender, self.receiver, self.groups) = (None, None, [const { None }; 4]);
        vec![Event::Lost(why)]
    }

    /// To be called at least every 100 ms.
    pub fn tick(&mut self, now: u64) -> Vec<Event> {
        match self.phase {
            Phase::Authenticating | Phase::Associating if now >= self.deadline => {
                if self.tries < TRIES { self.ask(now) } else { self.lose(Failure::NoAnswer) }
            }
            Phase::Handshake(answered) if now >= self.deadline => {
                self.lose(if answered { Failure::WrongPassword } else { Failure::NoAnswer })
            }
            Phase::Connected if now >= self.heard + SILENCE_MS => self.lose(Failure::NoAnswer),
            _ => Vec::new(),
        }
    }

    /// Any frame that the radio has received.
    pub fn receive(&mut self, bytes: &[u8], now: u64) -> Vec<Event> {
        let Some(received) = Frame::parse(bytes) else { return Vec::new() };
        let is_for_all = received.to[0] & 1 != 0;
        if self.phase == Phase::Over || received.from != self.network.bssid || !is_for_all && received.to != self.me {
            return Vec::new();
        }
        self.heard = now;
        if received.kind == Kind::Data {
            return self.data(&received, is_for_all, now).unwrap_or_default();
        }
        if received.third != self.network.bssid || received.is_protected() {
            return Vec::new();
        }
        let field = |at: usize| Some(u16::from_le_bytes([*received.body.get(at)?, *received.body.get(at + 1)?]));
        let answer = match received.kind {
            Kind::Authentication if self.phase == Phase::Authenticating && field(0) == Some(0) && field(2) == Some(2) => field(4),
            Kind::AssociationResponse if self.phase == Phase::Associating => field(2),
            Kind::Deauthentication | Kind::Disassociation => {
                let reason = field(0).unwrap_or(0);
                let is_answered = self.phase == Phase::Handshake(true);
                return self.lose(if is_answered { Failure::WrongPassword } else { Failure::Disconnected(reason) });
            }
            _ => None,
        };
        match (answer, self.phase) {
            (None, _) => Vec::new(),
            (Some(0), Phase::Authenticating) => {
                (self.phase, self.tries) = (Phase::Associating, 0);
                self.ask(now)
            }
            (Some(0), _) => {
                (self.phase, self.deadline) = (Phase::Handshake(false), now + HANDSHAKE_MS);
                Vec::new()
            }
            (Some(status), _) => self.lose(Failure::Refused(status)),
        }
    }

    fn data(&mut self, received: &Frame, is_for_all: bool, now: u64) -> Option<Vec<Event>> {
        if !matches!(self.phase, Phase::Handshake(_) | Phase::Connected) || received.third == self.me {
            return None;
        }
        let from = &self.network.bssid;
        let clear;
        let body = if received.is_protected() {
            // Each key for its own use: whoever knows that of the broadcasts, any other station,
            // must not speak to this one alone.
            let (number, _) = ccmp::read_header(received.body)?;
            let receiver = if is_for_all {
                self.groups[number as usize].as_mut().map(|(_, receiver)| receiver)
            } else {
                self.receiver.as_mut().filter(|_| number == 0)
            }?;
            clear = receiver.open(received.header, received.body, from)?;
            &clear[..]
        } else {
            received.body
        };
        let (ethertype, payload) = frame::parse_data_body(body)?;
        if ethertype == ETHERTYPE_EAPOL {
            // Only the access point itself.
            return if is_for_all || received.third != *from { None } else { self.key_message(payload, received.is_protected(), now) };
        }
        if !received.is_protected() || self.phase != Phase::Connected || ethertype < FIRST_ETHERTYPE {
            return None;
        }
        Some(vec![Event::Received([&received.to[..], &received.third, &ethertype.to_be_bytes(), payload].concat())])
    }

    fn key_message(&mut self, payload: &[u8], is_protected: bool, now: u64) -> Option<Vec<Event>> {
        let (answer, keys) = match self.handshake.receive(payload)? {
            Step::Answer(answer) => (answer, None),
            Step::Ready { answer, pair, group } => (answer, Some((pair, group))),
            Step::Deceived => {
                let bye = frame::deauthentication(self.me, self.network.bssid, self.next_sequence(), REASON_ELEMENT_CHANGED);
                return Some([vec![Event::Send(bye)], self.lose(Failure::Deceived)].concat());
            }
        };
        // As the message came: a network that has not received the last answer has no key yet.
        let mut events = vec![Event::Send(self.wrap(self.network.bssid, ETHERTYPE_EAPOL, &answer, is_protected)?)];
        if let Phase::Handshake(_) = self.phase {
            (self.phase, self.deadline) = (Phase::Handshake(true), now + HANDSHAKE_MS);
        }
        if let Some((pair, group)) = keys {
            if let Some(key) = pair {
                (self.sender, self.receiver) = (Some(Sender::new(&key)), Some(Receiver::new(&key, 0)));
            }
            let place = &mut self.groups[group.number as usize];
            // The same key again: its counter must not go back.
            if place.as_ref().is_none_or(|(known, _)| known.key != group.key) {
                let receiver = Receiver::new(&group.key, group.last);
                *place = Some((group, receiver));
            }
            if self.phase != Phase::Connected {
                self.phase = Phase::Connected;
                events.push(Event::Connected);
            }
        }
        Some(events)
    }

    fn wrap(&mut self, to: Mac, ethertype: u16, payload: &[u8], is_protected: bool) -> Option<Vec<u8>> {
        let sequence = self.next_sequence();
        let header = frame::data_header(self.me, self.network.bssid, to, sequence, is_protected);
        let body = frame::data_body(ethertype, payload);
        if is_protected { self.sender.as_mut()?.seal(&header, &body) } else { Some([header, body].concat()) }
    }

    /// The radio frame that carries this Ethernet frame. `None` if it cannot be sent.
    pub fn send(&mut self, ethernet: &[u8]) -> Option<Vec<u8>> {
        let (head, payload) = ethernet.split_first_chunk::<14>()?;
        let ethertype = u16::from_be_bytes([head[12], head[13]]);
        let to = *head.first_chunk::<6>()?;
        if self.phase != Phase::Connected || head[6..12] != self.me || ethertype < FIRST_ETHERTYPE {
            return None;
        }
        self.wrap(to, ethertype, payload, true)
    }

    /// Tells the network that this station leaves.
    pub fn leave(&mut self) -> Option<Vec<u8>> {
        if self.phase == Phase::Over {
            return None;
        }
        let bye = frame::deauthentication(self.me, self.network.bssid, self.next_sequence(), REASON_LEAVING);
        self.lose(Failure::Disconnected(REASON_LEAVING));
        Some(bye)
    }
}
