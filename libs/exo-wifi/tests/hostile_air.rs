//! Whatever the radio brings: never a panic, never a frame accepted by mistake.

use exo_wifi::frame::{self, Kind};
use exo_wifi::{Event, Network, Pmk, Scanner, Security, Station};

const ME: [u8; 6] = [2, 0, 0, 0, 0, 2];
const AP: [u8; 6] = [2, 0, 0, 0, 0, 1];

/// The same numbers at each run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
}

fn network() -> Network {
    Network { ssid: b"home".to_vec(), bssid: AP, channel: 6, security: Security::Wpa2(exo_wifi::scan::own_rsn()), signal: -40 }
}

fn joined_as_far_as_the_handshake() -> Station {
    let (mut station, _) = Station::join(network(), Pmk::from_bytes([7; 32]), ME, [9; 32], 0).unwrap();
    let header = |control: u16| [&control.to_le_bytes()[..], &[0, 0], &ME, &AP, &AP, &[0, 0]].concat();
    let asked = station.receive(&[header(0xB0), vec![0, 0, 2, 0, 0, 0]].concat(), 1);
    assert!(matches!(&asked[..], [Event::Send(_)]), "{asked:?}");
    assert!(station.receive(&[header(0x10), vec![0x11, 0, 0, 0, 1, 0xC0]].concat(), 2).is_empty());
    station
}

fn eapol(message: &[u8]) -> Vec<u8> {
    let header = [&0x0208u16.to_le_bytes()[..], &[0, 0], &ME, &AP, &AP, &[0, 0]].concat();
    [header, frame::data_body(frame::ETHERTYPE_EAPOL, message)].concat()
}

/// First message of the handshake: anybody can make it.
fn first_message(counter: u64) -> Vec<u8> {
    let mut message = vec![2, 3, 0, 95, 2, 0x00, 0x8A, 0, 16];
    message.extend_from_slice(&counter.to_be_bytes());
    message.extend_from_slice(&[5; 32]);
    message.resize(99, 0);
    message
}

#[test]
fn anything_at_any_moment() {
    let mut random = Random(0x1234_5678_9ABC_DEF1);
    let mut stations = [Station::join(network(), Pmk::from_bytes([7; 32]), ME, [9; 32], 0).unwrap().0, joined_as_far_as_the_handshake(), joined_as_far_as_the_handshake()];
    stations[2].receive(&eapol(&first_message(1)), 3);
    let mut scanner = Scanner::new();
    let samples = [
        eapol(&first_message(2)),
        frame::association_request(AP, ME, 1, b"home", 6, &exo_wifi::scan::own_rsn()),
        frame::authentication(AP, ME, 1),
        [&[0x80, 0, 0, 0][..], &frame::BROADCAST, &AP, &AP, &[0; 14], &[0, 4], b"home", &[48, 20], &exo_wifi::scan::own_rsn()].concat(),
    ];
    for turn in 0..300_000 {
        let mut bytes = if turn % 4 == 0 {
            (0..random.below(200)).map(|_| random.next() as u8).collect()
        } else {
            samples[random.below(samples.len())].clone()
        };
        for _ in 0..random.below(6) {
            if !bytes.is_empty() {
                let at = random.below(bytes.len());
                bytes[at] = random.next() as u8;
            }
        }
        bytes.truncate(random.below(260));
        // Ends of a connection are the only thing that an unknown sender may cause.
        let kind = frame::Frame::parse(&bytes).map(|received| received.kind);
        scanner.receive(&bytes, 0, 1);
        for station in &mut stations {
            for event in station.receive(&bytes, 4) {
                assert!(!matches!(event, Event::Connected | Event::Received(_)), "{bytes:02x?}");
                if matches!(event, Event::Lost(_)) {
                    assert!(!matches!(kind, Some(Kind::Data)), "{bytes:02x?}");
                }
            }
        }
        if turn % 1000 == 0 {
            stations = [Station::join(network(), Pmk::from_bytes([7; 32]), ME, [9; 32], 0).unwrap().0, joined_as_far_as_the_handshake(), joined_as_far_as_the_handshake()];
            stations[2].receive(&eapol(&first_message(1)), 3);
        }
    }
    assert!(scanner.networks().len() <= 128);
}

#[test]
fn a_silent_network_is_given_up() {
    let (mut station, first) = Station::join(network(), Pmk::from_bytes([7; 32]), ME, [9; 32], 0).unwrap();
    let mut asked = first.len();
    for now in (0..5_000).step_by(100) {
        for event in station.tick(now) {
            match event {
                Event::Send(_) => asked += 1,
                Event::Lost(why) => {
                    assert_eq!((asked, why), (4, exo_wifi::Failure::NoAnswer));
                    return;
                }
                other => panic!("{other:?}"),
            }
        }
    }
    panic!("still waiting");
}

#[test]
fn nothing_is_sent_before_the_keys() {
    let mut station = joined_as_far_as_the_handshake();
    let ethernet = [&AP[..], &ME, &[8, 0], b"hello"].concat();
    assert!(station.send(&ethernet).is_none());
    assert_eq!(station.receive(&eapol(&first_message(1)), 3).len(), 1);
    assert!(station.send(&ethernet).is_none());
}

#[test]
fn only_wpa2_with_aes_is_joined() {
    let suite = |kind| [0, 0x0F, 0xAC, kind];
    let rsn = |group: u8, pair: &[u8], access: &[u8], capabilities: u16| {
        let list = |kinds: &[u8]| [&(kinds.len() as u16).to_le_bytes()[..], &kinds.iter().flat_map(|&kind| suite(kind)).collect::<Vec<_>>()].concat();
        [&[1, 0][..], &suite(group), &list(pair), &list(access), &capabilities.to_le_bytes()].concat()
    };
    let security = |rsn: Option<Vec<u8>>, is_private: bool| {
        let mut beacon = [&[0x80, 0, 0, 0][..], &frame::BROADCAST, &AP, &AP, &[0; 12], &[1 | (is_private as u8) << 4, 0], &[0, 4], b"home"].concat();
        if let Some(rsn) = rsn {
            frame::push_element(&mut beacon, frame::ELEMENT_RSN, &rsn);
        }
        let mut scanner = Scanner::new();
        scanner.receive(&beacon, -50, 1);
        scanner.networks().remove(0).security
    };
    let joined = rsn(4, &[4], &[2], 0);
    assert_eq!(security(Some(joined.clone()), true), Security::Wpa2(joined));
    assert!(matches!(security(Some(rsn(4, &[2, 4], &[8, 2], 0x80)), true), Security::Wpa2(_)), "mixed with WPA3");
    for refused in [rsn(2, &[4], &[2], 0), rsn(4, &[2], &[2], 0), rsn(4, &[4], &[8], 0), rsn(4, &[4], &[1], 0), rsn(4, &[4], &[2], 0x40), vec![], vec![1, 0, 0, 0x0F, 0xAC]] {
        assert_eq!(security(Some(refused.clone()), true), Security::Unsupported, "{refused:02x?}");
    }
    assert_eq!(security(None, false), Security::Open);
    assert_eq!(security(None, true), Security::Unsupported, "WEP");
}
