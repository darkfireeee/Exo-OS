//! Lines that several programs add to one file: none is lost, none is cut.

use crate::fs::exofs::syscall::object_fd::open_flags;

use super::super::{fs_close, fs_open, fs_pread64, fs_write, fs_writev};
use super::support::init_bridge;

const WRITERS: usize = 4;
const LINES: usize = 400;
const LINE: usize = 8;

#[test]
fn what_is_added_at_the_end_by_many_stays_whole() {
    init_bridge();
    let flags = open_flags::O_WRONLY | open_flags::O_CREAT | open_flags::O_APPEND;
    let writers: std::vec::Vec<_> = (0..WRITERS)
        .map(|who| {
            let pid = 80 + who as u32;
            let fd = fs_open(b"/log", flags, 0o666, pid).unwrap() as u32;
            std::thread::spawn(move || {
                let line = [b'a' + who as u8; LINE];
                // Half of them by two pieces at once.
                let halves = [[line.as_ptr() as u64, 3], [line[3..].as_ptr() as u64, LINE as u64 - 3]];
                for i in 0..LINES {
                    let done = if i % 2 == 0 {
                        fs_write(fd, line.as_ptr() as u64, LINE, pid)
                    } else {
                        fs_writev(fd, halves.as_ptr() as u64, 2, pid)
                    };
                    assert_eq!(done, Ok(LINE as i64));
                }
                fs_close(fd, pid).unwrap();
            })
        })
        .collect();
    writers.into_iter().for_each(|writer| writer.join().unwrap());
    let fd = fs_open(b"/log", open_flags::O_RDONLY, 0, 80).unwrap() as u32;
    let mut all = std::vec![0u8; WRITERS * LINES * LINE + 1];
    let got = fs_pread64(fd, all.as_mut_ptr() as u64, all.len(), 0, 80).unwrap() as usize;
    assert_eq!(got, WRITERS * LINES * LINE, "lines are missing");
    assert!(all[..got].chunks(LINE).all(|line| line.iter().all(|&byte| byte == line[0])), "lines are cut");
}

/// What a program says of its pieces does not decide how much the kernel takes: one call moves `IO_BUF_MAX` bytes
/// at most, and says how many.
#[test]
fn the_pieces_of_one_call_are_bounded_in_all() {
    use super::super::vectored_io;
    use crate::syscall::validation::IO_BUF_MAX;

    for pieces in [[1u64 << 30, 0], [200 << 20, 200 << 20], [IO_BUF_MAX as u64, 1]] {
        let list = [[0x1000u64, pieces[0]], [0x1000, pieces[1]]];
        let mut asked = 0;
        let done = vectored_io(list.as_ptr() as u64, 2, |_, len| {
            asked += len;
            Ok(len as i64)
        });
        assert!(asked <= IO_BUF_MAX, "{pieces:?}: {asked} bytes are asked for");
        assert_eq!(done, Ok(asked as i64));
    }
}
