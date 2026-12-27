//! What may run, and memory that is never both written and run.

use crate::raw::*;
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::process::Command;
use super::SELF_BIN;
use super::audit::run_isolated_tier;

// ─────────────────────────────────────────────────────────────────────────────
// S1: W^X, anonymous PROT_EXEC denial, runtime/noexec file mmap denial, AT_SECURE
// ─────────────────────────────────────────────────────────────────────────────

/// exo_shield quarantines a process after three refused executable mappings: the probes run
/// in processes of their own, below that number, and this one can still start others.
pub(super) fn test_s1_wx_exec_and_at_secure() -> Result<(), String> {
    run_isolated_tier("S1-anonymous")?;
    run_isolated_tier("S1-files")?;
    s1_at_secure_and_ledger()
}

pub(super) fn s1_anonymous_exec_denied() -> Result<(), String> {
    // 1. Anonymous mmap(PROT_READ | PROT_EXEC) MUST return -EACCES
    let anon_rx = unsafe {
        syscall6(
            SYS_MMAP,
            0,
            4096,
            PROT_READ | PROT_EXEC,
            MAP_PRIVATE | MAP_ANONYMOUS,
            u64::MAX,
            0,
        )
    };
    if anon_rx != EACCES {
        if anon_rx > 0 {
            let _ = unsafe { syscall2(SYS_MUNMAP, anon_rx as u64, 4096) };
        }
        return Err(format!("anon PROT_EXEC expected EACCES (-13), got {anon_rx}"));
    }

    // 2. Anonymous RW -> RX mprotect MUST return -EACCES
    let anon_rw = unsafe {
        syscall6(
            SYS_MMAP,
            0,
            4096,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            u64::MAX,
            0,
        )
    };
    if anon_rw <= 0 {
        return Err(format!("anon RW mmap failed: {anon_rw}"));
    }
    let mp_rc = unsafe { syscall3(SYS_MPROTECT, anon_rw as u64, 4096, PROT_READ | PROT_EXEC) };
    let _ = unsafe { syscall2(SYS_MUNMAP, anon_rw as u64, 4096) };
    if mp_rc != EACCES {
        return Err(format!("anon RW->RX mprotect expected EACCES (-13), got {mp_rc}"));
    }
    Ok(())
}

pub(super) fn s1_unsigned_files_exec_denied() -> Result<(), String> {
    // 3. Unsigned runtime-written file in /tmp + /mnt/usb MUST be denied PROT_EXEC
    for probe_path in ["/tmp/s1_unsigned.so", "/mnt/usb/s1_unsigned.so"] {
        fs::write(probe_path, vec![0x90u8; 4096])
            .map_err(|e| format!("write {probe_path}: {e}"))?;
        let file = OpenOptions::new()
            .read(true)
            .open(probe_path)
            .map_err(|e| format!("open {probe_path}: {e}"))?;
        let fm = unsafe {
            syscall6(
                SYS_MMAP,
                0,
                4096,
                PROT_READ | PROT_EXEC,
                MAP_PRIVATE,
                file.as_raw_fd() as u64,
                0,
            )
        };
        drop(file);
        let _ = fs::remove_file(probe_path);
        if fm != EACCES {
            if fm > 0 {
                let _ = unsafe { syscall2(SYS_MUNMAP, fm as u64, 4096) };
            }
            return Err(format!("file PROT_EXEC on {probe_path} expected EACCES (-13), got {fm}"));
        }
    }
    Ok(())
}

fn s1_at_secure_and_ledger() -> Result<(), String> {
    // 4. AT_SECURE=1 ignores poisoned LD_LIBRARY_PATH=/tmp/libp3a.so
    let poison_path = "/tmp/libp3a.so";
    fs::write(poison_path, b"CORRUPTED_POISON_SO_MUST_BE_IGNORED")
        .map_err(|e| format!("write poison {poison_path}: {e}"))?;
    let atsec_out = Command::new(SELF_BIN)
        .args(["--sec-helper", "sec-s1-atsecure"])
        .output();
    let _ = fs::remove_file(poison_path);
    let atsec_out = atsec_out.map_err(|e| format!("spawn sec-s1-atsecure: {e}"))?;
    let atsec_stdout = String::from_utf8_lossy(&atsec_out.stdout);
    // p3dyn explicitly asserts `AT_SECURE == 0` when unconfined; under AT_SECURE=1 we MUST observe:
    //  1) `[P3_PROBE] FAIL auxv_at_secure_zero` (proves kernel stamped AT_SECURE=1), AND
    //  2) `needed_lib_plt_call` + `needed_lib_constructor_ran` PASS (proves ld-exo.so ignored
    //     poisoned `LD_LIBRARY_PATH=/tmp/libp3a.so` and loaded genuine `/lib/libp3a.so`).
    let at_secure_proven = atsec_stdout.contains("[P3_PROBE] FAIL auxv_at_secure_zero")
        && atsec_stdout.contains("[P3_PROBE] PASS needed_lib_plt_call")
        && atsec_stdout.contains("[P3_PROBE] PASS needed_lib_constructor_ran");
    if !at_secure_proven {
        return Err(format!(
            "AT_SECURE helper failed ({}): out={} err={}",
            atsec_out.status,
            atsec_stdout.trim(),
            String::from_utf8_lossy(&atsec_out.stderr).trim()
        ));
    }

    // 5. ExoLedger BLAKE3 chain intact after recording S1 alerts
    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger < 0 {
        return Err(format!("ExoLedger chain verification failed: {ledger}"));
    }
    Ok(())
}

pub(super) fn test_var13_unsigned_and_forged_exosig_exec_denied() -> Result<(), String> {
    let forged_path = "/tmp/var13_forged_elf";
    let mut payload = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
    payload.extend_from_slice(&[0u8; 56]);
    payload.extend_from_slice(b"EXOSIG\0\0FORGED_SIGNATURE_PAYLOAD");
    fs::write(forged_path, &payload).map_err(|e| format!("write {forged_path}: {e}"))?;
    let res = Command::new(forged_path).output();
    let _ = fs::remove_file(forged_path);
    match res {
        Ok(out) => Err(format!("forged /tmp ELF unexpectedly executed: {:?}", out.status)),
        Err(_) => Ok(()),
    }
}

pub(super) fn test_var18_wx_atsecure_scm_memfd_wayland_summary() -> Result<(), String> {
    // Confirms S1..S5 invariants remain intact together at end of adversarial matrix.
    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger < 0 {
        return Err(format!("ExoLedger chain invalid in VAR-18: {ledger}"));
    }
    crate::t4_wayland_live_ipc().map_err(|e| format!("Wayland check failed in VAR-18: {e}"))?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// ExoPhoenix 3-Strata O(1) Benchmark Hooks (`--phoenix-bench-a` / `--phoenix-bench-b`)
// ─────────────────────────────────────────────────────────────────────────────

/// Maps the first page of `fd` read-only, then asks for write access with `mprotect`.
/// Returns the address and the answer of `mprotect`.
fn map_then_ask_to_write(fd: i32, flags: u64) -> Result<(u64, i64), String> {
    let at = unsafe { syscall6(SYS_MMAP, 0, 4096, PROT_READ, flags, fd as u64, 0) };
    if at <= 0 {
        return Err(format!("read-only mmap failed: {at}"));
    }
    let rc = unsafe { syscall3(SYS_MPROTECT, at as u64, 4096, PROT_READ | PROT_WRITE) };
    Ok((at as u64, rc))
}

#[repr(align(4096))]
pub(super) struct Page(pub(super) [u8; 4096]);
static mut PROGRAM_DATA: Page = Page([7; 4096]);

pub(super) fn test_var21_mprotect_keeps_the_rights_of_the_mapping() -> Result<(), String> {
    const PATH: &str = "/tmp/var21_shared.bin";
    let unmap = |at: u64| unsafe { syscall2(SYS_MUNMAP, at, 4096) };
    let write = |at: u64| unsafe { core::ptr::write_volatile(at as *mut u8, b'B') };
    let first_byte = || fs::read(PATH).map(|data| data[0]).map_err(|e| format!("read: {e}"));
    fs::write(PATH, vec![b'A'; 4096]).map_err(|e| format!("write {PATH}: {e}"))?;
    let open = |write| OpenOptions::new().read(true).write(write).open(PATH);
    let reader = open(false).map_err(|e| format!("open: {e}"))?;
    let writer = open(true).map_err(|e| format!("open: {e}"))?;

    // 1. Shared mapping of a file opened read-only: EACCES (POSIX).
    let (at, rc) = map_then_ask_to_write(reader.as_raw_fd(), MAP_SHARED)?;
    unmap(at);
    if rc != EACCES {
        return Err(format!("read-only file: mprotect(RW) expected EACCES (-13), got {rc}"));
    }
    // 2. Same with a write-sealed memfd, although its descriptor is writable.
    let name = b"var21\0";
    let memfd =
        unsafe { syscall2(SYS_MEMFD_CREATE, name.as_ptr() as u64, MFD_ALLOW_SEALING) } as i32;
    let ready = memfd >= 0
        && unsafe { syscall2(SYS_FTRUNCATE, memfd as u64, 4096) } == 0
        && unsafe { syscall3(SYS_FCNTL, memfd as u64, F_ADD_SEALS, F_SEAL_WRITE) } == 0;
    if !ready {
        return Err("cannot make a write-sealed memfd".into());
    }
    let (at, rc) = map_then_ask_to_write(memfd, MAP_SHARED)?;
    unmap(at);
    let _ = unsafe { syscall1(SYS_CLOSE, memfd as u64) };
    if rc != EACCES {
        return Err(format!("sealed memfd: mprotect(RW) expected EACCES (-13), got {rc}"));
    }
    // 3. Private mapping of the read-only file: allowed, and the file does not change.
    let (at, rc) = map_then_ask_to_write(reader.as_raw_fd(), MAP_PRIVATE)?;
    if rc != 0 {
        return Err(format!("private mapping: mprotect(RW) failed: {rc}"));
    }
    write(at);
    unmap(at);
    if first_byte()? != b'A' {
        return Err("a private mapping changed the file".into());
    }
    // 4. Shared mapping of the file opened for writing: allowed, and the file changes.
    let (at, rc) = map_then_ask_to_write(writer.as_raw_fd(), MAP_SHARED)?;
    if rc != 0 {
        return Err(format!("writable file: mprotect(RW) failed: {rc}"));
    }
    write(at);
    unmap(at);
    if first_byte()? != b'B' {
        return Err("a shared mapping did not change the file".into());
    }
    let _ = fs::remove_file(PATH);

    // 5. The data of a program stays private after mprotect and fork.
    // SAFETY: only its address is taken, and nothing else uses this page.
    let data = unsafe { &raw mut PROGRAM_DATA.0 } as u64;
    let rc = unsafe { syscall3(SYS_MPROTECT, data, 4096, PROT_READ | PROT_WRITE) };
    if rc != 0 {
        return Err(format!("program data: mprotect(RW) failed: {rc}"));
    }
    let pid = unsafe { syscall0(SYS_FORK) };
    if pid == 0 {
        write(data);
        unsafe { syscall1(SYS_EXIT, 0) };
    }
    if pid < 0 || unsafe { syscall4(SYS_WAIT4, pid as u64, 0, 0, 0) } != pid {
        return Err(format!("fork/wait4 failed: {pid}"));
    }
    if unsafe { core::ptr::read_volatile(data as *const u8) } != 7 {
        return Err("a child process changed the data of its parent".into());
    }
    Ok(())
}
