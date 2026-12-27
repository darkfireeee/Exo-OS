use exo_init_server::phx03::{Phx03Manifest, Phx03Stream};

use super::{dependency, log, service_manager, service_table, syscall, Service};

const POLL_INTERVAL_MS: u64 = 5;
const BOOT_PHASE_TIMEOUT_MS: u64 = 300_000;
const READY_TIMEOUT_GRACE_MS: u64 = 5_000;
const CLOCK_MONOTONIC: u64 = 1;

/// Sealed boot-time BLAKE3 digest table for Stratum 1 binaries (`PHX-03`).
static PHX03_MANIFEST_LOCK: spin::Mutex<Phx03Manifest> = spin::Mutex::new(Phx03Manifest::empty());

/// Real `PHX-03` BLAKE3 binary integrity check: reads ELF64 bytes from ExoFS, validates
/// the little-endian ELF64 header, computes the BLAKE3 digest, seals on first observation
/// at boot time, and enforces an exact match on every subsequent respawn.
pub unsafe fn verify_binary_integrity(service_name: &str, bin_path: &[u8]) -> bool {
    // SAFETY: `bin_path` is a NUL-terminated static path slice readable by `SYS_OPEN`.
    let fd = unsafe { syscall::syscall3(syscall::SYS_OPEN, bin_path.as_ptr() as u64, 0, 0) };
    if fd < 0 {
        return false;
    }
    let mut stream = Phx03Stream::new();
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: `buf` is a valid 4096-byte stack buffer writable by `SYS_READ`.
        let n = unsafe {
            syscall::syscall3(
                syscall::SYS_READ,
                fd as u64,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
            )
        };
        if n < 0 {
            // SAFETY: `fd` is an open file descriptor returned by `SYS_OPEN`.
            unsafe {
                let _ = syscall::syscall1(syscall::SYS_CLOSE, fd as u64);
            }
            return false;
        }
        if n == 0 {
            break;
        }
        let got = (n as usize).min(buf.len());
        stream.update(&buf[..got]);
    }
    // SAFETY: `fd` is an open file descriptor returned by `SYS_OPEN`.
    unsafe {
        let _ = syscall::syscall1(syscall::SYS_CLOSE, fd as u64);
    }

    let Some(digest) = stream.finalize_elf64() else {
        return false;
    };

    let mut manifest = PHX03_MANIFEST_LOCK.lock();
    manifest.verify_or_seal_digest(service_name, digest)
}

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[inline]
fn service_poll_delay() {
    let ts = Timespec {
        tv_sec: 0,
        tv_nsec: (POLL_INTERVAL_MS * 1_000_000) as i64,
    };
    // SAFETY: `ts` is a valid stack `Timespec` readable by `SYS_NANOSLEEP`.
    let rc = unsafe {
        syscall::syscall2(
            syscall::SYS_NANOSLEEP,
            &ts as *const Timespec as u64,
            0,
        )
    };
    if rc < 0 {
        // SAFETY: `SYS_SCHED_YIELD` takes no pointer arguments.
        unsafe {
            let _ = syscall::syscall0(syscall::SYS_SCHED_YIELD);
        }
    }
}

#[inline]
pub(crate) fn monotonic_ms() -> u64 {
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid stack `Timespec` writable by `SYS_CLOCK_GETTIME`.
    let rc = unsafe {
        syscall::syscall2(
            syscall::SYS_CLOCK_GETTIME,
            CLOCK_MONOTONIC,
            &mut ts as *mut Timespec as u64,
        )
    };
    if rc != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000)
        .saturating_add((ts.tv_nsec as u64) / 1_000_000)
}

#[inline]
pub(crate) fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let mut wstatus = 0u32;
    // SAFETY: `wstatus` is a valid stack `u32` writable by `SYS_WAIT4(WNOHANG)`.
    let wait_res = unsafe {
        syscall::syscall4(
            syscall::SYS_WAIT4,
            pid as i32 as u64,
            &mut wstatus as *mut u32 as u64,
            syscall::WNOHANG,
            0,
        )
    };
    if wait_res == pid as i64 || wait_res < 0 {
        return false;
    }
    // SAFETY: `SYS_KILL(pid, 0)` performs a read-only liveness check with no pointers.
    unsafe { syscall::syscall2(syscall::SYS_KILL, pid as u64, 0) == 0 }
}

#[inline]
fn endpoint_registered(service_name: &str) -> bool {
    // SAFETY: `service_name` points to readable UTF-8 bytes of length `service_name.len()`.
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_LOOKUP,
            service_name.as_ptr() as u64,
            service_name.len() as u64,
            0,
        )
    };
    rc > 0
}

#[inline]
fn service_ready(service_name: &str, pid: u32) -> bool {
    pid_alive(pid) && endpoint_registered(service_name)
}

#[inline]
pub unsafe fn ipc_ready_now(service_name: &str, pid: u32) -> bool {
    service_ready(service_name, pid)
}

fn poll_until(pid: u32, timeout_ms: u64, mut predicate: impl FnMut() -> bool) -> bool {
    let start_ms = monotonic_ms();
    let mut waited_ms = 0u64;
    loop {
        if predicate() {
            return true;
        }

        if !pid_alive(pid) {
            return false;
        }

        let now_ms = monotonic_ms();
        if start_ms != 0 && now_ms != 0 {
            if now_ms.saturating_sub(start_ms) >= timeout_ms {
                return false;
            }
        } else if waited_ms >= timeout_ms {
            return false;
        }

        service_poll_delay();
        waited_ms = waited_ms.saturating_add(POLL_INTERVAL_MS);
    }
}

#[inline]
fn wait_for_late_ipc_ready(service_name: &str, pid: u32) -> bool {
    poll_until(pid, READY_TIMEOUT_GRACE_MS, || {
        service_ready(service_name, pid)
    })
}

/// Sends `SIGKILL` to `pid` and waits up to 500 ms for kernel reaping via `wait4(WNOHANG)`.
///
/// Returns `true` only once termination is actually observed (`!pid_alive(pid)`),
/// preventing a late-registered endpoint from colliding with an immediate respawn.
pub unsafe fn terminate_timed_out_pid(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    // SAFETY: `SYS_KILL(pid, 9)` sends `SIGKILL` with no pointer arguments.
    unsafe {
        let _ = syscall::syscall2(syscall::SYS_KILL, pid as u64, 9);
    }
    let mut wstatus = 0u32;
    let start_ms = monotonic_ms();
    let mut waited = 0u64;
    while waited < 500 {
        // SAFETY: `wstatus` is a valid stack `u32` writable by `SYS_WAIT4(WNOHANG)`.
        let rc = unsafe {
            syscall::syscall4(
                syscall::SYS_WAIT4,
                pid as i32 as u64,
                &mut wstatus as *mut u32 as u64,
                syscall::WNOHANG,
                0,
            )
        };
        if rc == pid as i64 || rc < 0 || !pid_alive(pid) {
            return true;
        }
        service_poll_delay();
        let now_ms = monotonic_ms();
        if start_ms != 0 && now_ms != 0 {
            waited = now_ms.saturating_sub(start_ms);
        } else {
            waited = waited.saturating_add(POLL_INTERVAL_MS);
        }
    }
    // Second SIGKILL attempt before reporting actual liveness.
    // SAFETY: `SYS_KILL(pid, 9)` takes no pointer arguments.
    unsafe {
        let _ = syscall::syscall2(syscall::SYS_KILL, pid as u64, 9);
    }
    !pid_alive(pid)
}

/// Requests graceful shutdown (`SIGTERM`), polls up to `grace_ms` for exit/reaping,
/// and escalates to `SIGKILL` via `terminate_timed_out_pid` if the child does not exit.
pub unsafe fn stop_pid_gracefully(pid: u32, grace_ms: u64) -> bool {
    if pid == 0 {
        return true;
    }
    // SAFETY: `SYS_KILL(pid, 15)` sends `SIGTERM` with no pointer arguments.
    unsafe {
        let _ = syscall::syscall2(syscall::SYS_KILL, pid as u64, 15);
    }
    let mut wstatus = 0u32;
    let start_ms = monotonic_ms();
    let mut waited = 0u64;
    while waited < grace_ms {
        // SAFETY: `wstatus` is a valid stack `u32` writable by `SYS_WAIT4(WNOHANG)`.
        let rc = unsafe {
            syscall::syscall4(
                syscall::SYS_WAIT4,
                pid as i32 as u64,
                &mut wstatus as *mut u32 as u64,
                syscall::WNOHANG,
                0,
            )
        };
        if rc == pid as i64 || rc < 0 || !pid_alive(pid) {
            return true;
        }
        service_poll_delay();
        let now_ms = monotonic_ms();
        if start_ms != 0 && now_ms != 0 {
            waited = now_ms.saturating_sub(start_ms);
        } else {
            waited = waited.saturating_add(POLL_INTERVAL_MS);
        }
    }
    // SAFETY: caller guarantees `pid` is a child supervised by `init_server`.
    unsafe { terminate_timed_out_pid(pid) }
}

#[inline]
fn owns_interactive_console(service_name: &str) -> bool {
    service_name == "exosh"
}

#[inline]
fn should_quiet_console_after_ready(service_name: &str) -> bool {
    service_name == "tty_server" || owns_interactive_console(service_name)
}

/// Starts a Stratum 1/2 server via `vfork` + `execve`.
///
/// The kernel implements `vfork` as a separate CoW clone and blocks the parent
/// until the child publishes `EXEC_DONE`.
/// Contract upheld: the child only executes `setpgid`, `exo_service_begin` and `execve` (or `_exit`) and
/// never returns from this function.
///
/// Returns the child PID, or `0` if launch fails.
pub unsafe fn spawn_service(service_name: &str, bin_path: &[u8]) -> u32 {
    log::service_status(b"init: start ", service_name, b"\n");
    // SAFETY: `SYS_VFORK` takes no pointer arguments; child immediately executes `setpgid` + `execve`/`_exit`.
    let child_pid = unsafe { syscall::syscall0(syscall::SYS_VFORK) };
    if child_pid < 0 {
        log::service_error(b"init: fork failed ", service_name, child_pid);
        return 0;
    }

    if child_pid == 0 {
        // SAFETY: `SYS_SETPGID(0, 0)` takes no pointer arguments.
        unsafe {
            let _ = syscall::syscall2(syscall::SYS_SETPGID, 0, 0);
        }
        let begun = match service_table::metadata(service_name) {
            // SAFETY: three numbers.
            Some(service) => unsafe {
                let user = u64::from(service.user);
                syscall::syscall3(syscall::SYS_EXO_SERVICE_BEGIN, service.class.into(), user, user)
            },
            None => syscall::EINVAL,
        };
        if begun < 0 {
            log::service_error(b"init-child: identity refused ", service_name, begun);
            // SAFETY: ends the child, without the rights that it would have kept.
            unsafe { syscall::syscall1(syscall::SYS_EXIT_GROUP, 126) };
        }
        // Stratum 1 services do not consume argv/envp. Passing NULL avoids reading
        // from the CoW user stack inherited from PID 1 before `execve` replaces the AS.
        // SAFETY: `bin_path` is a NUL-terminated static path slice.
        let rc = unsafe {
            syscall::syscall3(
                syscall::SYS_EXECVE,
                bin_path.as_ptr() as u64,
                0,
                0,
            )
        };
        if rc < 0 {
            log::service_error(b"init-child: exec failed ", service_name, rc);
            // SAFETY: terminates failed child without returning to parent frame.
            unsafe {
                let _ = syscall::syscall1(syscall::SYS_EXIT, 127);
                let _ = syscall::syscall1(syscall::SYS_EXIT_GROUP, 127);
            }
        }
        loop {
            core::hint::spin_loop();
        }
    }

    if !owns_interactive_console(service_name) {
        log::service_pid(b"init: spawned ", service_name, child_pid as u32);
    }

    child_pid as u32
}

/// Waits until a server is ready to participate in the IPC chain.
///
/// Returns `false` immediately if the child exits before registering its endpoint,
/// avoiding stalling PID 1 for the entire `timeout_ms` window on an early crash.
pub unsafe fn wait_for_ipc_ready(service_name: &str, pid: u32, timeout_ms: u64) -> bool {
    let start_ms = monotonic_ms();
    let mut waited_ms = 0u64;
    loop {
        if service_ready(service_name, pid) {
            return true;
        }
        if !pid_alive(pid) {
            return false;
        }

        let now_ms = monotonic_ms();
        if start_ms != 0 && now_ms != 0 {
            if now_ms.saturating_sub(start_ms) >= timeout_ms {
                return wait_for_late_ipc_ready(service_name, pid);
            }
        } else if waited_ms >= timeout_ms {
            return wait_for_late_ipc_ready(service_name, pid);
        }

        service_poll_delay();
        waited_ms = waited_ms.saturating_add(POLL_INTERVAL_MS);
    }
}

#[inline]
fn service_index_by_name(services: &[Service], name: &str) -> Option<usize> {
    let mut idx = 0usize;
    while idx < services.len() {
        if services[idx].name == name {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

#[inline]
fn dependency_ready_in_wave(services: &[Service], ready_mask: u64, dep: &str) -> bool {
    if dep == "init_server" {
        return true;
    }
    let Some(idx) = service_index_by_name(services, dep) else {
        return false;
    };
    if (ready_mask & (1u64 << idx)) != 0 {
        return true;
    }
    dependency::metadata(dep)
        .map(|meta| !meta.critical && services[idx].is_dead())
        .unwrap_or(false)
}

fn can_start_in_wave(services: &[Service], name: &str, ready_mask: u64) -> bool {
    let Some(meta) = dependency::metadata(name) else {
        return false;
    };
    let optional = meta.requires_optional;
    let mut dep_idx = 0usize;
    while dep_idx < meta.requires.len() {
        let dep = meta.requires[dep_idx];
        let mut satisfied = dependency_ready_in_wave(services, ready_mask, dep);
        if !satisfied {
            let mut optional_idx = 0usize;
            while optional_idx < optional.len() {
                if optional[optional_idx] == dep {
                    satisfied = true;
                    break;
                }
                optional_idx += 1;
            }
        }
        if !satisfied {
            return false;
        }
        dep_idx += 1;
    }
    true
}

fn log_service_graph_timeout(services: &[Service]) {
    log::line(b"init: service graph timeout");
    let mut report_idx = 0usize;
    while report_idx < services.len() {
        if services[report_idx].current_pid() != 0 {
            log::service_pid(
                b"init: service alive ",
                services[report_idx].name,
                services[report_idx].current_pid(),
            );
        } else {
            log::service_status(b"init: service pending ", services[report_idx].name, b"\n");
        }
        report_idx += 1;
    }
}

#[inline]
fn graph_timeout_expired(boot_start: u64) -> bool {
    let now = monotonic_ms();
    boot_start != 0 && now.saturating_sub(boot_start) >= BOOT_PHASE_TIMEOUT_MS
}

#[inline]
fn note_graph_progress(last_progress_ms: &mut u64) {
    let now = monotonic_ms();
    if now != 0 {
        *last_progress_ms = now;
    }
}

/// Starts the canonical Stratum 1/2 chain in dependency waves.
///
/// Seals `PHX-03` BLAKE3 digests of tracked Stratum 1 binaries BEFORE first spawn so
/// subsequent respawns and ExoPhoenix cold recovery enforce genuine boot-time integrity.
pub unsafe fn boot_services(services: &[Service]) -> usize {
    let mut last_progress_ms = monotonic_ms();
    let mut ready_mask = 0u64;
    let mut fallback_wait_ms = [0u64; service_table::SERVICE_COUNT];

    loop {
        if graph_timeout_expired(last_progress_ms) {
            log_service_graph_timeout(services);
            break;
        }

        let mut launched = false;
        let mut idx = 0usize;
        while idx < services.len() {
            if (ready_mask & (1u64 << idx)) != 0 {
                idx += 1;
                continue;
            }
            let service = &services[idx];
            if service.current_pid() != 0 {
                idx += 1;
                continue;
            }
            if service.is_dead() {
                idx += 1;
                continue;
            }
            if !can_start_in_wave(services, service.name, ready_mask) {
                idx += 1;
                continue;
            }

            if Phx03Manifest::is_tracked(service.name) {
                // SAFETY: `service.bin_path` is a NUL-terminated static path slice.
                if !unsafe { verify_binary_integrity(service.name, service.bin_path) } {
                    log::service_status(b"init: phx03 seal failed ", service.name, b"\n");
                    service.mark_dead();
                    idx += 1;
                    continue;
                }
            }

            // SAFETY: `service.bin_path` is a NUL-terminated static path slice.
            let pid = unsafe { spawn_service(service.name, service.bin_path) };
            if pid == 0 {
                idx += 1;
                continue;
            }

            service.set_pid(pid);
            if idx < fallback_wait_ms.len() {
                fallback_wait_ms[idx] = 0;
            }
            note_graph_progress(&mut last_progress_ms);
            launched = true;
            idx += 1;
        }

        let mut pending;
        let mut readiness_changed = false;
        loop {
            if graph_timeout_expired(last_progress_ms) {
                log_service_graph_timeout(services);
                return service_manager::running_count(services);
            }

            pending = false;
            let mut settled = false;
            idx = 0;
            while idx < services.len() {
                let service = &services[idx];
                if (ready_mask & (1u64 << idx)) != 0 {
                    idx += 1;
                    continue;
                }

                let pid = service.current_pid();
                if pid == 0 {
                    idx += 1;
                    continue;
                }

                if service_ready(service.name, pid) {
                    ready_mask |= 1u64 << idx;
                    service.mark_ready();
                    if should_quiet_console_after_ready(service.name) {
                        log::set_console_quiet(true);
                    }
                    log::service_pid(b"init: ready ", service.name, pid);
                    settled = true;
                    readiness_changed = true;
                    note_graph_progress(&mut last_progress_ms);
                    idx += 1;
                    continue;
                }

                if !pid_alive(pid) {
                    log::service_status(b"init: exited ", service.name, b"\n");
                    service.mark_dead();
                    settled = true;
                    readiness_changed = true;
                    note_graph_progress(&mut last_progress_ms);
                    idx += 1;
                    continue;
                }

                let spawn_ms = service
                    .spawn_time_ms
                    .load(core::sync::atomic::Ordering::Acquire);
                let now_ms = monotonic_ms();
                let timeout_ms = dependency::ready_timeout_ms(service.name);
                let timed_out = if spawn_ms != 0 && now_ms != 0 {
                    now_ms.saturating_sub(spawn_ms) >= timeout_ms
                } else {
                    idx < fallback_wait_ms.len() && fallback_wait_ms[idx] >= timeout_ms
                };
                if timed_out {
                    if wait_for_late_ipc_ready(service.name, pid) {
                        ready_mask |= 1u64 << idx;
                        service.mark_ready();
                        if should_quiet_console_after_ready(service.name) {
                            log::set_console_quiet(true);
                        }
                        log::service_pid(b"init: ready ", service.name, pid);
                        settled = true;
                        readiness_changed = true;
                        note_graph_progress(&mut last_progress_ms);
                        idx += 1;
                        continue;
                    }

                    log::service_status(b"init: timeout ", service.name, b"\n");
                    // SAFETY: `pid` is a child supervised by `init_server`.
                    if unsafe { terminate_timed_out_pid(pid) } {
                        service.mark_dead();
                        settled = true;
                        readiness_changed = true;
                        note_graph_progress(&mut last_progress_ms);
                    } else {
                        pending = true;
                    }
                    idx += 1;
                    continue;
                }

                pending = true;
                idx += 1;
            }

            if !pending {
                break;
            }
            if settled {
                break;
            }
            let mut wait_idx = 0usize;
            while wait_idx < services.len() && wait_idx < fallback_wait_ms.len() {
                if (ready_mask & (1u64 << wait_idx)) == 0 && services[wait_idx].current_pid() != 0 {
                    fallback_wait_ms[wait_idx] =
                        fallback_wait_ms[wait_idx].saturating_add(POLL_INTERVAL_MS);
                }
                wait_idx += 1;
            }
            service_poll_delay();
        }

        if !launched && !readiness_changed {
            break;
        }
    }

    service_manager::running_count(services)
}
