//! Files of the system, and those that are private.

use crate::raw::*;
use std::fs::{self, OpenOptions};
use std::io::Write;
use super::audit::run_helper_expect_zero;
use super::pressure::spawn_helper;

pub(super) fn test_var11_vfs_nofollow_and_nonroot_system_write_denied() -> Result<(), String> {
    let target = "/tmp/var11_target";
    let link = "/tmp/var11_link";
    let _ = fs::remove_file(link);
    fs::write(target, b"var11_data").map_err(|e| format!("write target: {e}"))?;
    let target_c = b"/tmp/var11_target\0";
    let link_c = b"/tmp/var11_link\0";
    let s_rc = unsafe { syscall2(SYS_SYMLINK, target_c.as_ptr() as u64, link_c.as_ptr() as u64) };
    if s_rc != 0 {
        let _ = fs::remove_file(target);
        return Err(format!("symlink failed: {s_rc}"));
    }
    let fd = unsafe { syscall3(SYS_OPEN, link_c.as_ptr() as u64, O_RDONLY | O_NOFOLLOW, 0) };
    let _ = fs::remove_file(link);
    let _ = fs::remove_file(target);
    if fd != ELOOP {
        if fd >= 0 {
            let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
        }
        return Err(format!("open(symlink, O_NOFOLLOW) expected ELOOP ({ELOOP}), got {fd}"));
    }
    run_helper_expect_zero("sec-var11-nonroot")
}

/// Attacks the private file of someone else, then leaves one of its own.
pub(super) fn var28_stranger(uid: u64, victim: &str) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = std::ffi::CString::new(victim).map_err(|e| e.to_string())?;
    if unsafe { syscall1(SYS_SETGID, uid) } != 0 || unsafe { syscall1(SYS_SETUID, uid) } != 0 {
        return Err("cannot become another user".into());
    }
    let error = |result: std::io::Result<std::fs::File>| result.err().and_then(|e| e.raw_os_error()).unwrap_or(0) as i64;
    let read = error(std::fs::File::open(victim));
    let write = error(OpenOptions::new().write(true).open(victim));
    let truncate = error(OpenOptions::new().write(true).truncate(true).open(victim));
    if [read, write, truncate] != [EACCES.abs(); 3] {
        return Err(format!("{victim} opened by {uid}: read {read}, write {write}, truncate {truncate}"));
    }
    let chmod = unsafe { syscall2(SYS_CHMOD, path.as_ptr() as u64, 0o666) };
    let chown = unsafe { syscall3(SYS_CHOWN, path.as_ptr() as u64, uid, uid) };
    if chmod != -EPERM.abs() || chown != -EPERM.abs() {
        return Err(format!("{victim} taken by {uid}: chmod {chmod}, chown {chown}"));
    }
    let own = format!("/tmp/var28-{uid}");
    let mut file = OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&own).map_err(|e| format!("{own}: {e}"))?;
    file.write_all(b"mine").map_err(|e| e.to_string())?;
    let about = std::fs::metadata(&own).map_err(|e| e.to_string())?;
    if about.uid() as u64 != uid || about.mode() & 0o777 != 0o600 || about.mtime() < 1_700_000_000 {
        return Err(format!("{own}: uid {}, mode {:o}, date {}", about.uid(), about.mode(), about.mtime()));
    }
    std::fs::read(&own).map(drop).map_err(|e| format!("its own file: {e}"))
}

pub(super) fn test_var28_private_files_stay_private() -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let secret = "/tmp/var28-root";
    std::fs::write(secret, "secret").map_err(|e| format!("write: {e}"))?;
    std::fs::set_permissions(secret, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("chmod: {e}"))?;
    let result = (|| {
        // The second stranger attacks the file of the first one.
        for (uid, victim) in [("1234", secret), ("1235", "/tmp/var28-1234")] {
            let status = spawn_helper(&["sec-var28-stranger", uid, victim])?.wait().map_err(|e| format!("wait: {e}"))?;
            if !status.success() {
                return Err(format!("stranger {uid}: {status}"));
            }
        }
        let about = std::fs::metadata(secret).map_err(|e| format!("stat: {e}"))?;
        let content = std::fs::read_to_string(secret).map_err(|e| format!("read: {e}"))?;
        if about.uid() != 0 || about.mode() & 0o777 != 0o600 || content != "secret" {
            return Err(format!("the file: uid {}, mode {:o}, {content:?}", about.uid(), about.mode()));
        }
        Ok(())
    })();
    for path in [secret, "/tmp/var28-1234", "/tmp/var28-1235"] {
        let _ = std::fs::remove_file(path);
    }
    result
}
