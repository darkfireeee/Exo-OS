//! Letters and visitors of local sockets: nothing stays for a socket that is gone.

use super::super::{
    FsBridgeError, LinuxIovec, fs_close, fs_eventfd2, fs_read, fs_socketpair, fs_unix_accept, fs_unix_bind,
    fs_unix_connect, fs_unix_listen, fs_unix_getsockopt, fs_unix_recvfrom, fs_unix_recvmsg, fs_unix_setsockopt, fs_unix_sendmsg, fs_unix_sendto, fs_unix_socket,
};
use super::support::init_bridge;

const STREAM: i32 = 1;
const LETTERS: i32 = 2;
const NONBLOCK: i32 = 0o4000;
const DONTWAIT: u32 = 0x40;
const QUIET: u32 = 0x4000;
const TRUNCATED: i32 = 0x20;
const DESCRIPTORS_CUT: i32 = 0x08;

#[repr(C)]
#[derive(Default)]
struct Header {
    name: u64,
    name_length: u32,
    pad: u32,
    parts: u64,
    count: u64,
    control: u64,
    control_length: u64,
    flags: i32,
    pad_too: u32,
}

fn address(of: &str) -> ([u8; 110], u64) {
    let mut address = [0u8; 110];
    address[0] = 1;
    address[3..3 + of.len()].copy_from_slice(of.as_bytes());
    (address, 3 + of.len() as u64)
}

fn socket(kind: i32, pid: u32) -> u32 {
    fs_unix_socket(1, kind, 0, pid).expect("socket") as u32
}

fn bound(kind: i32, to: &str, pid: u32) -> u32 {
    let (address, length) = address(to);
    let socket = socket(kind, pid);
    fs_unix_bind(socket, address.as_ptr() as u64, length, pid).expect("bind");
    socket
}

fn connect(socket: u32, to: &str, pid: u32) {
    let (address, length) = address(to);
    fs_unix_connect(socket, address.as_ptr() as u64, length, pid).expect("connect");
}

fn write(socket: u32, bytes: &[u8], pid: u32) -> Result<i64, FsBridgeError> {
    fs_unix_sendto(socket, bytes.as_ptr() as u64, bytes.len(), DONTWAIT | QUIET, 0, 0, pid)
}

#[test]
fn a_letter_for_a_socket_that_has_closed_is_refused() {
    init_bridge();
    let to = bound(LETTERS, "letters-dead", 120);
    let from = socket(LETTERS, 120);
    connect(from, "letters-dead", 120);
    assert_eq!(write(from, b"one", 120), Ok(3));
    fs_close(to, 120).unwrap();
    assert_eq!(write(from, b"two", 120), Err(FsBridgeError::ConnRefused));
    fs_close(from, 120).unwrap();
}

#[test]
fn a_visitor_who_is_not_let_in_is_told() {
    init_bridge();
    let host = bound(STREAM, "letters-host", 122);
    fs_unix_listen(host, 8, 122).unwrap();
    let visitor = socket(STREAM | NONBLOCK, 122);
    connect(visitor, "letters-host", 122);
    let mut room = [0u8; 110];
    // The size of the address is somewhere that a program may not name.
    let nowhere = u64::MAX - 4095;
    assert_eq!(fs_unix_accept(host, room.as_mut_ptr() as u64, nowhere, 122), Err(FsBridgeError::Fault));
    let mut byte = 0u8;
    assert_eq!(fs_read(visitor, &raw mut byte as u64, 1, 122), Ok(0));
    fs_close(visitor, 122).unwrap();
    fs_close(host, 122).unwrap();
}

fn send_message(socket: u32, text: &[u8], descriptor: Option<i32>, name: Option<&([u8; 110], u64)>, pid: u32) -> Result<i64, FsBridgeError> {
    let part = LinuxIovec { iov_base: text.as_ptr() as u64, iov_len: text.len() as u64 };
    let mut control = [0u8; 24];
    let mut header = Header { parts: &raw const part as u64, count: 1, ..Header::default() };
    if let Some(descriptor) = descriptor {
        control[0..8].copy_from_slice(&20u64.to_ne_bytes());
        control[8..12].copy_from_slice(&1i32.to_ne_bytes());
        control[12..16].copy_from_slice(&1i32.to_ne_bytes());
        control[16..20].copy_from_slice(&descriptor.to_ne_bytes());
        (header.control, header.control_length) = (control.as_ptr() as u64, 24);
    }
    if let Some((address, length)) = name {
        (header.name, header.name_length) = (address.as_ptr() as u64, *length as u32);
    }
    fs_unix_sendmsg(socket, &raw const header as u64, DONTWAIT | QUIET, pid)
}

/// What `recvmsg` gives: size, text, flags, the descriptor if one came, and the size of the name of the sender.
fn receive_message(socket: u32, room: usize, control_room: u64, pid: u32) -> (i64, Vec<u8>, i32, Option<i32>, u32) {
    let mut text = vec![0u8; room];
    let (mut name, mut control) = ([0u8; 110], [0u8; 24]);
    let part = LinuxIovec { iov_base: text.as_mut_ptr() as u64, iov_len: room as u64 };
    let mut header = Header {
        name: name.as_mut_ptr() as u64,
        name_length: 110,
        parts: &raw const part as u64,
        count: 1,
        control: control.as_mut_ptr() as u64,
        control_length: control_room,
        ..Header::default()
    };
    let got = fs_unix_recvmsg(socket, &raw mut header as u64, DONTWAIT, pid).unwrap_or_else(|error| i64::from(error.to_errno()));
    text.truncate(usize::try_from(got).unwrap_or(0).min(room));
    let descriptor = (header.control_length >= 20).then(|| i32::from_ne_bytes(control[16..20].try_into().unwrap()));
    (got, text, header.flags, descriptor, header.name_length)
}

#[test]
fn a_letter_arrives_whatever_the_calls() {
    init_bridge();
    let mut ends = [0i32; 2];
    fs_socketpair(1, LETTERS | NONBLOCK, 0, ends.as_mut_ptr() as u64, 123).unwrap();
    let [from, to] = ends.map(|end| end as u32);
    assert_eq!(send_message(from, b"first", None, None, 123), Ok(5));
    assert_eq!(write(from, b"the second", 123), Ok(10));
    let mut room = [0u8; 16];
    assert_eq!(fs_read(to, room.as_mut_ptr() as u64, 16, 123), Ok(5));
    assert_eq!(&room[..5], b"first");
    let (got, text, flags, _, _) = receive_message(to, 64, 0, 123);
    assert_eq!((got, text.as_slice(), flags), (10, &b"the second"[..], 0));
    // Two letters are not one.
    assert_eq!(write(from, b"abc", 123), Ok(3));
    assert_eq!(write(from, b"defgh", 123), Ok(5));
    let (got, _, flags, _, _) = receive_message(to, 2, 0, 123);
    assert_eq!((got, flags), (2, TRUNCATED));
    assert_eq!(receive_message(to, 64, 0, 123).0, 5);
    assert_eq!(receive_message(to, 64, 0, 123).0, -11);
    fs_close(from, 123).unwrap();
    fs_close(to, 123).unwrap();
}

#[test]
fn a_letter_carries_its_name_and_its_descriptors() {
    init_bridge();
    let to = bound(LETTERS | NONBLOCK, "letters-to", 124);
    let from = bound(LETTERS, "letters-from", 124);
    let event = fs_eventfd2(7, 0, 124).unwrap() as i32;
    let name = address("letters-to");
    assert_eq!(send_message(from, b"take", Some(event), Some(&name), 124), Ok(4));
    assert_eq!(send_message(from, b"lost", Some(event), Some(&name), 124), Ok(4));
    let (got, _, flags, descriptor, name_length) = receive_message(to, 16, 24, 124);
    assert_eq!((got, flags, name_length), (4, 0, 3 + "letters-from".len() as u32));
    let descriptor = descriptor.expect("a descriptor") as u32;
    let mut value = 0u64;
    assert_eq!(fs_read(descriptor, &raw mut value as u64, 8, 124), Ok(8));
    assert_eq!(value, 7);
    // No room for it: it is closed, and the program knows.
    let (got, _, flags, none, _) = receive_message(to, 16, 0, 124);
    assert_eq!((got, flags, none), (4, DESCRIPTORS_CUT, None));
    let mut source = [0u8; 110];
    let mut source_length = 110u32;
    assert_eq!(write_to(from, b"again", &name, 124), Ok(5));
    let mut room = [0u8; 16];
    let got = fs_unix_recvfrom(to, room.as_mut_ptr() as u64, 16, 0, source.as_mut_ptr() as u64, &raw mut source_length as u64, 124);
    assert_eq!(got, Ok(5));
    for end in [descriptor, event as u32, from, to] {
        fs_close(end, 124).unwrap();
    }
}

fn write_to(socket: u32, bytes: &[u8], (address, length): &([u8; 110], u64), pid: u32) -> Result<i64, FsBridgeError> {
    fs_unix_sendto(socket, bytes.as_ptr() as u64, bytes.len(), DONTWAIT | QUIET, address.as_ptr() as u64, *length, pid)
}

#[test]
fn one_user_does_not_fill_the_kernel_with_letters() {
    init_bridge();
    let letter = vec![7u8; 60_000];
    let mut kept = 0usize;
    for i in 0..40 {
        let place = format!("letters-heap-{i}");
        let to = bound(LETTERS, &place, 125);
        let from = socket(LETTERS, 125);
        connect(from, &place, 125);
        while write(from, &letter, 125) == Ok(60_000) {
            kept += 60_000;
        }
        let _ = to;
    }
    assert!(kept <= 64 << 20, "{kept} bytes wait");
    // A small message still finds its way through an empty channel.
    let mut ends = [0i32; 2];
    fs_socketpair(1, STREAM, 0, ends.as_mut_ptr() as u64, 125).unwrap();
    assert_eq!(write(ends[0] as u32, b"hello", 125), Ok(5));
}

#[test]
fn a_letter_too_long_for_any_box_is_refused_before_it_is_copied() {
    init_bridge();
    let to = bound(LETTERS, "letters-long", 126);
    let from = socket(LETTERS, 126);
    connect(from, "letters-long", 126);
    let byte = 0u8;
    let got = fs_unix_sendto(from, &raw const byte as u64, 1 << 40, DONTWAIT | QUIET, 0, 0, 126);
    assert_eq!(got, Err(FsBridgeError::MsgSize));
    fs_close(to, 126).unwrap();
}

#[test]
fn an_option_that_is_accepted_holds() {
    init_bridge();
    const SOCKET_LEVEL: i32 = 1;
    let (passcred, sndbuf, rcvtimeo) = (16, 7, 20);
    let mut ends = [0i32; 2];
    fs_socketpair(1, STREAM | NONBLOCK, 0, ends.as_mut_ptr() as u64, 127).unwrap();
    let [from, to] = ends.map(|end| end as u32);
    let set = |name: i32, value: &[u64; 2], size: u32| fs_unix_setsockopt(from, SOCKET_LEVEL, name, value.as_ptr() as u64, size, 127);
    // Nothing sends the credentials with the bytes: saying yes would be a lie.
    assert_eq!(set(passcred, &[1, 0], 4), Err(FsBridgeError::NoProtoOpt));
    // A time that is no time.
    assert_eq!(set(rcvtimeo, &[0, 2_000_000], 16), Err(FsBridgeError::Invalid));
    assert_eq!(set(rcvtimeo, &[3, 500], 16), Ok(0));
    let (mut time, mut size) = ([0u64; 2], 16u32);
    assert_eq!(fs_unix_getsockopt(from, SOCKET_LEVEL, rcvtimeo, time.as_mut_ptr() as u64, &raw mut size as u64, 127), Ok(0));
    assert_eq!(time, [3, 500]);
    assert_eq!(set(sndbuf, &[8192, 0], 4), Ok(0));
    let bytes = [1u8; 4096];
    let sent: i64 = core::iter::from_fn(|| write(from, &bytes, 127).ok()).take(64).sum();
    assert_eq!(sent, 8192);
    fs_close(from, 127).unwrap();
    fs_close(to, 127).unwrap();
}

/// As on Linux: only a stream that nobody reads any more sends `SIGPIPE`. A letter is refused, and that is all.
#[test]
fn a_refused_letter_is_no_broken_pipe() {
    init_bridge();
    let to = bound(LETTERS, "letters-quiet", 128);
    let from = socket(LETTERS, 128);
    connect(from, "letters-quiet", 128);
    fs_close(to, 128).unwrap();
    let got = fs_unix_sendto(from, b"x".as_ptr() as u64, 1, DONTWAIT, 0, 0, 128);
    assert_eq!(got, Err(FsBridgeError::ConnRefused));
}
