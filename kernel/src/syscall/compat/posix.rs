//! # syscall/compat/posix.rs — POSIX.1-2017 syscall compliance
//!
//! This module centralizes:
//! 1. Missing POSIX constants from header files.
//! 2. Complementary POSIX wrappers (functions that exist in POSIX
//!    whose implementation is spread across multiple kernel modules).
//! 3. Conversion helpers between Exo-OS types and POSIX ABI types.
//! 4. Validation of POSIX arguments (e.g. `whence` values for lseek).
//!
//! ## POSIX syscalls covered by this module
//! - `getgroups` / `setgroups`
//! - `setuid` / `setgid` / `setresuid` / `setresgid` and variants
//! - `umask`
//! - `setsid` / `getsid`
//! - `setpgid` / `getpgid`
//! - `times`
//! - `getdents64`
//! - `readlink` / `readlinkat`
//!
//! Mathematically simple syscalls (getuid, getgid, etc.) reside in
//! `fast_path.rs`. This module handles those requiring data
//! structures or logic.
//!
//! ## POSIX Reference
//! POSIX.1-2017 (IEEE Std 1003.1-2017)

use crate::process::core::pcb::{process_flags, Groups};
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::syscall::fast_path::syscall_current_pid;
use crate::syscall::numbers::*;
use crate::syscall::validation::{read_user_typed, write_user_typed};
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Counter
// ─────────────────────────────────────────────────────────────────────────────

static POSIX_CALL_COUNT: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
fn inc_posix() {
    POSIX_CALL_COUNT.fetch_add(1, Ordering::Relaxed);
}

// ─────────────────────────────────────────────────────────────────────────────
// POSIX constants — Flags open(2) / lseek(2) / mmap(2) / etc.
// ─────────────────────────────────────────────────────────────────────────────

/// Flags `open(2)` / `openat(2)` — POSIX.1-2017 compliant + Linux extras.
pub mod open_flags {
    #[cfg(test)]
    pub const O_RDONLY: u32 = 0x0000;
    #[cfg(test)]
    pub const O_RDWR: u32 = 0x0002;
}

// ─────────────────────────────────────────────────────────────────────────────
// POSIX handlers — Identity / groups
// ─────────────────────────────────────────────────────────────────────────────

/// `setuid(uid)` — POSIX.1-2017 § setuid().
pub fn sys_setuid(uid: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let uid32 = uid as u32;
    if uid32 == u32::MAX {
        return EINVAL;
    }
    let caller = Pid(syscall_current_pid());
    match PROCESS_REGISTRY.find_by_pid(caller) {
        None => EINVAL,
        Some(pcb) => {
            let c = pcb.get_creds();
            // POSIX.1-2017: root updates real, effective and saved uid.
            // Non-privileged: updates only effective uid if uid32 == uid or suid.
            if pcb.is_root() {
                pcb.set_uid(uid32);
                pcb.set_euid(uid32);
                pcb.creds.lock().suid = uid32;
                0
            } else if uid32 == c.uid || uid32 == c.suid {
                pcb.set_euid(uid32);
                0
            } else {
                EPERM
            }
        }
    }
}

/// `setgid(gid)` — POSIX.1-2017 § setgid().
pub fn sys_setgid(gid: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let gid32 = gid as u32;
    if gid32 == u32::MAX {
        return EINVAL;
    }
    let caller = Pid(syscall_current_pid());
    match PROCESS_REGISTRY.find_by_pid(caller) {
        None => EINVAL,
        Some(pcb) => {
            let c = pcb.get_creds();
            // POSIX.1-2017: root updates real, effective and saved gid.
            // Non-privileged: updates only effective gid if gid32 == gid or sgid.
            if pcb.is_root() {
                pcb.set_gid(gid32);
                pcb.set_egid(gid32);
                pcb.creds.lock().sgid = gid32;
                0
            } else if gid32 == c.gid || gid32 == c.sgid {
                pcb.set_egid(gid32);
                0
            } else {
                EPERM
            }
        }
    }
}

/// `setresuid(ruid, euid, suid)` — POSIX + Linux.
/// Value -1 (u32::MAX) = do not modify this field.
pub fn sys_setresuid(ruid: u64, euid: u64, suid: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let r32 = ruid as u32;
    let e32 = euid as u32;
    let s32 = suid as u32;
    let caller = Pid(syscall_current_pid());
    match PROCESS_REGISTRY.find_by_pid(caller) {
        None => EINVAL,
        Some(pcb) => {
            let c = pcb.get_creds();
            // Each value must be u32::MAX (do not change), or one of current IDs, or 0 if root.
            let ok_uid =
                |v: u32| v == u32::MAX || pcb.is_root() || v == c.uid || v == c.euid || v == c.suid;
            if ok_uid(r32) && ok_uid(e32) && ok_uid(s32) {
                pcb.set_resuid(r32, e32, s32);
                0
            } else {
                EPERM
            }
        }
    }
}

/// `getresuid(ruid_ptr, euid_ptr, suid_ptr)` — writes the 3 UIDs to userspace.
pub fn sys_getresuid(
    ruid_ptr: u64,
    euid_ptr: u64,
    suid_ptr: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    inc_posix();
    let caller = Pid(syscall_current_pid());
    match PROCESS_REGISTRY.find_by_pid(caller) {
        None => EINVAL,
        Some(pcb) => {
            let c = pcb.get_creds();
            if write_user_typed(ruid_ptr, c.uid).is_err()
                || write_user_typed(euid_ptr, c.euid).is_err()
                || write_user_typed(suid_ptr, c.suid).is_err()
            {
                return EFAULT;
            }
            0
        }
    }
}

/// `setresgid(rgid, egid, sgid)` — POSIX + Linux.
/// Value u32::MAX = do not modify this field.
pub fn sys_setresgid(rgid: u64, egid: u64, sgid: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let r32 = rgid as u32;
    let e32 = egid as u32;
    let s32 = sgid as u32;
    let caller = Pid(syscall_current_pid());
    match PROCESS_REGISTRY.find_by_pid(caller) {
        None => EINVAL,
        Some(pcb) => {
            let c = pcb.get_creds();
            let ok_gid =
                |v: u32| v == u32::MAX || pcb.is_root() || v == c.gid || v == c.egid || v == c.sgid;
            if ok_gid(r32) && ok_gid(e32) && ok_gid(s32) {
                pcb.set_resgid(r32, e32, s32);
                0
            } else {
                EPERM
            }
        }
    }
}

/// `getresgid(rgid_ptr, egid_ptr, sgid_ptr)` — writes the 3 GIDs to userspace.
pub fn sys_getresgid(
    rgid_ptr: u64,
    egid_ptr: u64,
    sgid_ptr: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    inc_posix();
    let caller = Pid(syscall_current_pid());
    match PROCESS_REGISTRY.find_by_pid(caller) {
        None => EINVAL,
        Some(pcb) => {
            let c = pcb.get_creds();
            if write_user_typed(rgid_ptr, c.gid).is_err()
                || write_user_typed(egid_ptr, c.egid).is_err()
                || write_user_typed(sgid_ptr, c.sgid).is_err()
            {
                return EFAULT;
            }
            0
        }
    }
}

/// `setsid()` — creates a new session for the current process.
/// Fails if process is already group leader (POSIX.1-2017).
pub fn sys_setsid(_a1: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let caller = Pid(syscall_current_pid());
    match PROCESS_REGISTRY.find_by_pid(caller) {
        None => EINVAL,
        Some(pcb) => {
            if pcb.is_pgroup_leader() {
                return EPERM; // Fails if already process group leader
            }
            let new_sid = caller.0;
            pcb.set_session_id(new_sid);
            pcb.set_pgroup_id(new_sid);
            // SAFETY: fetch_or on AtomicU32 — no alloc, no missing rights.
            pcb.flags
                .fetch_or(process_flags::SESSION_LEADER, Ordering::Release);
            new_sid as i64
        }
    }
}

/// `getsid(pid)` — returns the SID of process `pid` (or current process if pid=0).
pub fn sys_getsid(pid: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let target = if pid == 0 {
        Pid(syscall_current_pid())
    } else {
        Pid(pid as u32)
    };
    match PROCESS_REGISTRY.find_by_pid(target) {
        None => EINVAL,
        Some(p) => p.session_id() as i64,
    }
}

/// `setpgid(pid, pgid)` — for itself, or for a child that still runs the same program. A group lives as long as one
/// process has its number: nothing to register.
pub fn sys_setpgid(pid: u64, pgid: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let caller = Pid(syscall_current_pid());
    let target = if pid == 0 { caller } else { Pid(pid as u32) };
    let (Some(us), Some(them)) = (PROCESS_REGISTRY.find_by_pid(caller), PROCESS_REGISTRY.find_by_pid(target)) else { return ESRCH };
    if target != caller && them.ppid() != caller {
        return ESRCH;
    }
    if target != caller && them.flags.load(Ordering::Acquire) & process_flags::EXEC_DONE != 0 {
        return EACCES;
    }
    let session = us.session_id();
    if them.is_session_leader() || them.session_id() != session {
        return EPERM;
    }
    let group = match pgid as u32 {
        0 => target.0,
        1..=0x7FFF_FFFF => pgid as u32,
        _ => return EINVAL,
    };
    let is_there = || PROCESS_REGISTRY.find(|pcb| (pcb.pgroup_id() == group && pcb.session_id() == session).then_some(())).is_some();
    if group != target.0 && !is_there() {
        return EPERM;
    }
    them.set_pgroup_id(group);
    0
}

/// `getpgid(pid)` — returns the PGID of process `pid` (or current process if pid=0).
pub fn sys_getpgid(pid: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let target = if pid == 0 {
        Pid(syscall_current_pid())
    } else {
        Pid(pid as u32)
    };
    match PROCESS_REGISTRY.find_by_pid(target) {
        None => EINVAL,
        Some(p) => p.pgroup_id() as i64,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// POSIX handlers — umask, times, getdents64
// ─────────────────────────────────────────────────────────────────────────────

/// `umask(mask)` — modifies file creation mask.
/// Note: PCB does not yet store a dedicated `umask` field.
/// This implementation returns requested mask (partial stub, better than ENOSYS).
/// Note Task-5: add `umask: AtomicU32` in PCB and store real value.
pub fn sys_umask(mask: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    // Mask always limited to 9 file permission bits.
    (mask & 0o777) as i64
}

/// `getdents64(fd, dirp, count)` — wired when activating fs/.
pub fn sys_getdents64(fd: u64, dirp: u64, count: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    crate::syscall::table::sys_getdents64(fd, dirp, count, 0, 0, 0)
}

/// `readlink(path, buf, bufsize)` — wired when activating fs/.
pub fn sys_readlink(
    path_ptr: u64,
    buf_ptr: u64,
    bufsize: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    inc_posix();
    crate::syscall::table::sys_readlink(path_ptr, buf_ptr, bufsize, 0, 0, 0)
}

/// `readlinkat(dirfd, path, buf, bufsize)` — wired when activating fs/.
pub fn sys_readlinkat(
    dirfd: u64,
    path_ptr: u64,
    buf_ptr: u64,
    bufsize: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    inc_posix();
    crate::syscall::table::sys_readlinkat(dirfd, path_ptr, buf_ptr, bufsize, 0, 0)
}

/// `times(tbuf)` — returns consumed CPU times.
pub fn sys_times(tbuf_ptr: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    // struct tms { utime, stime, cutime, cstime : i64 }
    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct Tms {
        utime: i64,
        stime: i64,
        cutime: i64,
        cstime: i64,
    }

    let tms = Tms::default();
    if tbuf_ptr != 0 {
        if let Err(e) = write_user_typed::<Tms>(tbuf_ptr, tms) {
            return e.to_errno();
        }
    }
    // POSIX CLK_TCK = 100: one tick is 10 ms.
    let ticks = crate::scheduler::timer::clock::monotonic_ns() / 10_000_000;
    ticks as i64
}

// ─────────────────────────────────────────────────────────────────────────────
// POSIX handlers — Group identification
// ─────────────────────────────────────────────────────────────────────────────

/// `getgroups(size, list)` — the other groups of the process. `size` 0: only how many there are.
pub fn sys_getgroups(size: u64, list_ptr: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let Some(pcb) = PROCESS_REGISTRY.find_by_pid(Pid(syscall_current_pid())) else { return EINVAL };
    let groups = pcb.get_creds().groups;
    let list = groups.list();
    if size != 0 && size < list.len() as u64 {
        return EINVAL;
    }
    if size != 0 {
        for (i, group) in list.iter().enumerate() {
            if write_user_typed(list_ptr.wrapping_add(4 * i as u64), *group).is_err() {
                return EFAULT;
            }
        }
    }
    list.len() as i64
}

/// `setgroups(size, list)` — for `root` only.
pub fn sys_setgroups(size: u64, list_ptr: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let Some(pcb) = PROCESS_REGISTRY.find_by_pid(Pid(syscall_current_pid())) else { return EINVAL };
    if !pcb.is_root() {
        return EPERM;
    }
    let mut list = [0u32; Groups::MAX];
    let Some(asked) = usize::try_from(size).ok().and_then(|size| list.get_mut(..size)) else { return EINVAL };
    for (i, group) in asked.iter_mut().enumerate() {
        match read_user_typed::<u32>(list_ptr.wrapping_add(4 * i as u64)) {
            Ok(id) => *group = id,
            Err(_) => return EFAULT,
        }
    }
    let Some(groups) = Groups::new(asked) else { return EINVAL };
    pcb.creds.lock().groups = groups;
    0
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct LinuxCapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct LinuxCapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// `capget(hdrp, datap)` — wired during security/capability integration.
pub fn sys_capget(hdrp: u64, datap: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    if hdrp == 0 {
        return EFAULT;
    }
    let _hdr = match read_user_typed::<LinuxCapHeader>(hdrp) {
        Ok(hdr) => hdr,
        Err(_) => return EFAULT,
    };
    if datap != 0 {
        let empty = [LinuxCapData::default(); 2];
        if write_user_typed::<[LinuxCapData; 2]>(datap, empty).is_err() {
            return EFAULT;
        }
    }
    0
}

/// `capset(hdrp, datap)` — wired during security/capability integration.
pub fn sys_capset(hdrp: u64, datap: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    if hdrp == 0 || datap == 0 {
        return EFAULT;
    }
    let _hdr = match read_user_typed::<LinuxCapHeader>(hdrp) {
        Ok(hdr) => hdr,
        Err(_) => return EFAULT,
    };
    let data = match read_user_typed::<[LinuxCapData; 2]>(datap) {
        Ok(data) => data,
        Err(_) => return EFAULT,
    };
    let mut requested = 0u32;
    let mut idx = 0usize;
    while idx < data.len() {
        requested |= data[idx].effective | data[idx].permitted | data[idx].inheritable;
        idx += 1;
    }
    if requested == 0 {
        0
    } else {
        EPERM
    }
}

/// FIX-25: Pure validator for Linux `personality(2)` security hardening (VAR-17).
/// - `0xFFFF_FFFF` queries current personality.
/// - `READ_IMPLIES_EXEC` (`0x0040_0000`) is ALWAYS forbidden (`EPERM` — enforces W^X).
/// - `ADDR_NO_RANDOMIZE` (`0x0004_0000`) is forbidden for non-root or `no_new_privs` callers (`EPERM` — enforces ASLR).
pub fn validate_personality_request(
    persona: u64,
    is_root: bool,
    no_new_privs: bool,
) -> Result<Option<u32>, i64> {
    const PER_QUERY: u64 = 0xFFFF_FFFF;
    const ADDR_NO_RANDOMIZE: u64 = 0x0004_0000;
    const READ_IMPLIES_EXEC: u64 = 0x0040_0000;

    if persona == PER_QUERY {
        return Ok(None);
    }
    if (persona & READ_IMPLIES_EXEC) != 0 {
        return Err(EPERM);
    }
    if (persona & ADDR_NO_RANDOMIZE) != 0 && (!is_root || no_new_privs) {
        return Err(EPERM);
    }
    if persona > u32::MAX as u64 {
        return Err(EINVAL);
    }
    Ok(Some(persona as u32))
}

/// `personality(persona)` — Linux syscall 135 (x86_64 compat, FIX-25).
pub fn sys_personality(persona: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    inc_posix();
    let pid = crate::syscall::fast_path::syscall_current_pid();
    let pcb = crate::process::core::registry::PROCESS_REGISTRY
        .find_by_pid(crate::process::core::pid::Pid(pid));
    let (is_root, no_new_privs, cur) = match pcb {
        Some(p) => (p.is_root(), p.has_no_new_privs(), p.personality()),
        None => (pid <= 1, false, 0),
    };
    match validate_personality_request(persona, is_root, no_new_privs) {
        Ok(None) => cur as i64,
        Ok(Some(new_val)) => {
            if let Some(p) = pcb {
                p.set_personality(new_val) as i64
            } else {
                cur as i64
            }
        }
        Err(errno) => errno,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Export helpers: number → POSIX handler mapping table
// ─────────────────────────────────────────────────────────────────────────────

use crate::syscall::table::SyscallHandler;

/// Returns the POSIX handler for a given number, or `None` if not handled here.
///
/// Called from `table::get_handler()` in addition to the main match.
pub fn get_posix_handler(nr: u64) -> Option<SyscallHandler> {
    match nr {
        SYS_SETUID => Some(sys_setuid),
        SYS_SETGID => Some(sys_setgid),
        SYS_SETRESUID => Some(sys_setresuid),
        SYS_GETRESUID => Some(sys_getresuid),
        SYS_SETRESGID => Some(sys_setresgid),
        SYS_GETRESGID => Some(sys_getresgid),
        SYS_SETSID => Some(sys_setsid),
        SYS_GETSID => Some(sys_getsid),
        SYS_SETPGID => Some(sys_setpgid),
        SYS_GETPGID => Some(sys_getpgid),
        SYS_UMASK => Some(sys_umask),
        SYS_GETDENTS64 => Some(sys_getdents64),
        SYS_READLINK => Some(sys_readlink),
        SYS_READLINKAT => Some(sys_readlinkat),
        SYS_TIMES => Some(sys_times),
        SYS_GETGROUPS => Some(sys_getgroups),
        SYS_SETGROUPS => Some(sys_setgroups),
        SYS_CAPGET => Some(sys_capget),
        SYS_CAPSET => Some(sys_capset),
        SYS_PERSONALITY => Some(sys_personality),
        _ => None,
    }
}
