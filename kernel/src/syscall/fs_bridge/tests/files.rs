//! Files: opened, read, written, cut, grown.

use crate::fs::exofs::syscall::object_fd::open_flags;

use super::super::{
    AT_FDCWD, FsBridgeError, LinuxStat, LinuxStatx, O_CLOEXEC, O_NONBLOCK, SEEK_SET, STAT_MODE_DIR,
    STAT_MODE_FILE, STAT_MODE_MASK, SYNC_FILE_RANGE_WRITE, fs_close, fs_copy_file_range,
    fs_fallocate, fs_fstat, fs_ftruncate, fs_getcwd, fs_lseek, fs_mkdir, fs_open, fs_openat,
    fs_read, fs_stat, fs_statx, fs_sync_file_range, fs_truncate, fs_write,
};
use super::support::{init_bridge, write_u32_hex};

#[test]
fn test_fs_bridge_open_write_read_lseek_roundtrip() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/etc", 0o755, 7).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/etc/exo", 0o755, 7).unwrap(), 0);
    let path = b"/etc/exo/kernel.toml";
    let payload = *b"exo-kernel-config";
    let mut read_back = [0u8; 17];

    let fd = fs_open(path, open_flags::O_RDWR | open_flags::O_CREAT, 0, 7).unwrap() as u32;
    assert_eq!(
        fs_write(fd, payload.as_ptr() as u64, payload.len(), 7).unwrap(),
        payload.len() as i64
    );
    assert_eq!(fs_lseek(fd, 0, SEEK_SET, 7).unwrap(), 0);
    assert_eq!(
        fs_read(fd, read_back.as_mut_ptr() as u64, read_back.len(), 7).unwrap(),
        read_back.len() as i64
    );
    assert_eq!(&read_back, &payload);
    assert_eq!(fs_close(fd, 7).unwrap(), 0);
}

#[test]
fn test_touch_then_trunc_write_twice_read() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/tmp", 0o755, 7).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/tmp/t", 0o755, 7).unwrap(), 0);
    let tfd = fs_open(b"/tmp/t/a", open_flags::O_CREAT | open_flags::O_RDWR, 0o644, 7).unwrap() as u32;
    assert_eq!(fs_close(tfd, 7).unwrap(), 0);

    let wfd = fs_open(
        b"/tmp/t/a",
        open_flags::O_CREAT | open_flags::O_WRONLY | open_flags::O_TRUNC,
        0o644,
        7,
    )
    .unwrap() as u32;
    assert_eq!(fs_write(wfd, b"hi".as_ptr() as u64, 2, 7).unwrap(), 2);
    assert_eq!(fs_write(wfd, b"\n".as_ptr() as u64, 1, 7).unwrap(), 1);
    assert_eq!(fs_close(wfd, 7).unwrap(), 0);

    let rfd = fs_open(b"/tmp/t/a", open_flags::O_RDONLY, 0, 7).unwrap() as u32;
    let mut out = [0u8; 16];
    let n = fs_read(rfd, out.as_mut_ptr() as u64, out.len(), 7).unwrap() as usize;
    assert_eq!(&out[..n], b"hi\n");
    assert_eq!(fs_close(rfd, 7).unwrap(), 0);
}

#[test]
fn test_fs_bridge_roundtrip_stress() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/stress", 0o755, 11).unwrap(), 0);

    for idx in 0..512u32 {
        let mut path = [0u8; 32];
        let prefix_len = 8;
        path[..prefix_len].copy_from_slice(b"/stress/");
        let suffix_len = write_u32_hex(&mut path[prefix_len..], idx);

        let write_len = (idx as usize % 48) + 1;
        let mut payload = [0u8; 64];
        for (off, byte) in payload[..write_len].iter_mut().enumerate() {
            *byte = idx.wrapping_add(off as u32) as u8;
        }

        let fd = fs_open(
            &path[..prefix_len + suffix_len],
            open_flags::O_RDWR | open_flags::O_CREAT | open_flags::O_TRUNC,
            0,
            11,
        )
        .unwrap() as u32;
        assert_eq!(
            fs_write(fd, payload.as_ptr() as u64, write_len, 11).unwrap(),
            write_len as i64
        );
        assert_eq!(fs_lseek(fd, 0, SEEK_SET, 11).unwrap(), 0);

        let mut out = [0u8; 64];
        assert_eq!(
            fs_read(fd, out.as_mut_ptr() as u64, write_len, 11).unwrap(),
            write_len as i64
        );
        assert_eq!(&out[..write_len], &payload[..write_len]);
        assert_eq!(fs_close(fd, 11).unwrap(), 0);
    }
}

#[test]
fn test_fs_openat_relative_dirfd_works_and_rejects_bad_or_non_dir_fd() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/dirfd_root", 0o755, 17).unwrap(), 0);
    let dir_fd = fs_open(b"/dirfd_root", open_flags::O_RDONLY, 0, 17).unwrap() as i32;
    let file_fd = fs_openat(
        dir_fd,
        b"child.txt",
        open_flags::O_RDWR | open_flags::O_CREAT,
        0o644,
        17,
    )
    .unwrap() as u32;
    let payload = b"via-dirfd";
    assert_eq!(
        fs_write(file_fd, payload.as_ptr() as u64, payload.len(), 17).unwrap(),
        payload.len() as i64
    );
    assert_eq!(fs_close(file_fd, 17).unwrap(), 0);

    // Verify file was created at /dirfd_root/child.txt
    let verify_fd = fs_open(b"/dirfd_root/child.txt", open_flags::O_RDONLY, 0, 17).unwrap() as u32;
    let mut buf = [0u8; 16];
    let n = fs_read(verify_fd, buf.as_mut_ptr() as u64, buf.len(), 17).unwrap() as usize;
    assert_eq!(&buf[..n], payload);

    // Using a regular file fd as dirfd must fail with NotDir
    assert_eq!(
        fs_openat(verify_fd as i32, b"sub", open_flags::O_RDONLY, 0, 17).unwrap_err(),
        FsBridgeError::NotDir
    );
    // Using negative non-AT_FDCWD dirfd must fail with BadFd
    assert_eq!(
        fs_openat(-5, b"sub", open_flags::O_RDONLY, 0, 17).unwrap_err(),
        FsBridgeError::BadFd
    );
    assert_eq!(fs_close(verify_fd, 17).unwrap(), 0);
    assert_eq!(fs_close(dir_fd as u32, 17).unwrap(), 0);
}

#[test]
fn test_fs_open_accepts_linux_descriptor_flags_as_noops() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/flags", 0o755, 18).unwrap(), 0);

    let fd = fs_open(
        b"/flags/nonblock.txt",
        open_flags::O_CREAT | open_flags::O_RDWR | O_NONBLOCK | O_CLOEXEC,
        0,
        18,
    )
    .unwrap() as u32;
    assert_eq!(fs_close(fd, 18).unwrap(), 0);
}

#[test]
fn test_fs_stat_and_fstat_report_size_and_kind() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/var", 0o755, 21).unwrap(), 0);
    let dir_path = b"/var/exo";
    assert_eq!(fs_mkdir(dir_path, 0, 21).unwrap(), 0);

    let mut dir_stat = LinuxStat::default();
    assert_eq!(
        fs_stat(dir_path, &mut dir_stat as *mut _ as u64, 21).unwrap(),
        0
    );
    assert_eq!(
        dir_stat.st_mode & STAT_MODE_MASK,
        STAT_MODE_DIR & STAT_MODE_MASK
    );

    let file_path = b"/var/exo/runtime.cfg";
    let payload = *b"exo-runtime";
    let fd =
        fs_open(file_path, open_flags::O_RDWR | open_flags::O_CREAT, 0, 21).unwrap() as u32;
    assert_eq!(
        fs_write(fd, payload.as_ptr() as u64, payload.len(), 21).unwrap(),
        payload.len() as i64
    );

    let mut path_stat = LinuxStat::default();
    let mut fd_stat = LinuxStat::default();
    assert_eq!(
        fs_stat(file_path, &mut path_stat as *mut _ as u64, 21).unwrap(),
        0
    );
    assert_eq!(fs_fstat(fd, &mut fd_stat as *mut _ as u64, 21).unwrap(), 0);
    assert_eq!(path_stat.st_size, payload.len() as i64);
    assert_eq!(fd_stat.st_size, payload.len() as i64);
    assert_eq!(
        fd_stat.st_mode & STAT_MODE_MASK,
        STAT_MODE_FILE & STAT_MODE_MASK
    );
    assert_eq!(fs_close(fd, 21).unwrap(), 0);
}

#[test]
fn test_fs_truncate_and_ftruncate_resize_regular_file() {
    init_bridge();

    assert_eq!(fs_mkdir(b"/truncate", 0o755, 71).unwrap(), 0);
    let path = b"/truncate/data.bin";
    let payload = *b"abcdef";
    let fd = fs_open(path, open_flags::O_CREAT | open_flags::O_RDWR, 0, 71).unwrap() as u32;
    assert_eq!(
        fs_write(fd, payload.as_ptr() as u64, payload.len(), 71).unwrap(),
        payload.len() as i64
    );

    assert_eq!(fs_truncate(path, 3, 71).unwrap(), 0);
    let mut stat_buf = LinuxStat::default();
    assert_eq!(
        fs_stat(path, &mut stat_buf as *mut _ as u64, 71).unwrap(),
        0
    );
    assert_eq!(stat_buf.st_size, 3);

    assert_eq!(fs_ftruncate(fd, 8, 71).unwrap(), 0);
    assert_eq!(fs_lseek(fd, 0, SEEK_SET, 71).unwrap(), 0);
    let mut out = [0xFFu8; 8];
    assert_eq!(
        fs_read(fd, out.as_mut_ptr() as u64, out.len(), 71).unwrap(),
        out.len() as i64
    );
    assert_eq!(&out[..3], b"abc");
    assert_eq!(&out[3..], &[0, 0, 0, 0, 0]);
    assert_eq!(fs_close(fd, 71).unwrap(), 0);
}

#[test]
fn test_fs_truncate_stress_shrink_and_grow_many_files() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/trunc", 0o755, 72).unwrap(), 0);

    for idx in 0..96u32 {
        let mut path = [0u8; 40];
        let prefix = b"/trunc/f";
        path[..prefix.len()].copy_from_slice(prefix);
        let path_len = prefix.len() + write_u32_hex(&mut path[prefix.len()..], idx);

        let mut payload = [0u8; 24];
        let write_len = 8 + (idx as usize % 16);
        for (off, byte) in payload[..write_len].iter_mut().enumerate() {
            *byte = idx.wrapping_add(off as u32) as u8;
        }

        let fd = fs_open(
            &path[..path_len],
            open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
            0,
            72,
        )
        .unwrap() as u32;
        assert_eq!(
            fs_write(fd, payload.as_ptr() as u64, write_len, 72).unwrap(),
            write_len as i64
        );

        let shrink_len = (idx as u64 % 5) + 1;
        assert_eq!(fs_truncate(&path[..path_len], shrink_len, 72).unwrap(), 0);
        let grow_len = shrink_len + 9;
        assert_eq!(fs_ftruncate(fd, grow_len, 72).unwrap(), 0);

        let mut stat_buf = LinuxStat::default();
        assert_eq!(
            fs_stat(&path[..path_len], &mut stat_buf as *mut _ as u64, 72).unwrap(),
            0
        );
        assert_eq!(stat_buf.st_size, grow_len as i64);
        assert_eq!(fs_close(fd, 72).unwrap(), 0);
    }
}

#[test]
fn test_fs_bridge_large_sequential_write_128_mib() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/bench", 0o755, 73).unwrap(), 0);

    let fd = fs_open(
        b"/bench/seq128",
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        73,
    )
    .unwrap() as u32;
    let block = alloc::vec![0xA5u8; 1024 * 1024];

    let mut idx = 0usize;
    while idx < 128 {
        assert_eq!(
            fs_write(fd, block.as_ptr() as u64, block.len(), 73).unwrap(),
            block.len() as i64
        );
        idx += 1;
    }

    let mut stat = LinuxStat::default();
    assert_eq!(fs_fstat(fd, &mut stat as *mut _ as u64, 73).unwrap(), 0);
    assert_eq!(stat.st_size, 128 * 1024 * 1024);
    assert_eq!(
        fs_lseek(fd, 127 * 1024 * 1024, SEEK_SET, 73).unwrap(),
        127 * 1024 * 1024
    );

    let mut tail = [0u8; 4096];
    assert_eq!(
        fs_read(fd, tail.as_mut_ptr() as u64, tail.len(), 73).unwrap(),
        tail.len() as i64
    );
    assert!(tail.iter().all(|byte| *byte == 0xA5));
    assert_eq!(fs_close(fd, 73).unwrap(), 0);
}

#[test]
fn test_fs_bridge_ftruncate_sparse_extends_128_mib() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/bench", 0o755, 74).unwrap(), 0);

    let fd = fs_open(
        b"/bench/sparse128",
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        74,
    )
    .unwrap() as u32;

    assert_eq!(fs_ftruncate(fd, 128 * 1024 * 1024, 74).unwrap(), 0);

    let mut stat = LinuxStat::default();
    assert_eq!(fs_fstat(fd, &mut stat as *mut _ as u64, 74).unwrap(), 0);
    assert_eq!(stat.st_size, 128 * 1024 * 1024);

    assert_eq!(
        fs_lseek(fd, 127 * 1024 * 1024, SEEK_SET, 74).unwrap(),
        127 * 1024 * 1024
    );
    let mut tail = [0xFFu8; 4096];
    assert_eq!(
        fs_read(fd, tail.as_mut_ptr() as u64, tail.len(), 74).unwrap(),
        tail.len() as i64
    );
    assert!(tail.iter().all(|byte| *byte == 0));
    assert_eq!(fs_close(fd, 74).unwrap(), 0);
}

#[test]
fn test_fs_copy_range_sendfile_statx_and_cwd_compat() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/copy", 0o755, 82).unwrap(), 0);

    let src = fs_open(
        b"/copy/src.bin",
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        82,
    )
    .unwrap() as u32;
    let dst = fs_open(
        b"/copy/dst.bin",
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        82,
    )
    .unwrap() as u32;
    let payload = *b"translation-layer";
    assert_eq!(
        fs_write(src, payload.as_ptr() as u64, payload.len(), 82).unwrap(),
        payload.len() as i64
    );
    assert_eq!(fs_lseek(src, 0, SEEK_SET, 82).unwrap(), 0);
    assert_eq!(
        fs_copy_file_range(src, 0, dst, 0, payload.len(), 0, 82).unwrap(),
        payload.len() as i64
    );
    assert_eq!(fs_lseek(dst, 0, SEEK_SET, 82).unwrap(), 0);
    let mut out = [0u8; 32];
    let n = fs_read(dst, out.as_mut_ptr() as u64, payload.len(), 82).unwrap() as usize;
    assert_eq!(&out[..n], &payload);

    let mut statx = LinuxStatx::default();
    assert_eq!(
        fs_statx(
            AT_FDCWD,
            b"/copy/dst.bin",
            0,
            0,
            &mut statx as *mut _ as u64,
            82
        )
        .unwrap(),
        0
    );
    assert_eq!(statx.stx_size, payload.len() as u64);

    assert_eq!(fs_fallocate(dst, 0, 0, 64, 82).unwrap(), 0);
    let mut stat = LinuxStat::default();
    assert_eq!(fs_fstat(dst, &mut stat as *mut _ as u64, 82).unwrap(), 0);
    assert_eq!(stat.st_size, 64);

    let mut cwd = [0u8; 4];
    assert_eq!(
        fs_getcwd(cwd.as_mut_ptr() as u64, cwd.len(), 82).unwrap(),
        2
    );
    assert_eq!(&cwd[..2], b"/\0");
    assert_eq!(
        fs_sync_file_range(dst, 0, 64, SYNC_FILE_RANGE_WRITE, 82).unwrap(),
        0
    );
    assert_eq!(fs_close(src, 82).unwrap(), 0);
    assert_eq!(fs_close(dst, 82).unwrap(), 0);
}
