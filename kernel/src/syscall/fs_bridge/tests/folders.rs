//! Folders, links, and the folder where a program works.

use crate::fs::exofs::syscall::object_fd::open_flags;

use super::super::{
    FIONBIO, F_GETFL, F_SETFL, FsBridgeError, LinuxPollFd, LinuxStat, O_CLOEXEC, O_NONBLOCK, POLLIN,
    SEEK_SET, STAT_MODE_DIR, STAT_MODE_FILE, STAT_MODE_MASK, STAT_MODE_SYMLINK, current_cwd_for_pid,
    fs_chdir, fs_close, fs_fcntl, fs_getdents64, fs_inotify_init1, fs_ioctl, fs_link, fs_lseek,
    fs_lstat, fs_mkdir, fs_open, fs_openat, fs_poll, fs_read, fs_readlink, fs_rename, fs_rmdir,
    fs_stat, fs_symlink, fs_unlink, fs_write,
};
use super::support::{init_bridge, parse_dirent_names, write_u32_hex};

#[test]
fn a_directory_keeps_its_path_after_thousands_of_others() {
    init_bridge();
    fs_mkdir(b"/many", 0o755, 17).unwrap();
    fs_mkdir(b"/many/first", 0o755, 17).unwrap();
    let first = fs_open(b"/many/first", open_flags::O_RDONLY, 0, 17).unwrap() as i32;
    for i in 0..2500 {
        let path = alloc::format!("/many/{i}");
        fs_mkdir(path.as_bytes(), 0o755, 17).unwrap();
        let fd = fs_open(path.as_bytes(), open_flags::O_RDONLY, 0, 17).unwrap() as i32;
        if i % 500 == 499 {
            for (directory, name) in [(first, b"/many/first/x".to_vec()), (fd, [path.as_bytes(), b"/x"].concat())] {
                let file = fs_openat(directory, b"x", open_flags::O_RDWR | open_flags::O_CREAT, 0o644, 17);
                fs_close(file.unwrap_or_else(|error| panic!("{i}: {error:?}")) as u32, 17).unwrap();
                fs_close(fs_open(&name, open_flags::O_RDONLY, 0, 17).unwrap() as u32, 17).unwrap();
            }
        }
        fs_close(fd as u32, 17).unwrap();
    }
    fs_close(first as u32, 17).unwrap();
}

#[test]
fn a_working_directory_lives_and_dies_with_its_process() {
    use crate::process::core::pcb::{Credentials, ProcessControlBlock};
    use crate::process::core::pid::Pid;
    use crate::process::core::registry::PROCESS_REGISTRY;
    init_bridge();
    // SAFETY: does nothing if it is there already.
    unsafe { PROCESS_REGISTRY.init(4096) };
    let start = |pid: u32| {
        let _ = PROCESS_REGISTRY.remove(Pid(pid));
        let thread = crate::scheduler::core::task::ThreadId(pid.into());
        PROCESS_REGISTRY.insert(ProcessControlBlock::new(Pid(pid), Pid::INIT, Pid(pid), thread, Credentials::ROOT, 32, 0, 0)).unwrap();
    };
    fs_mkdir(b"/work", 0o755, 17).unwrap();
    fs_mkdir(b"/work/here", 0o755, 17).unwrap();
    // One after the other, more of them than the kernel had places for, then a number that comes back.
    for pid in (1100..1700).chain([1100]) {
        start(pid);
        assert_eq!(current_cwd_for_pid(pid), b"/");
        assert_eq!(fs_chdir(b"/work/here", pid), Ok(0));
        assert_eq!(current_cwd_for_pid(pid), b"/work/here");
    }
    fs_rename(b"/work", b"/moved", 17).unwrap();
    assert_eq!(current_cwd_for_pid(1100), b"/moved/here");
    for pid in 1100..1700 {
        PROCESS_REGISTRY.remove(Pid(pid)).unwrap();
    }
    assert!(fs_chdir(b"/moved", 1100).is_err());
}

#[test]
fn test_fs_mkdir_rmdir_unlink_roundtrip() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/srv", 0o755, 29).unwrap(), 0);
    let dir_path = b"/srv/exo";
    assert_eq!(fs_mkdir(dir_path, 0, 29).unwrap(), 0);
    assert_eq!(fs_unlink(dir_path, 29).unwrap_err(), FsBridgeError::IsDir);
    assert_eq!(fs_rmdir(dir_path, 29).unwrap(), 0);
    let mut dir_stat = LinuxStat::default();
    assert_eq!(
        fs_stat(dir_path, &mut dir_stat as *mut _ as u64, 29).unwrap_err(),
        FsBridgeError::NotFound
    );

    let file_path = b"/srv/exo.log";
    let fd =
        fs_open(file_path, open_flags::O_CREAT | open_flags::O_RDWR, 0, 29).unwrap() as u32;
    assert_eq!(fs_close(fd, 29).unwrap(), 0);
    assert_eq!(fs_unlink(file_path, 29).unwrap(), 0);
    let mut file_stat = LinuxStat::default();
    assert_eq!(
        fs_stat(file_path, &mut file_stat as *mut _ as u64, 29).unwrap_err(),
        FsBridgeError::NotFound
    );
}

#[test]
fn test_fs_directory_lifecycle_stress() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/dirs", 0o755, 42).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/files", 0o755, 42).unwrap(), 0);

    for idx in 0..256u32 {
        let mut dir_path = [0u8; 40];
        let dir_prefix = b"/dirs/";
        dir_path[..dir_prefix.len()].copy_from_slice(dir_prefix);
        let dir_len = dir_prefix.len() + write_u32_hex(&mut dir_path[dir_prefix.len()..], idx);

        assert_eq!(fs_mkdir(&dir_path[..dir_len], 0, 42).unwrap(), 0);
        let mut dir_stat = LinuxStat::default();
        assert_eq!(
            fs_stat(&dir_path[..dir_len], &mut dir_stat as *mut _ as u64, 42).unwrap(),
            0
        );
        assert_eq!(
            dir_stat.st_mode & STAT_MODE_MASK,
            STAT_MODE_DIR & STAT_MODE_MASK
        );
        assert_eq!(fs_rmdir(&dir_path[..dir_len], 42).unwrap(), 0);

        let mut file_path = [0u8; 48];
        let file_prefix = b"/files/";
        file_path[..file_prefix.len()].copy_from_slice(file_prefix);
        let file_len =
            file_prefix.len() + write_u32_hex(&mut file_path[file_prefix.len()..], idx);
        let fd = fs_open(
            &file_path[..file_len],
            open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
            0,
            42,
        )
        .unwrap() as u32;
        assert_eq!(fs_close(fd, 42).unwrap(), 0);
        assert_eq!(fs_unlink(&file_path[..file_len], 42).unwrap(), 0);
    }
}

#[test]
fn test_fs_getdents64_reports_created_children() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/etc", 0, 51).unwrap(), 0);
    let file_fd = fs_open(
        b"/etc/hosts",
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        51,
    )
    .unwrap() as u32;
    assert_eq!(fs_close(file_fd, 51).unwrap(), 0);

    let dir_fd = fs_open(b"/etc", open_flags::O_RDONLY, 0, 51).unwrap() as u32;
    let mut out = [0u8; 256];
    let n = fs_getdents64(dir_fd, out.as_mut_ptr() as u64, out.len(), 51).unwrap() as usize;
    let names = parse_dirent_names(&out[..n]);
    assert!(names.iter().any(|name| name.as_slice() == b"hosts"));
    assert_eq!(fs_close(dir_fd, 51).unwrap(), 0);
}

#[test]
fn test_fs_shell_minimal_command_graph() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/auto/chain", 0, 91).unwrap_err(), FsBridgeError::NotFound);
    assert_eq!(fs_mkdir(b"/", 0, 91).unwrap_err(), FsBridgeError::Exists);
    assert_eq!(fs_mkdir(b"/auto", 0, 91).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/auto/chain", 0, 91).unwrap(), 0);
    assert_eq!(fs_rmdir(b"/auto/chain", 91).unwrap(), 0);
    assert_eq!(fs_rmdir(b"/auto", 91).unwrap(), 0);

    assert_eq!(fs_mkdir(b"/tmp", 0, 91).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/tmp/t", 0, 91).unwrap(), 0);

    let fd = fs_open(
        b"/tmp/t/a",
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        91,
    )
    .unwrap() as u32;
    let payload = *b"hello-terminal";
    assert_eq!(
        fs_write(fd, payload.as_ptr() as u64, payload.len(), 91).unwrap(),
        payload.len() as i64
    );
    assert_eq!(fs_lseek(fd, 0, SEEK_SET, 91).unwrap(), 0);
    let mut out = [0u8; 32];
    let n = fs_read(fd, out.as_mut_ptr() as u64, out.len(), 91).unwrap() as usize;
    assert_eq!(&out[..n], &payload);
    assert_eq!(fs_close(fd, 91).unwrap(), 0);

    let dir_fd = fs_open(b"/tmp/t", open_flags::O_RDONLY, 0, 91).unwrap() as u32;
    let mut dirents = [0u8; 256];
    let n =
        fs_getdents64(dir_fd, dirents.as_mut_ptr() as u64, dirents.len(), 91).unwrap() as usize;
    let names = parse_dirent_names(&dirents[..n]);
    assert!(names.iter().any(|name| name.as_slice() == b"a"));
    assert_eq!(fs_close(dir_fd, 91).unwrap(), 0);

    let copy_fd = fs_open(
        b"/tmp/t/copy",
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        91,
    )
    .unwrap() as u32;
    assert_eq!(
        fs_write(copy_fd, payload.as_ptr() as u64, payload.len(), 91).unwrap(),
        payload.len() as i64
    );
    assert_eq!(fs_close(copy_fd, 91).unwrap(), 0);
    assert_eq!(fs_rename(b"/tmp/t/copy", b"/tmp/t/moved", 91).unwrap(), 0);

    let moved_fd = fs_open(b"/tmp/t/moved", open_flags::O_RDONLY, 0, 91).unwrap() as u32;
    let mut moved = [0u8; 32];
    let n = fs_read(moved_fd, moved.as_mut_ptr() as u64, moved.len(), 91).unwrap() as usize;
    assert_eq!(&moved[..n], &payload);
    assert_eq!(fs_close(moved_fd, 91).unwrap(), 0);

    assert_eq!(fs_unlink(b"/tmp/t/a", 91).unwrap(), 0);
    assert_eq!(fs_unlink(b"/tmp/t/moved", 91).unwrap(), 0);
    assert_eq!(fs_rmdir(b"/tmp/t", 91).unwrap(), 0);
    assert_eq!(fs_rmdir(b"/tmp", 91).unwrap(), 0);
}

#[test]
fn test_fs_getdents64_stress_tracks_many_children() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/stressdir", 0, 52).unwrap(), 0);
    for idx in 0..64u32 {
        let mut path = [0u8; 32];
        let prefix = b"/stressdir/f";
        path[..prefix.len()].copy_from_slice(prefix);
        let len = prefix.len() + write_u32_hex(&mut path[prefix.len()..], idx);
        let fd = fs_open(
            &path[..len],
            open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
            0,
            52,
        )
        .unwrap() as u32;
        assert_eq!(fs_close(fd, 52).unwrap(), 0);
    }

    let dir_fd = fs_open(b"/stressdir", open_flags::O_RDONLY, 0, 52).unwrap() as u32;
    let mut out = [0u8; 4096];
    let n = fs_getdents64(dir_fd, out.as_mut_ptr() as u64, out.len(), 52).unwrap() as usize;
    let names = parse_dirent_names(&out[..n]);
    assert_eq!(names.len(), 64);
    assert!(names.iter().any(|name| name.as_slice() == b"f0"));
    assert!(names.iter().any(|name| name.as_slice() == b"f3f"));
    assert_eq!(fs_close(dir_fd, 52).unwrap(), 0);
}

#[test]
fn test_fs_symlink_roundtrip_and_following() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/opt", 0, 61).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/opt/bin", 0, 61).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/usr", 0, 61).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/usr/bin", 0, 61).unwrap(), 0);

    let payload = *b"exo-shell";
    let target_path = b"/opt/bin/exo";
    let fd = fs_open(
        target_path,
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        61,
    )
    .unwrap() as u32;
    assert_eq!(
        fs_write(fd, payload.as_ptr() as u64, payload.len(), 61).unwrap(),
        payload.len() as i64
    );
    assert_eq!(fs_close(fd, 61).unwrap(), 0);

    let target = b"../../opt/bin/exo";
    assert_eq!(fs_symlink(target, b"/usr/bin/exo", 61).unwrap(), 0);

    let mut readlink_out = [0u8; 32];
    let readlink_len = fs_readlink(
        b"/usr/bin/exo",
        readlink_out.as_mut_ptr() as u64,
        readlink_out.len(),
        61,
    )
    .unwrap() as usize;
    assert_eq!(&readlink_out[..readlink_len], target);

    let fd = fs_open(b"/usr/bin/exo", open_flags::O_RDONLY, 0, 61).unwrap() as u32;
    let mut out = [0u8; 16];
    let n = fs_read(fd, out.as_mut_ptr() as u64, out.len(), 61).unwrap() as usize;
    assert_eq!(&out[..n], &payload);
    assert_eq!(fs_close(fd, 61).unwrap(), 0);

    let mut lstat_buf = LinuxStat::default();
    let mut stat_buf = LinuxStat::default();
    assert_eq!(
        fs_lstat(b"/usr/bin/exo", &mut lstat_buf as *mut _ as u64, 61).unwrap(),
        0
    );
    assert_eq!(
        fs_stat(b"/usr/bin/exo", &mut stat_buf as *mut _ as u64, 61).unwrap(),
        0
    );
    assert_eq!(
        lstat_buf.st_mode & STAT_MODE_MASK,
        STAT_MODE_SYMLINK & STAT_MODE_MASK
    );
    assert_eq!(
        stat_buf.st_mode & STAT_MODE_MASK,
        STAT_MODE_FILE & STAT_MODE_MASK
    );
}

#[test]
fn test_fs_symlink_stress_many_relative_links() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/targets", 0, 62).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/links", 0, 62).unwrap(), 0);

    for idx in 0..96u32 {
        let mut target_path = [0u8; 32];
        let target_prefix = b"/targets/t";
        target_path[..target_prefix.len()].copy_from_slice(target_prefix);
        let target_len =
            target_prefix.len() + write_u32_hex(&mut target_path[target_prefix.len()..], idx);

        let fd = fs_open(
            &target_path[..target_len],
            open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
            0,
            62,
        )
        .unwrap() as u32;
        let payload = [idx as u8; 4];
        assert_eq!(
            fs_write(fd, payload.as_ptr() as u64, payload.len(), 62).unwrap(),
            payload.len() as i64
        );
        assert_eq!(fs_close(fd, 62).unwrap(), 0);

        let mut link_path = [0u8; 32];
        let link_prefix = b"/links/l";
        link_path[..link_prefix.len()].copy_from_slice(link_prefix);
        let link_len =
            link_prefix.len() + write_u32_hex(&mut link_path[link_prefix.len()..], idx);

        let mut target_rel = [0u8; 24];
        let rel_prefix = b"../targets/t";
        target_rel[..rel_prefix.len()].copy_from_slice(rel_prefix);
        let rel_len =
            rel_prefix.len() + write_u32_hex(&mut target_rel[rel_prefix.len()..], idx);

        assert_eq!(
            fs_symlink(&target_rel[..rel_len], &link_path[..link_len], 62).unwrap(),
            0
        );

        let fd = fs_open(&link_path[..link_len], open_flags::O_RDONLY, 0, 62).unwrap() as u32;
        let mut out = [0u8; 4];
        assert_eq!(
            fs_read(fd, out.as_mut_ptr() as u64, out.len(), 62).unwrap(),
            out.len() as i64
        );
        assert_eq!(out, [idx as u8; 4]);
        assert_eq!(fs_close(fd, 62).unwrap(), 0);
    }
}

#[test]
fn test_fs_link_and_inotify_compat_descriptors() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/links", 0o755, 83).unwrap(), 0);

    let fd = fs_open(
        b"/links/source.txt",
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        83,
    )
    .unwrap() as u32;
    let payload = *b"hard-link";
    assert_eq!(
        fs_write(fd, payload.as_ptr() as u64, payload.len(), 83).unwrap(),
        payload.len() as i64
    );
    assert_eq!(fs_close(fd, 83).unwrap(), 0);

    assert_eq!(
        fs_link(b"/links/source.txt", b"/links/alias.txt", 83).unwrap(),
        0
    );
    let alias_fd = fs_open(b"/links/alias.txt", open_flags::O_RDONLY, 0, 83).unwrap() as u32;
    let mut out = [0u8; 16];
    let n = fs_read(alias_fd, out.as_mut_ptr() as u64, out.len(), 83).unwrap() as usize;
    assert_eq!(&out[..n], &payload);
    assert_eq!(fs_close(alias_fd, 83).unwrap(), 0);

    let inotify_fd = fs_inotify_init1(O_NONBLOCK | O_CLOEXEC, 83).unwrap() as u32;
    let mut pollfd = LinuxPollFd {
        fd: inotify_fd as i32,
        events: POLLIN,
        revents: 0,
    };
    assert_eq!(fs_poll(&mut pollfd as *mut _ as u64, 1, 0, 83).unwrap(), 0);
    assert_eq!(fs_close(inotify_fd, 83).unwrap(), 0);
}

#[test]
fn test_fs_phase4_deferred_unlink_recreate_and_fcntl_honesty() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/p4", 0o755, 95).unwrap(), 0);

    // O_CREAT into nonexistent parent must fail with NotFound (no silent mkdir -p)
    assert_eq!(
        fs_open(b"/p4/missing/x", open_flags::O_CREAT | open_flags::O_RDWR, 0o644, 95)
            .unwrap_err(),
        FsBridgeError::NotFound
    );

    // Deferred unlink: keep reading open fd after unlink, and recreate same path without aliasing
    let old_fd = fs_open(b"/p4/data", open_flags::O_CREAT | open_flags::O_RDWR, 0o644, 95)
        .unwrap() as u32;
    assert_eq!(fs_write(old_fd, b"old-data".as_ptr() as u64, 8, 95).unwrap(), 8);
    assert_eq!(fs_unlink(b"/p4/data", 95).unwrap(), 0);
    let mut st = LinuxStat::default();
    assert_eq!(
        fs_stat(b"/p4/data", &mut st as *mut _ as u64, 95).unwrap_err(),
        FsBridgeError::NotFound
    );

    let new_fd = fs_open(b"/p4/data", open_flags::O_CREAT | open_flags::O_RDWR, 0o644, 95)
        .unwrap() as u32;
    assert_eq!(fs_write(new_fd, b"NEW-DATA".as_ptr() as u64, 8, 95).unwrap(), 8);

    assert_eq!(fs_lseek(old_fd, 0, SEEK_SET, 95).unwrap(), 0);
    let mut old_buf = [0u8; 8];
    assert_eq!(fs_read(old_fd, old_buf.as_mut_ptr() as u64, 8, 95).unwrap(), 8);
    assert_eq!(&old_buf, b"old-data");

    assert_eq!(fs_close(old_fd, 95).unwrap(), 0);

    assert_eq!(fs_lseek(new_fd, 0, SEEK_SET, 95).unwrap(), 0);
    let mut new_buf = [0u8; 8];
    assert_eq!(fs_read(new_fd, new_buf.as_mut_ptr() as u64, 8, 95).unwrap(), 8);
    assert_eq!(&new_buf, b"NEW-DATA");

    // F_SETFL must ignore O_ACCMODE bits from F_GETFL and persist O_NONBLOCK
    let cur_fl = fs_fcntl(new_fd, F_GETFL, 0, 95).unwrap() as u64;
    assert_eq!(fs_fcntl(new_fd, F_SETFL, cur_fl | (O_NONBLOCK as u64), 95).unwrap(), 0);
    let after_fl = fs_fcntl(new_fd, F_GETFL, 0, 95).unwrap() as u32;
    assert_ne!(after_fl & O_NONBLOCK, 0);

    // FIONBIO toggles O_NONBLOCK off, and unsupported ioctl returns NotTty (ENOTTY)
    let zero: i32 = 0;
    assert_eq!(fs_ioctl(new_fd, FIONBIO, &zero as *const i32 as u64, 95).unwrap(), 0);
    let cleared_fl = fs_fcntl(new_fd, F_GETFL, 0, 95).unwrap() as u32;
    assert_eq!(cleared_fl & O_NONBLOCK, 0);
    assert_eq!(fs_ioctl(new_fd, 0x5401, 0, 95).unwrap_err(), FsBridgeError::NotTty);

    assert_eq!(fs_close(new_fd, 95).unwrap(), 0);
}
