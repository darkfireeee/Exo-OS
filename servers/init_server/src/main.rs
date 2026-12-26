#![no_std]
#![no_main]

//! # init_server — PID 1, Stratum 1 Service Supervisor
//!
//! Root userspace process:
//! 1. Validates kernel-provided `BootInfo`, registers endpoint `1`, installs `SIGCHLD`/`SIGTERM`.
//! 2. Seals `PHX-03` BLAKE3 digests of Stratum 1 binaries at boot time before spawning them.
//! 3. Boots the canonical 20-service dependency graph in parallel waves.
//! 4. Supervises all services: non-blocking zombie reaping, 3-strike watchdog, genuine
//!    exponential backoff (`2 -> 4 -> 8 -> 16 -> 32`), dead-PID unregistration in `ipc_router`,
//!    graceful stop/restart (`SIGTERM` -> `SIGKILL`), ExoPhoenix cold respawn, and clean shutdown.

pub(crate) use exo_init_server::{
    boot_info, dependency, isolation, phx03, protocol, service_manager, service_table, supervisor,
    watchdog, Service,
};
pub(crate) use exo_syscall_abi as syscall;

mod places;
mod boot_sequence;
mod console;
mod log;
mod sigchld_handler;

const IPC_ROUTER_ENDPOINT: u64 = 2;
const IPC_ROUTER_MSG_UNREGISTER: u32 = 4;
const STOP_GRACE_MS: u64 = 500;
const GLOBAL_BOOT_TIMEOUT_MS: u64 = 180_000;

type ServiceWatchdog = watchdog::InitWatchdog<{ service_table::SERVICE_COUNT }>;

// Canonical Stratum 1/2 sequence constructed directly from `CANONICAL_SERVICES`
// (zero possibility of name/path/order drift).
static SERVICES: [Service; service_table::SERVICE_COUNT] = [
    Service::new(service_table::CANONICAL_SERVICES[0].name, service_table::CANONICAL_SERVICES[0].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[1].name, service_table::CANONICAL_SERVICES[1].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[2].name, service_table::CANONICAL_SERVICES[2].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[3].name, service_table::CANONICAL_SERVICES[3].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[4].name, service_table::CANONICAL_SERVICES[4].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[5].name, service_table::CANONICAL_SERVICES[5].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[6].name, service_table::CANONICAL_SERVICES[6].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[7].name, service_table::CANONICAL_SERVICES[7].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[8].name, service_table::CANONICAL_SERVICES[8].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[9].name, service_table::CANONICAL_SERVICES[9].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[10].name, service_table::CANONICAL_SERVICES[10].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[11].name, service_table::CANONICAL_SERVICES[11].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[12].name, service_table::CANONICAL_SERVICES[12].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[13].name, service_table::CANONICAL_SERVICES[13].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[14].name, service_table::CANONICAL_SERVICES[14].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[15].name, service_table::CANONICAL_SERVICES[15].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[16].name, service_table::CANONICAL_SERVICES[16].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[17].name, service_table::CANONICAL_SERVICES[17].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[18].name, service_table::CANONICAL_SERVICES[18].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[19].name, service_table::CANONICAL_SERVICES[19].bin_path),
    Service::new(service_table::CANONICAL_SERVICES[20].name, service_table::CANONICAL_SERVICES[20].bin_path),
];

#[inline(always)]
fn halt_forever() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Ends the servers, last started first, then has the kernel save every file and stop the machine.
/// If the kernel refuses, this returns and the supervision loop starts the servers again.
fn stop_machine(stop: sigchld_handler::Stop, service_watchdog: &mut ServiceWatchdog) {
    let command = match stop {
        sigchld_handler::Stop::PowerOff => syscall::RB_POWER_OFF,
        sigchld_handler::Stop::Restart => syscall::RB_AUTOBOOT,
    };
    log::line(match stop {
        sigchld_handler::Stop::PowerOff => b"init_server: the machine stops",
        sigchld_handler::Stop::Restart => b"init_server: the machine restarts",
    });
    // The files of sticks go through a server: they are saved while it still runs. If one fails, the others
    // are saved all the same, and the kernel saves its own files below.
    // SAFETY: no argument.
    unsafe { syscall::syscall0(syscall::SYS_SYNC) };
    for service in SERVICES.iter().rev() {
        kill_service(service.current_pid(), 15);
    }
    // SAFETY: non-blocking reap of the children that have ended.
    unsafe {
        reap_children(service_watchdog);
    }
    // SAFETY: `SYS_REBOOT` takes only integers.
    let rc = unsafe {
        syscall::syscall4(syscall::SYS_REBOOT, syscall::LINUX_REBOOT_MAGIC1, syscall::LINUX_REBOOT_MAGIC2, command, 0)
    };
    log::service_error(b"init: the machine does not stop ", "reboot", rc);
}

/// Sends a non-blocking, zero-reply `IPC_MSG_UNREGISTER(dead_pid)` notification to `ipc_router`
/// so dead endpoints, routes, quarantine counters, and load-balancer slots are immediately purged.
///
/// Uses a 4-byte payload (omitting optional `reply_endpoint`) so `ipc_router` never sends a
/// reply back into `init_server`'s PID 1 control-plane mailbox.
fn notify_ipc_router_unregister(dead_pid: u32, service_name: &str) {
    if dead_pid <= 2 || service_name == "ipc_router" {
        return;
    }
    let mut msg = [0u8; syscall::IPC_HEADER_SIZE + 4];
    msg[0..4].copy_from_slice(&1u32.to_le_bytes());
    msg[4..8].copy_from_slice(&IPC_ROUTER_MSG_UNREGISTER.to_le_bytes());
    msg[8..12].copy_from_slice(&dead_pid.to_le_bytes());
    // SAFETY: `msg` is a valid 12-byte stack buffer; `ipc_send_timeout_flags(0)` is nowait.
    unsafe {
        let _ = syscall::syscall6(
            syscall::SYS_IPC_SEND,
            IPC_ROUTER_ENDPOINT,
            msg.as_ptr() as u64,
            msg.len() as u64,
            syscall::ipc_send_timeout_flags(0),
            0,
            0,
        );
    }
}

/// Reaps all zombie children (`WNOHANG`), updates the service table, and notifies `ipc_router`.
unsafe fn reap_children(service_watchdog: &mut ServiceWatchdog) {
    loop {
        let mut wstatus: u32 = 0;
        // SAFETY: `wstatus` is a valid stack `u32` writable by `SYS_WAIT4(-1, WNOHANG)`.
        let pid = unsafe {
            syscall::syscall4(
                syscall::SYS_WAIT4,
                u64::MAX,
                &mut wstatus as *mut u32 as u64,
                syscall::WNOHANG,
                0,
            )
        } as i32;

        if pid <= 0 {
            break;
        }

        let dead_pid = pid as u32;
        console::note_child_exit(dead_pid, wstatus);
        if let Some(idx) = supervisor::note_child_exit(&SERVICES, dead_pid) {
            service_watchdog.observe_stop(idx);
            notify_ipc_router_unregister(dead_pid, SERVICES[idx].name);
        }
    }
}

#[inline]
fn kill_service(pid: u32, signal: u64) {
    if pid == 0 {
        return;
    }
    // SAFETY: `SYS_KILL` takes no pointer arguments.
    unsafe {
        let _ = syscall::syscall2(syscall::SYS_KILL, pid as u64, signal);
    }
}

fn play_boot_chime() {
    let req = syscall::AudioRequest {
        sender_pid: 1,
        msg_type: syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND,
        reply_endpoint: 0,
        a: syscall::AUDIO_SOUND_BOOT_COMPLETE,
        b: 0,
        _reserved: [0; 16],
    };
    // SAFETY: `req` is a valid stack `AudioRequest`; `ipc_send_timeout_flags(0)` is nowait.
    unsafe {
        let _ = syscall::syscall6(
            syscall::SYS_IPC_SEND,
            syscall::AUDIO_SERVER_ENDPOINT,
            &req as *const syscall::AudioRequest as u64,
            core::mem::size_of::<syscall::AudioRequest>() as u64,
            syscall::ipc_send_timeout_flags(0),
            0,
            0,
        );
    }
}

fn start_service(idx: usize, service_watchdog: &mut ServiceWatchdog) -> i64 {
    let service = &SERVICES[idx];
    if service.current_pid() != 0 {
        return service.current_pid() as i64;
    }
    service.enable();
    if !supervisor::can_start(&SERVICES, service.name) {
        return syscall::EAGAIN;
    }

    if phx03::Phx03Manifest::is_tracked(service.name) {
        // SAFETY: `service.bin_path` is a NUL-terminated static path slice.
        if !unsafe { boot_sequence::verify_binary_integrity(service.name, service.bin_path) } {
            log::service_status(b"init: phx03 tamper blocked ", service.name, b"\n");
            service.mark_dead();
            return syscall::EACCES;
        }
    }

    // SAFETY: `service.bin_path` is a NUL-terminated static path slice.
    let pid = unsafe { boot_sequence::spawn_service(service.name, service.bin_path) };
    if pid == 0 {
        return syscall::EIO;
    }

    service.set_pid(pid);
    service_watchdog.observe_spawn(idx);
    // SAFETY: `pid` was just spawned as a supervised child of `init_server`.
    if unsafe {
        boot_sequence::wait_for_ipc_ready(
            service.name,
            pid,
            dependency::ready_timeout_ms(service.name),
        )
    } {
        service.mark_ready();
        pid as i64
    } else {
        // SAFETY: `pid` is a child supervised by `init_server`.
        if unsafe { boot_sequence::terminate_timed_out_pid(pid) } {
            service.mark_dead();
            service_watchdog.observe_stop(idx);
            notify_ipc_router_unregister(pid, service.name);
        }
        syscall::ETIMEDOUT
    }
}

fn stop_service(idx: usize, service_watchdog: &mut ServiceWatchdog) -> i64 {
    let svc = &SERVICES[idx];
    let pid = svc.current_pid();
    if pid != 0 {
        // SAFETY: `pid` is a child supervised by `init_server`; waits for exit before marking disabled.
        let _ = unsafe { boot_sequence::stop_pid_gracefully(pid, STOP_GRACE_MS) };
        notify_ipc_router_unregister(pid, svc.name);
    }
    svc.disable();
    service_watchdog.observe_stop(idx);
    0
}

fn restart_service(idx: usize, service_watchdog: &mut ServiceWatchdog) -> i64 {
    let _ = stop_service(idx, service_watchdog);
    start_service(idx, service_watchdog)
}

fn refresh_service_readiness(idx: usize) {
    let service = &SERVICES[idx];
    let pid = service.current_pid();
    // SAFETY: `pid` is non-zero and supervised by `init_server`.
    if pid != 0 && !service.is_ready() && unsafe { boot_sequence::ipc_ready_now(service.name, pid) }
    {
        service.mark_ready();
        log::service_pid(b"init: ready ", service.name, pid);
    }
}

fn cold_respawn_wave(
    names: &[&str],
    budget_ms: u64,
    service_watchdog: &mut ServiceWatchdog,
) -> (u32, u32, u32) {
    let mut spawned_indices = [usize::MAX; 4];
    let mut spawned_count = 0usize;

    // 1. Spawn all members of this wave in parallel (vfork + execve) after PHX-03 check.
    let mut n_idx = 0usize;
    while n_idx < names.len() {
        let name = names[n_idx];
        if let Some(idx) = service_table::runtime_index_by_name(&SERVICES, name.as_bytes()) {
            let svc = &SERVICES[idx];
            // SAFETY: `svc.bin_path` is a NUL-terminated static path slice.
            if unsafe { boot_sequence::verify_binary_integrity(svc.name, svc.bin_path) } {
                svc.enable();
                // SAFETY: `svc.bin_path` is a NUL-terminated static path slice.
                let pid = unsafe { boot_sequence::spawn_service(svc.name, svc.bin_path) };
                if pid != 0 {
                    svc.set_pid(pid);
                    service_watchdog.observe_spawn(idx);
                    if spawned_count < spawned_indices.len() {
                        spawned_indices[spawned_count] = idx;
                        spawned_count += 1;
                    }
                }
            }
        }
        n_idx += 1;
    }

    // 2. Poll all spawned wave members in parallel until ready or budget expires.
    let start_ms = boot_sequence::monotonic_ms();
    let mut ready_count: u32;
    let mut waited_ms = 0u64;
    loop {
        ready_count = 0;
        let mut s = 0usize;
        while s < spawned_count {
            let idx = spawned_indices[s];
            let svc = &SERVICES[idx];
            let pid = svc.current_pid();
            if svc.is_ready() {
                ready_count += 1;
            } else if pid != 0
                // SAFETY: `pid` is non-zero and supervised by `init_server`.
                && unsafe { boot_sequence::ipc_ready_now(svc.name, pid) }
            {
                svc.mark_ready();
                ready_count += 1;
            }
            s += 1;
        }
        if ready_count as usize == spawned_count {
            break;
        }
        let now_ms = boot_sequence::monotonic_ms();
        if start_ms != 0 && now_ms != 0 {
            if now_ms.saturating_sub(start_ms) >= budget_ms {
                break;
            }
        } else if waited_ms >= budget_ms {
            break;
        }
        // SAFETY: `SYS_SCHED_YIELD` takes no pointer arguments.
        unsafe {
            let _ = syscall::syscall0(syscall::SYS_SCHED_YIELD);
        }
        waited_ms = waited_ms.saturating_add(1);
    }

    let first_pid = if spawned_count > 0 {
        SERVICES[spawned_indices[0]].current_pid()
    } else {
        0
    };
    let second_pid = if spawned_count > 1 {
        SERVICES[spawned_indices[1]].current_pid()
    } else {
        0
    };
    (ready_count, first_pid, second_pid)
}

fn execute_cold_respawn_phoenix(service_watchdog: &mut ServiceWatchdog) -> protocol::InitReply {
    const STRATE1_KILL_TARGETS: &[&str] = &[
        "crypto_server",
        "memory_server",
        "vfs_server",
        "device_server",
    ];
    const STRATE2_KILL_TARGETS: &[&str] = &[
        "network_server",
        "scheduler_server",
        "exo_compositor",
    ];

    // 1. Destructive phase: real SIGKILL + reap of Stratum 1 & Stratum 2 targets.
    let mut k = 0usize;
    while k < STRATE1_KILL_TARGETS.len() {
        if let Some(idx) =
            service_table::runtime_index_by_name(&SERVICES, STRATE1_KILL_TARGETS[k].as_bytes())
        {
            let pid = SERVICES[idx].current_pid();
            if pid != 0 {
                // SAFETY: `pid` is a child supervised by `init_server`.
                let _ = unsafe { boot_sequence::terminate_timed_out_pid(pid) };
                SERVICES[idx].mark_dead();
                SERVICES[idx].clear_restart_backoff();
                service_watchdog.observe_stop(idx);
                notify_ipc_router_unregister(pid, SERVICES[idx].name);
            }
        }
        k += 1;
    }
    let mut k2 = 0usize;
    while k2 < STRATE2_KILL_TARGETS.len() {
        if let Some(idx) =
            service_table::runtime_index_by_name(&SERVICES, STRATE2_KILL_TARGETS[k2].as_bytes())
        {
            let pid = SERVICES[idx].current_pid();
            if pid != 0 {
                kill_service(pid, 9);
                SERVICES[idx].mark_dead();
                SERVICES[idx].clear_restart_backoff();
                service_watchdog.observe_stop(idx);
                notify_ipc_router_unregister(pid, SERVICES[idx].name);
            }
        }
        k2 += 1;
    }
    // SAFETY: reaps all terminated children with `WNOHANG`.
    unsafe {
        reap_children(service_watchdog);
    }

    // 2. Wave R0 (parallel): crypto_server + memory_server (ipc_router verified alive / SRV-05).
    let (r0_ready, crypto_pid, mem_pid) =
        cold_respawn_wave(&["crypto_server", "memory_server"], 2500, service_watchdog);

    // 3. Wave R1 (parallel): vfs_server + device_server (fb_server channel verified alive).
    let (r1_ready, vfs_pid, dev_pid) =
        cold_respawn_wave(&["vfs_server", "device_server"], 2500, service_watchdog);

    // 4. Wave R2: PHX-03 BLAKE3 verification against boot-sealed digests of init_server,
    //    ipc_router, and fb_server.
    // SAFETY: all paths are NUL-terminated static byte slices.
    let phx03_ok = unsafe {
        boot_sequence::verify_binary_integrity("init_server", service_table::INIT_SERVER_BIN)
            && boot_sequence::verify_binary_integrity("ipc_router", service_table::IPC_ROUTER_BIN)
            && boot_sequence::verify_binary_integrity("fb_server", service_table::FB_SERVER_BIN)
    };

    let mut reply = protocol::InitReply::ok();
    let total_respawned = r0_ready.saturating_add(r1_ready);
    reply.data[0..4].copy_from_slice(&total_respawned.to_le_bytes());
    reply.data[4..8].copy_from_slice(&crypto_pid.to_le_bytes());
    reply.data[8..12].copy_from_slice(&mem_pid.to_le_bytes());
    reply.data[12..16].copy_from_slice(&vfs_pid.to_le_bytes());
    reply.data[16..20].copy_from_slice(&dev_pid.to_le_bytes());
    reply.data[20..24].copy_from_slice(&(if phx03_ok { 1u32 } else { 0u32 }).to_le_bytes());
    reply
}

fn spawn_strate2_async_after_reply(service_watchdog: &mut ServiceWatchdog) {
    const STRATE2_RESPAWN: &[&str] = &["network_server", "scheduler_server", "exo_compositor"];
    // SAFETY: reaps exited Stratum 2 children with `WNOHANG`.
    unsafe {
        reap_children(service_watchdog);
    }
    let mut i = 0usize;
    while i < STRATE2_RESPAWN.len() {
        if let Some(idx) =
            service_table::runtime_index_by_name(&SERVICES, STRATE2_RESPAWN[i].as_bytes())
        {
            let svc = &SERVICES[idx];
            if svc.current_pid() == 0 && !svc.is_disabled() {
                svc.enable();
                // SAFETY: `svc.bin_path` is a NUL-terminated static path slice.
                let pid = unsafe { boot_sequence::spawn_service(svc.name, svc.bin_path) };
                if pid != 0 {
                    svc.set_pid(pid);
                    service_watchdog.observe_spawn(idx);
                }
            }
        }
        i += 1;
    }
}

/// What a client wrote, but for the token that the kernel has checked.
fn without_token(payload: &[u8]) -> &[u8] {
    &payload[..payload.len().min(syscall::TOKEN_MESSAGE_SIZE)]
}

fn handle_control_plane(service_watchdog: &mut ServiceWatchdog) {
    let mut request = protocol::InitRequest::zeroed();
    let mut async_strate2_after_reply = false;
    let mut override_reply_ep: u64 = 0;

    let payload_len = match protocol::recv_request(&mut request) {
        Ok(Some(len)) => len,
        Ok(None) | Err(_) => return,
    };
    let payload = &request.payload[..payload_len];
    let sender_pid = request.sender_pid;
    let sender_class = if sender_pid > 1 {
        syscall::peer_service_class(sender_pid)
    } else {
        syscall::SVC_INIT_SERVER
    };
    let sender_restrictions = if sender_pid > 1 {
        syscall::peer_restrictions(sender_pid)
    } else {
        0
    };

    let reply = match protocol::authorize_request(
        sender_pid,
        sender_class,
        sender_restrictions,
        request.msg_type,
    ) {
        Err(errno) => protocol::InitReply::error(errno),
        Ok(()) => match request.msg_type {
            protocol::INIT_MSG_HEARTBEAT => {
                // SAFETY: `SYS_GETPID` takes no pointer arguments.
                let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
                if pid < 0 {
                    protocol::InitReply::error(pid)
                } else {
                    protocol::heartbeat_reply(
                        pid as u32,
                        service_manager::running_count(&SERVICES) as u32,
                        supervisor::running_mask(&SERVICES),
                    )
                }
            }
            protocol::INIT_MSG_STATUS => {
                match protocol::read_service_name(payload)
                    .and_then(|service_name| supervisor::runtime_index_by_name(&SERVICES, service_name))
                {
                    Some(idx) => protocol::status_reply(
                        idx as u32,
                        SERVICES[idx].current_pid(),
                        supervisor::restart_delay_ticks(&SERVICES[idx]),
                        SERVICES[idx].current_pid() != 0,
                        dependency::is_critical(SERVICES[idx].name),
                    ),
                    None => protocol::InitReply::error(syscall::ENOENT),
                }
            }
            protocol::INIT_MSG_START => {
                match protocol::read_service_name(payload)
                    .and_then(|service_name| supervisor::runtime_index_by_name(&SERVICES, service_name))
                {
                    Some(idx) => {
                        let rc = start_service(idx, service_watchdog);
                        if rc < 0 {
                            protocol::InitReply::error(rc)
                        } else {
                            protocol::lifecycle_reply(
                                rc as u32,
                                supervisor::running_mask(&SERVICES),
                            )
                        }
                    }
                    None => protocol::InitReply::error(syscall::ENOENT),
                }
            }
            protocol::INIT_MSG_STOP => {
                match protocol::read_service_name(payload)
                    .and_then(|service_name| supervisor::runtime_index_by_name(&SERVICES, service_name))
                {
                    Some(idx) => {
                        let rc = stop_service(idx, service_watchdog);
                        if rc < 0 {
                            protocol::InitReply::error(rc)
                        } else {
                            protocol::lifecycle_reply(0, supervisor::running_mask(&SERVICES))
                        }
                    }
                    None => protocol::InitReply::error(syscall::ENOENT),
                }
            }
            protocol::INIT_MSG_RESTART => {
                match protocol::read_service_name(payload)
                    .and_then(|service_name| supervisor::runtime_index_by_name(&SERVICES, service_name))
                {
                    Some(idx) => {
                        let rc = restart_service(idx, service_watchdog);
                        if rc < 0 {
                            protocol::InitReply::error(rc)
                        } else {
                            protocol::lifecycle_reply(
                                rc as u32,
                                supervisor::running_mask(&SERVICES),
                            )
                        }
                    }
                    None => protocol::InitReply::error(syscall::ENOENT),
                }
            }
            protocol::INIT_MSG_CHILD_DIED => match protocol::read_u32(payload, 0) {
                Ok(pid) => {
                    let _ = protocol::read_i32(payload, 4);
                    if let Some(idx) = supervisor::note_child_exit(&SERVICES, pid) {
                        service_watchdog.observe_stop(idx);
                        notify_ipc_router_unregister(pid, SERVICES[idx].name);
                    }
                    protocol::lifecycle_reply(pid, supervisor::running_mask(&SERVICES))
                }
                Err(err) => protocol::InitReply::error(err),
            },
            protocol::INIT_MSG_PREPARE_ISOLATION => isolation::prepare_isolation_reply(&SERVICES),
            protocol::INIT_MSG_RELAUNCH_STRATE2 => {
                let scheduled = supervisor::schedule_strate2_async_relaunch(&SERVICES);
                if supervisor::all_strate2_ready(&SERVICES) {
                    log::line(b"init_server: strate2 converged (t6)");
                }
                protocol::lifecycle_reply(scheduled, supervisor::running_mask(&SERVICES))
            }
            protocol::INIT_MSG_COLD_RESPAWN_PHOENIX => {
                if sender_pid == 0 {
                    match protocol::read_u64(payload, 0) {
                        Ok(ep) => override_reply_ep = ep,
                        Err(err) => {
                            return {
                                let _ = err;
                            };
                        }
                    }
                }
                async_strate2_after_reply = true;
                execute_cold_respawn_phoenix(service_watchdog)
            }
            protocol::INIT_MSG_ADMIN_SET => match console::set_password(without_token(payload)) {
                0 => protocol::InitReply::ok(),
                error => protocol::InitReply::error(error),
            },
            protocol::INIT_MSG_UNLOCK => match console::may_open(without_token(payload)) {
                0 => protocol::InitReply::ok(),
                error => protocol::InitReply::error(error),
            },
            protocol::INIT_MSG_ADMIN_RUN => match console::run(without_token(payload), sender_pid) {
                console::Answer::Later => return,
                console::Answer::Now(error) => protocol::InitReply::error(error),
                console::Answer::Restart(name) => match supervisor::runtime_index_by_name(&SERVICES, name) {
                    // The shell that asks would not be there for the answer.
                    Some(idx) if SERVICES[idx].name != "exosh" => match restart_service(idx, service_watchdog) {
                        error @ ..0 => protocol::InitReply::error(error),
                        _ => protocol::InitReply::ok(),
                    },
                    _ => protocol::InitReply::error(syscall::ESRCH),
                },
                console::Answer::Release(pid, is_for_ever) => match console::release(pid, is_for_ever) {
                    0 => protocol::InitReply::ok(),
                    error => protocol::InitReply::error(error),
                },
            },
            protocol::INIT_MSG_POWER_ACTION => {
                let stop = match payload.first() {
                    Some(1) => Some(sigchld_handler::Stop::Restart),
                    Some(2) => Some(sigchld_handler::Stop::PowerOff),
                    _ => None,
                };
                match stop {
                    Some(stop) => {
                        sigchld_handler::request_stop(stop);
                        protocol::InitReply::ok()
                    }
                    None => protocol::InitReply::error(syscall::EINVAL),
                }
            }
            _ => protocol::InitReply::error(syscall::EINVAL),
        },
    };

    if override_reply_ep != 0 {
        let _ = protocol::send_reply_endpoint(override_reply_ep, &reply);
    } else if sender_pid != 0 {
        let _ = protocol::send_reply(sender_pid, &reply);
    }

    if async_strate2_after_reply {
        // Relaunch Stratum 2 asynchronously strictly AFTER replying (outside SLA window).
        spawn_strate2_async_after_reply(service_watchdog);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Entry point
// ─────────────────────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn _start(boot_info_virt: usize) -> ! {
    log::line(b"init_server: PID1 online");

    // SAFETY: kernel passes either `0` or the virtual address of a mapped read-only `BootInfo`.
    let boot_info = unsafe { boot_info::BootInfo::from_virt(boot_info_virt) };
    if let Some(info) = boot_info {
        if !info.validate() {
            log::line(b"init_server: invalid boot info");
            halt_forever();
        }
    }

    let mut service_watchdog = ServiceWatchdog::new();

    log::line(b"init_server: registering control endpoint");
    if !protocol::register_endpoint() {
        log::line(b"init_server: control endpoint registration failed");
    }
    // SAFETY: installs PID 1 signal handlers for `SIGCHLD` and `SIGTERM`.
    unsafe {
        sigchld_handler::install_handlers();
    }

    // Seal init_server's own ELF64 BLAKE3 digest at boot time for PHX-03 Wave R2 verification.
    // SAFETY: `INIT_SERVER_BIN` is a NUL-terminated static path slice.
    if !unsafe { boot_sequence::verify_binary_integrity("init_server", service_table::INIT_SERVER_BIN) }
    {
        log::line(b"init_server: warning phx03 self-seal failed");
    }

    places::prepare();

    // ── 2. Start all services in dependency waves ─────────────────────────────
    log::line(b"init_server: starting service graph");
    let boot_global_start_ms = boot_sequence::monotonic_ms();
    // SAFETY: launches and supervises the canonical Stratum 1/2 service table.
    let _ = unsafe { boot_sequence::boot_services(&SERVICES) };
    let boot_elapsed = boot_sequence::monotonic_ms().saturating_sub(boot_global_start_ms);
    if boot_elapsed > GLOBAL_BOOT_TIMEOUT_MS {
        log::line(b"init_server: BOOT GLOBAL TIMEOUT -- entering degraded supervision mode");
    }
    let mut idx = 0usize;
    while idx < SERVICES.len() {
        if SERVICES[idx].current_pid() != 0 {
            service_watchdog.observe_spawn(idx);
        }
        idx += 1;
    }
    log::line(b"init_server: service graph booted");

    // Play startup chime (silent fallback if audio_server is absent).
    play_boot_chime();

    // ── 3. Supervision loop ───────────────────────────────────────────────────
    loop {
        if let Some(stop) = sigchld_handler::take_stop() {
            stop_machine(stop, &mut service_watchdog);
        }

        // Clear coalesced SIGCHLD flag and unconditionally drain non-blocking zombies so
        // no exited child is ever missed even across signal coalescing.
        let _ = sigchld_handler::take_sigchld();
        // SAFETY: non-blocking `wait4(-1, WNOHANG)` reap loop.
        unsafe {
            reap_children(&mut service_watchdog);
        }

        let mut check_idx = 0usize;
        while check_idx < SERVICES.len() {
            refresh_service_readiness(check_idx);
            if !service_watchdog.check(check_idx, &SERVICES[check_idx]) {
                let dead_pid = SERVICES[check_idx].current_pid();
                if dead_pid != 0 {
                    let _ = boot_sequence::pid_alive(dead_pid);
                    notify_ipc_router_unregister(dead_pid, SERVICES[check_idx].name);
                }
                SERVICES[check_idx].mark_dead();
                service_watchdog.observe_stop(check_idx);
            } else {
                SERVICES[check_idx].note_alive();
            }
            check_idx += 1;
        }

        // Restart dead enabled services once their exponential backoff countdown elapses.
        let mut i = 0usize;
        while i < SERVICES.len() {
            if SERVICES[i].current_pid() == 0 {
                if SERVICES[i].is_disabled() {
                    i += 1;
                    continue;
                }
                if !supervisor::can_start(&SERVICES, SERVICES[i].name) {
                    i += 1;
                    continue;
                }
                if SERVICES[i].tick_restart_ready() {
                    let _ = start_service(i, &mut service_watchdog);
                }
            }
            i += 1;
        }

        handle_control_plane(&mut service_watchdog);
    }
}

exo_syscall_abi::init_panic_handler!(b"init_server: panic\n");
