//! `O_CREAT | O_EXCL`: a new file, or none. A link that somebody has put there first is somebody.

use crate::fs::exofs::syscall::object_fd::open_flags;

use super::super::{FsBridgeError, fs_close, fs_mkdir, fs_open, fs_stat, fs_symlink, LinuxStat};
use super::support::init_bridge;

const PID: u32 = 61;
const NEW: u32 = open_flags::O_RDWR | open_flags::O_CREAT | open_flags::O_EXCL;

#[test]
fn a_new_file_is_not_made_through_a_link() {
    init_bridge();
    fs_mkdir(b"/t", 0o777, PID).unwrap();
    fs_symlink(b"/t/planted", b"/t/lock", PID).unwrap();
    assert_eq!(fs_open(b"/t/lock", NEW, 0o600, PID), Err(FsBridgeError::Exists));
    let mut stat = LinuxStat::default();
    assert_eq!(fs_stat(b"/t/planted", &mut stat as *mut _ as u64, PID), Err(FsBridgeError::NotFound));
    // Without `O_EXCL`, the link is followed as ever.
    let flags = open_flags::O_RDWR | open_flags::O_CREAT;
    let fd = fs_open(b"/t/lock", flags, 0o600, PID).unwrap() as u32;
    fs_close(fd, PID).unwrap();
    assert_eq!(fs_open(b"/t/lock", NEW, 0o600, PID), Err(FsBridgeError::Exists));
    assert_eq!(fs_open(b"/t/planted", NEW, 0o600, PID), Err(FsBridgeError::Exists));
    assert_eq!(fs_open(b"/t", open_flags::O_CREAT | open_flags::O_EXCL, 0o600, PID), Err(FsBridgeError::Exists));
    assert_eq!(fs_open(b"/dev/null", NEW, 0o600, PID), Err(FsBridgeError::Exists));
}
