//! Unit tests of the commands of the administrator.

use argon2::Block;
use exo_init_server::admin::{read_request, Record, Tries, BLOCKS, LONGEST};
use exo_init_server::protocol::{authorize_request, INIT_MSG_ADMIN_RUN, INIT_MSG_ADMIN_SET};
use exo_syscall_abi as syscall;

fn memory() -> Vec<Block> {
    vec![Block::default(); BLOCKS]
}

#[test]
fn only_the_right_password_is_accepted() {
    let mut memory = memory();
    let record = Record::new(b"correct horse", [7; 16], &mut memory).unwrap();
    assert!(record.accepts(b"correct horse", &mut memory));
    for wrong in [&b""[..], b"correct hors", b"correct horse ", b"Correct horse", b"correct horse\0"] {
        assert!(!record.accepts(wrong, &mut memory), "{wrong:?}");
    }
    // Two machines with the same password do not have the same file.
    assert_ne!(record.hash, Record::new(b"correct horse", [8; 16], &mut memory).unwrap().hash);
    assert_eq!(Record::new(b"short", [7; 16], &mut memory), None);
    assert_eq!(Record::new(&[b'a'; LONGEST + 1], [7; 16], &mut memory), None);
}

#[test]
fn a_damaged_file_is_not_a_password() {
    let record = Record { salt: [1; 16], hash: [2; 32] };
    let bytes = record.to_bytes();
    assert_eq!(Record::from_bytes(&bytes), Some(record));
    assert_eq!(Record::from_bytes(&bytes[..55]), None);
    assert_eq!(Record::from_bytes(&[0; 56]), None);
    assert_eq!(Record::from_bytes(&[]), None);
}

/// Someone tries one password after the other, as fast as the answers come.
#[test]
fn guesses_take_longer_and_longer() {
    let mut tries = Tries::new();
    let (mut now, mut done) = (1_000, 0);
    while now < 24 * 3_600_000 {
        match tries.may_try(now) {
            Ok(()) => {
                done += 1;
                tries.note(false, now);
            }
            Err(wait) => now += wait,
        }
    }
    assert!(done < 300, "{done} in a day");
    // The right one counts at once, and forgives the others.
    tries.note(true, now);
    assert_eq!(tries.may_try(now), Ok(()));
    tries.note(false, u64::MAX - 1);
}

#[test]
fn a_request_that_lies_about_its_size_is_refused() {
    let mut payload = [0u8; 192];
    payload[..11].copy_from_slice(b"\x04pass/bin/l");
    payload[11] = b's';
    assert_eq!(read_request(&payload), Some((&b"pass"[..], &b"/bin/ls"[..])));
    payload[0] = 192;
    assert_eq!(read_request(&payload), None);
    payload[0] = 191;
    assert!(read_request(&payload).is_some_and(|(password, command)| password.len() == 191 && command.is_empty()));
    assert_eq!(read_request(&[]), None);
}

#[test]
fn only_the_shell_of_the_console_may_ask() {
    for kind in [INIT_MSG_ADMIN_SET, INIT_MSG_ADMIN_RUN] {
        assert_eq!(authorize_request(70, syscall::SVC_EXOSH, 0, kind), Ok(()));
        for class in (0..=30).filter(|&class| class != syscall::SVC_EXOSH) {
            assert_eq!(authorize_request(70, class, 0, kind), Err(syscall::EPERM), "{class}");
        }
        // Not even it, once it has given up rights.
        assert_eq!(authorize_request(70, syscall::SVC_EXOSH, 1 << 5, kind), Err(syscall::EPERM));
    }
}
