//! Joins a network whose air is a UDP port of this machine: for `scripts/wifi/run_wifi_check.py`.
//!
//! `on_a_socket PORT SSID PASSWORD`. First byte of each packet: `R` radio frame (both ways), `S`
//! Ethernet frame to send, `V` Ethernet frame received, `T` text about what happens.

use std::io::Read;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use exo_wifi::{Event, Pmk, Scanner, Station};

const ME: [u8; 6] = [2, 0, 0, 0, 0, 2];

fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    let [_, port, ssid, password] = &arguments[..] else { panic!("PORT SSID PASSWORD") };
    let air = UdpSocket::bind("127.0.0.1:0").unwrap();
    air.connect(("127.0.0.1", port.parse().unwrap())).unwrap();
    air.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    let tell = |kind: u8, bytes: &[u8]| {
        air.send(&[&[kind], bytes].concat()).unwrap();
    };
    let began = Instant::now();
    let now = || began.elapsed().as_millis() as u64;
    let mut packet = [0; 4096];

    let mut scanner = Scanner::new();
    tell(b'R', &exo_wifi::frame::probe_request(ME, 0));
    while now() < 400 {
        if let Ok(size @ 1..) = air.recv(&mut packet) {
            scanner.receive(&packet[1..size], -40, 6);
        }
    }
    let Some(network) = scanner.best(ssid.as_bytes()) else {
        return tell(b'T', format!("no network: {:?}", scanner.networks()).as_bytes());
    };
    let pmk = Pmk::from_password(password, ssid.as_bytes()).unwrap();
    let mut nonce = [0; 32];
    std::fs::File::open("/dev/urandom").unwrap().read_exact(&mut nonce).unwrap();
    let (mut station, mut events) = Station::join(network, pmk, ME, nonce, now()).unwrap();
    loop {
        for event in events.drain(..) {
            match event {
                Event::Send(frame) => tell(b'R', &frame),
                Event::Received(frame) => tell(b'V', &frame),
                Event::Connected => tell(b'T', b"connected"),
                Event::Lost(why) => return tell(b'T', format!("lost: {why:?}").as_bytes()),
            }
        }
        events = match air.recv(&mut packet) {
            Ok(size @ 1..) if packet[0] == b'R' => station.receive(&packet[1..size], now()),
            Ok(size @ 1..) if packet[0] == b'S' => station.send(&packet[1..size]).map(Event::Send).into_iter().collect(),
            _ => Vec::new(),
        };
        events.extend(station.tick(now()));
    }
}
