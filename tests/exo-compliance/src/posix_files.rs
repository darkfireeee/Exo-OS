//! Files as POSIX wants them.

use super::raw::*;
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;
use super::SELF_BIN;

// ─────────────────────────────────────────────────────────────────────────────
// T3: Honest POSIX FS (ENOENT missing parent, deferred unlink/rename, *at, flock, utimensat, ELOOP, getdents64, memfd)
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn t3_fs_honest_posix() -> Result<(), String> {
    let _ = fs::remove_dir_all("/tmp/comp_fs");
    fs::create_dir_all("/tmp/comp_fs").map_err(|e| format!("mkdir: {e}"))?;

    // 1. O_CREAT into nonexistent parent must fail with NotFound
    match OpenOptions::new()
        .create(true)
        .write(true)
        .open("/tmp/comp_fs/no_such_parent/file.txt")
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        other => return Err(format!("O_CREAT missing parent expected NotFound, got {other:?}")),
    }

    // 2. Deferred unlink + recreate without aliasing
    let def_path = "/tmp/comp_fs/deferred.txt";
    let mut old_f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(def_path)
        .map_err(|e| format!("open old: {e}"))?;
    old_f.write_all(b"OLD_DATA_123").map_err(|e| format!("write old: {e}"))?;
    fs::remove_file(def_path).map_err(|e| format!("unlink: {e}"))?;
    if fs::metadata(def_path).is_ok() {
        return Err("unlinked path still visible in stat".into());
    }
    fs::write(def_path, b"NEW_DATA_999").map_err(|e| format!("recreate: {e}"))?;

    old_f.seek(SeekFrom::Start(0)).map_err(|e| format!("seek old: {e}"))?;
    let mut old_buf = String::new();
    old_f.read_to_string(&mut old_buf).map_err(|e| format!("read old: {e}"))?;
    if old_buf != "OLD_DATA_123" {
        return Err(format!("deferred unlink corrupted old fd: {old_buf:?}"));
    }
    drop(old_f);
    let new_buf = fs::read_to_string(def_path).map_err(|e| format!("read new: {e}"))?;
    if new_buf != "NEW_DATA_999" {
        return Err(format!("recreated file mismatch: {new_buf:?}"));
    }

    // 3. Deferred rename over open FD
    let ren_dst = "/tmp/comp_fs/ren_dst.txt";
    let ren_src = "/tmp/comp_fs/ren_src.txt";
    fs::write(ren_dst, b"ORIG_DST").map_err(|e| format!("write dst: {e}"))?;
    let mut open_dst = File::open(ren_dst).map_err(|e| format!("open dst: {e}"))?;
    fs::write(ren_src, b"REPL_SRC").map_err(|e| format!("write src: {e}"))?;
    fs::rename(ren_src, ren_dst).map_err(|e| format!("rename: {e}"))?;
    let mut orig_read = String::new();
    open_dst.read_to_string(&mut orig_read).map_err(|e| format!("read orig: {e}"))?;
    if orig_read != "ORIG_DST" {
        return Err(format!("deferred rename altered open fd: {orig_read:?}"));
    }
    drop(open_dst);
    if fs::read_to_string(ren_dst).map_err(|e| format!("read replaced: {e}"))? != "REPL_SRC" {
        return Err("rename destination content mismatch".into());
    }

    // 4. *at(dirfd) relative + ENOTDIR on file fd
    let at_dir = "/tmp/comp_fs/atdir";
    fs::create_dir_all(at_dir).map_err(|e| format!("mkdir atdir: {e}"))?;
    let dir_c = b"/tmp/comp_fs/atdir\0";
    let dir_fd = unsafe { syscall3(SYS_OPEN, dir_c.as_ptr() as u64, O_RDONLY, 0) };
    if dir_fd < 0 {
        return Err(format!("open dir failed: {dir_fd}"));
    }
    let rel = b"sub.txt\0";
    let sub_fd = unsafe {
        syscall4(
            SYS_OPENAT,
            dir_fd as u64,
            rel.as_ptr() as u64,
            O_CREAT | O_RDWR | O_TRUNC,
            0o644,
        )
    };
    if sub_fd < 0 {
        return Err(format!("openat relative failed: {sub_fd}"));
    }
    let _ = unsafe { syscall3(SYS_WRITE, sub_fd as u64, b"at_ok".as_ptr() as u64, 5) };
    let mut st = LinuxStat::default();
    let fstat_rc = unsafe {
        syscall4(
            SYS_NEWFSTATAT,
            dir_fd as u64,
            rel.as_ptr() as u64,
            &mut st as *mut LinuxStat as u64,
            0,
        )
    };
    if fstat_rc != 0 || st.st_size != 5 {
        return Err(format!("newfstatat mismatch: rc={fstat_rc} size={}", st.st_size));
    }
    // Non-dir fd passed to openat must return ENOTDIR
    let bad_at = unsafe {
        syscall4(
            SYS_OPENAT,
            sub_fd as u64,
            b"x\0".as_ptr() as u64,
            O_RDONLY,
            0,
        )
    };
    if bad_at != ENOTDIR {
        return Err(format!("openat(file_fd) expected ENOTDIR (-20), got {bad_at}"));
    }

    // 5. fcntl F_GETFL/F_SETFL O_NONBLOCK + unsupported ioctl -> ENOTTY
    let fl0 = unsafe { syscall3(SYS_FCNTL, sub_fd as u64, F_GETFL, 0) };
    if fl0 < 0 {
        return Err(format!("F_GETFL failed: {fl0}"));
    }
    let set_rc = unsafe { syscall3(SYS_FCNTL, sub_fd as u64, F_SETFL, (fl0 as u64) | O_NONBLOCK) };
    let fl1 = unsafe { syscall3(SYS_FCNTL, sub_fd as u64, F_GETFL, 0) };
    if set_rc != 0 || ((fl1 as u64) & O_NONBLOCK) == 0 {
        return Err(format!("O_NONBLOCK did not persist: set={set_rc} fl1={fl1:#x}"));
    }
    let ioctl_rc = unsafe { syscall3(SYS_IOCTL, sub_fd as u64, 0x5401, 0) };
    if ioctl_rc != ENOTTY {
        return Err(format!("unsupported ioctl expected ENOTTY (-25), got {ioctl_rc}"));
    }
    let _ = unsafe { syscall1(SYS_CLOSE, sub_fd as u64) };
    let unl_rc = unsafe { syscall3(SYS_UNLINKAT, dir_fd as u64, rel.as_ptr() as u64, 0) };
    let _ = unsafe { syscall1(SYS_CLOSE, dir_fd as u64) };
    if unl_rc != 0 {
        return Err(format!("unlinkat failed: {unl_rc}"));
    }

    // 6. utimensat timestamp update + readback
    let ut_path = "/tmp/comp_fs/utime.txt";
    fs::write(ut_path, b"u").map_err(|e| format!("write utime: {e}"))?;
    let ut_c = b"/tmp/comp_fs/utime.txt\0";
    let times = [
        Timespec { tv_sec: 1_700_000_100, tv_nsec: 0 },
        Timespec { tv_sec: 1_700_000_123, tv_nsec: 0 },
    ];
    let ut_rc = unsafe {
        syscall4(
            SYS_UTIMENSAT,
            AT_FDCWD as i64 as u64,
            ut_c.as_ptr() as u64,
            times.as_ptr() as u64,
            0,
        )
    };
    let mut ut_st = LinuxStat::default();
    let st_rc = unsafe { syscall2(SYS_STAT, ut_c.as_ptr() as u64, &mut ut_st as *mut LinuxStat as u64) };
    if ut_rc != 0 || st_rc != 0 || ut_st.st_mtime != 1_700_000_123 {
        return Err(format!("utimensat mismatch: ut={ut_rc} st={st_rc} mtime={}", ut_st.st_mtime));
    }

    // 7. Symlink loop -> ELOOP
    let la = b"/tmp/comp_fs/loop_a\0";
    let lb = b"/tmp/comp_fs/loop_b\0";
    let _ = unsafe { syscall2(SYS_SYMLINK, lb.as_ptr() as u64, la.as_ptr() as u64) };
    let _ = unsafe { syscall2(SYS_SYMLINK, la.as_ptr() as u64, lb.as_ptr() as u64) };
    let loop_rc = unsafe { syscall3(SYS_OPEN, la.as_ptr() as u64, O_RDONLY, 0) };
    if loop_rc != ELOOP {
        return Err(format!("symlink loop expected ELOOP (-40), got {loop_rc}"));
    }

    // 8. getdents64 via fs::read_dir
    let list_dir = "/tmp/comp_fs/readdir";
    fs::create_dir_all(list_dir).map_err(|e| format!("mkdir readdir: {e}"))?;
    for i in 0..10 {
        fs::write(format!("{list_dir}/f{i}.txt"), b"x").map_err(|e| format!("write f{i}: {e}"))?;
    }
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(list_dir).map_err(|e| format!("read_dir: {e}"))? {
        let e = entry.map_err(|e| format!("dir entry: {e}"))?;
        names.insert(e.file_name().to_string_lossy().into_owned());
    }
    for i in 0..10 {
        let want = format!("f{i}.txt");
        if !names.contains(&want) {
            return Err(format!("read_dir missing {want} in {names:?}"));
        }
    }

    // 9. memfd_create + write + ftruncate + read
    let mfd = unsafe { syscall2(SYS_MEMFD_CREATE, b"comp_mfd\0".as_ptr() as u64, 0) };
    if mfd < 0 {
        return Err(format!("memfd_create failed: {mfd}"));
    }
    let data64 = [0x5Au8; 64];
    let wn = unsafe { syscall3(SYS_WRITE, mfd as u64, data64.as_ptr() as u64, 64) };
    let tr = unsafe { syscall2(SYS_FTRUNCATE, mfd as u64, 32) };
    let sk = unsafe { syscall3(SYS_LSEEK, mfd as u64, 0, 0) };
    let mut rbuf = [0u8; 64];
    let rn = unsafe { syscall3(SYS_READ, mfd as u64, rbuf.as_mut_ptr() as u64, 64) };
    let _ = unsafe { syscall1(SYS_CLOSE, mfd as u64) };
    if wn != 64 || tr != 0 || sk != 0 || rn != 32 || rbuf[..32] != [0x5Au8; 32] {
        return Err(format!("memfd mismatch: wn={wn} tr={tr} sk={sk} rn={rn}"));
    }

    let _ = fs::remove_dir_all("/tmp/comp_fs");
    Ok(())
}

pub(super) fn t3_flock_multiprocess() -> Result<(), String> {
    let lock_path = "/tmp/comp_flock.lock";
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(lock_path)
        .map_err(|e| format!("open lock: {e}"))?;
    let fd = file.as_raw_fd() as u64;
    let rc = unsafe { syscall2(SYS_FLOCK, fd, LOCK_EX) };
    if rc != 0 {
        return Err(format!("parent flock(LOCK_EX) failed: {rc}"));
    }

    let mut child = Command::new(SELF_BIN)
        .args(["--helper", "flock-child", lock_path])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn flock-child: {e}"))?;
    let mut out = child.stdout.take().ok_or("no child stdout")?;
    let mut line = [0u8; 32];
    let mut got = 0usize;
    while got < 9 {
        let n = out.read(&mut line[got..]).map_err(|e| format!("read ready: {e}"))?;
        if n == 0 {
            break;
        }
        got += n;
    }
    if !line[..got].starts_with(b"BLOCKING") {
        return Err(format!(
            "flock-child did not signal BLOCKING: {:?}",
            String::from_utf8_lossy(&line[..got])
        ));
    }

    thread::sleep(Duration::from_millis(120));
    if let Ok(Some(early)) = child.try_wait() {
        return Err(format!("flock-child bypassed LOCK_EX early: {early}"));
    }

    let urc = unsafe { syscall2(SYS_FLOCK, fd, LOCK_UN) };
    if urc != 0 {
        return Err(format!("parent flock(LOCK_UN) failed: {urc}"));
    }
    let st = child.wait().map_err(|e| format!("wait flock-child: {e}"))?;
    let _ = fs::remove_file(lock_path);
    if !st.success() {
        return Err(format!("flock-child exited with {st}"));
    }
    Ok(())
}
