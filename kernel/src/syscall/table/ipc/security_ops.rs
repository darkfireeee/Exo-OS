//! # syscall/table/ipc/security_ops.rs — Handlers for Capabilities, Pledge, and ExoShield Drain

use crate::syscall::table::common::*;
use crate::syscall::numbers::*;
use crate::syscall::validation::{copy_from_user, copy_to_user, check_user_buffer, read_user_path};

/// `exo_cap_create(type, rights, target_pid, token_out_ptr)` -> handle or errno.
pub fn sys_exo_cap_create(
    cap_type: u64,
    rights: u64,
    target: u64,
    token_out_ptr: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_CAP_CREATE);
    if token_out_ptr == 0 {
        return EFAULT;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    let cap_type = match checked_u32_sysarg(cap_type) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let rights = match checked_u32_sysarg(rights) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let target = match checked_u32_sysarg(target) {
        Ok(v) => v,
        Err(e) => return e,
    };

    match crate::security::capability::create(cap_type, rights, target, caller_pid) {
        Ok(token) => {
            let token_bytes = token.to_bytes();
            if copy_to_user(
                token_out_ptr as *mut u8,
                token_bytes.as_ptr(),
                crate::security::capability::CAP_TOKEN_WIRE_SIZE,
            )
            .is_err()
            {
                let _ = crate::security::capability::revoke_handle_by_caller(
                    caller_pid,
                    token.object_id().as_u64() as u32,
                );
                return EFAULT;
            }
            token.object_id().as_u64() as i64
        }
        Err(e) => e.to_kernel_errno() as i64,
    }
}

/// `exo_cap_revoke(handle)`.
pub fn sys_exo_cap_revoke(handle: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXO_CAP_REVOKE);
    let handle = match checked_u32_sysarg(handle) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();

    match crate::security::capability::revoke_handle_by_caller(caller_pid, handle) {
        Ok(_) => 0,
        Err(e) => e.to_kernel_errno() as i64,
    }
}

/// `exo_cap_check(token_ptr, rights, target_pid, expected_type)` -> 0 or errno.
pub fn sys_exo_cap_check(
    token_ptr: u64,
    required_rights: u64,
    target_pid: u64,
    expected_type: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_CAP_CHECK);
    if token_ptr == 0 {
        return EFAULT;
    }

    let mut token_bytes = [0u8; crate::security::capability::CAP_TOKEN_WIRE_SIZE];
    if copy_from_user(
        token_bytes.as_mut_ptr(),
        token_ptr as *const u8,
        token_bytes.len(),
    )
    .is_err()
    {
        return EFAULT;
    }

    let token = match crate::security::capability::CapToken::from_bytes(&token_bytes) {
        Some(token) => token,
        None => return EINVAL,
    };

    let required_rights = match checked_u32_sysarg(required_rights) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let target_pid = match checked_u32_sysarg(target_pid) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 || caller_pid != target_pid {
        return EACCES;
    }
    let expected_type = match checked_u32_sysarg(expected_type) {
        Ok(v) => v,
        Err(e) => return e,
    };

    match crate::security::capability::check_token(
        token,
        required_rights,
        target_pid,
        expected_type,
    ) {
        Ok(_) => 0,
        Err(e) => {
            // T20-001: record unauthorized privileged capability check (e.g. PHOENIX_WAKE_ENTROPY spoof).
            if (required_rights & crate::security::capability::Rights::IPC_MANAGE.bits()) != 0 {
                crate::security::exoledger::exo_ledger_append(
                    crate::security::exoledger::ActionTag::AccessDenied {
                        oid: token.object_id().as_u64(),
                        rights: required_rights,
                    },
                );
            }
            e.to_kernel_errno() as i64
        }
    }
}

/// `exo_pledge(promises, flags, ...)` — **irreversibly** restricts the current
/// process (OpenBSD pledge()-style sandbox, TIER 2.10). `promises` = bitmask of
/// `zero_trust::promises`; unpromised capabilities become zero-trust restrictions
/// enforced at the syscall boundary (see `syscall_restriction_mask` / TIER 1.1).
/// **Monotonic**: only hardens (RULE PLEDGE-01) — re-pledging adds
/// restrictions, never removes any. Init (PID 1) cannot pledge (PLEDGE-03).
///
/// Returns: `0` if applied (or nothing to restrict), `EPERM` if init / PID out of range.
pub fn sys_exo_pledge(promises: u64, flags: u64, a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXO_PLEDGE);
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EPERM;
    }
    // Read-only restriction query (`promises == 0 && flags == 1`) used by `ld-exo.so` (`dlopen` check).
    if promises == 0 && flags == 1 {
        return crate::security::zero_trust::process_restrictions(caller_pid) as i64;
    }
    // FIX-11..FIX-15: Kernel-attested Ring 1 peer identity, zero-trust restriction,
    // and live registered service endpoint owner PID queries.
    // Strictly restricted to PID 1 (`init_server`) and kernel-attested system services.
    if promises == 0 && (2..=5).contains(&flags) {
        let caller_class =
            crate::security::ipc_policy::service_class_of(crate::process::core::pid::Pid(caller_pid));
        if caller_pid != 1 && caller_class == crate::security::ipc_policy::ServiceClass::Unknown {
            return EPERM;
        }
        if flags == 4 {
            return match super::endpoints::ipc_endpoint_owner_pid(a3) {
                Some(owner_pid) if owner_pid != 0 => {
                    #[cfg(not(test))]
                    if !crate::process::is_alive(owner_pid) {
                        return ENOENT;
                    }
                    owner_pid as i64
                }
                _ => ENOENT,
            };
        }
        let target_pid = match checked_u32_sysarg(a3) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if flags == 5 {
            // Its number will serve again, this one never does.
            return crate::process::core::registry::PROCESS_REGISTRY
                .find_by_pid(crate::process::core::pid::Pid(target_pid))
                .filter(|pcb| pcb.state() != crate::process::core::pcb::ProcessState::Zombie)
                .map_or(ENOENT, |pcb| pcb.unique_id as i64);
        }
        if flags == 2 {
            return crate::security::ipc_policy::service_class_of(
                crate::process::core::pid::Pid(target_pid),
            ) as u8 as i64;
        }
        return crate::security::zero_trust::process_restrictions(target_pid) as i64;
    }
    let mut restrictions = crate::security::zero_trust::pledge_promises_to_restrictions(promises);
    if promises != crate::security::zero_trust::promises::UNRESTRICTED {
        restrictions |= crate::security::zero_trust::restriction_flags::PLEDGE_ACTIVE;
    }
    // `flags & 2`: compat confinement forbidding critical Ring 1 IPC endpoints (`exo compat run`).
    if (flags & 0x2) != 0 {
        restrictions |= crate::security::zero_trust::restriction_flags::NO_RING1_CRITICAL_IPC;
    }
    if restrictions == 0 {
        return 0;
    }
    // FIX-07 (RULE PLEDGE-01): record_pledge_restrictions persists base pledge
    // separately from transient quarantine, and rejects init (PID 1) / out of range.
    if crate::security::zero_trust::record_pledge_restrictions(caller_pid, restrictions) {
        0
    } else {
        EPERM
    }
}

/// `exo_shield_drain(buf_ptr, count, ...)` — drains the kernel->exo_shield security
/// event feed (TIER 3.1). **Reserved for the exo_shield server** (gated on its
/// service class) to prevent event leaks to an arbitrary process.
/// Copies at most `min(count, 64)` `ShieldEvent` into `buf_ptr`;
/// returns the drained count (>= 0) or a negative errno.
pub fn sys_exo_shield_drain(
    buf_ptr: u64,
    count: u64,
    cmd_and_pid: u64,
    offset: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_SHIELD_DRAIN);
    use crate::security::{ipc_policy::ServiceClass, shield_feed::{ShieldEvent, SHIELD_EVENT_SIZE}};

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EPERM;
    }
    let class = crate::security::ipc_policy::service_class_of(crate::process::core::pid::Pid(caller_pid));
    if cmd_and_pid >> 32 == 4 {
        use crate::security::{shield_feed::{event_type, parent_of, push_event, severity}};
        let client = cmd_and_pid as u32;
        match class {
            ServiceClass::CryptoServer => push_event(client, event_type::CAPABILITY, severity::HIGH, 0, caller_pid.into(), 0),
            ServiceClass::NetworkServer => push_event(client, event_type::NETWORK, severity::LOW, 0, count, parent_of(client)),
            _ => return EACCES,
        }
        return 0;
    }
    if cmd_and_pid >> 32 == 20 {
        // A file that `exo_shield` has closed to everybody: `init` has asked for the password of the administrator.
        if class != ServiceClass::InitServer {
            return EPERM;
        }
        return match read_user_path(buf_ptr) {
            Ok(path) => crate::security::activity::files::forgive(path.as_bytes(), caller_pid).map_or_else(|error| error.to_errno(), |()| 0),
            Err(error) => error.to_errno(),
        };
    }
    // Only exo_shield drains the feed or issues kernel containment updates.
    if class != crate::security::ipc_policy::ServiceClass::ExoShield {
        return EACCES;
    }

    if cmd_and_pid != 0 {
        let cmd = (cmd_and_pid >> 32) as u32;
        let target_pid = (cmd_and_pid & 0xFFFF_FFFF) as u32;
        let ok = match cmd {
            // A server without rights is a server that is missing: it is stopped, and `init` starts a new one.
            1 if crate::security::service_class_of(crate::process::core::pid::Pid(target_pid)) != crate::security::ServiceClass::Unknown => {
                return EPERM;
            }
            1 => crate::security::zero_trust::quarantine_process(target_pid),
            2 => crate::security::zero_trust::release_process_quarantine(target_pid),
            5 => return crate::security::shield_feed::dropped() as i64,
            7 => {
                use crate::security::activity::{read, Seen, SEEN_SIZE};
                let mut seen = [Seen::default(); 8];
                let wanted = (count as usize).min(seen.len());
                if check_user_buffer(buf_ptr, wanted * SEEN_SIZE, seen.len() * SEEN_SIZE).is_err() {
                    return EFAULT;
                }
                let found = read(&mut seen[..wanted]);
                if copy_to_user(buf_ptr as *mut u8, seen.as_ptr().cast(), found * SEEN_SIZE).is_err() {
                    return EFAULT;
                }
                return found as i64;
            }
            8 => crate::security::activity::looked(target_pid),
            9 => crate::security::activity::pause(target_pid, count as u8),
            10 => crate::security::activity::allow(target_pid),
            11 => {
                use crate::security::activity::files::{next, Offered};
                const SIZE: usize = size_of::<Offered>();
                if count != SIZE as u64 || check_user_buffer(buf_ptr, SIZE, SIZE).is_err() {
                    return EFAULT;
                }
                let Some(file) = next() else { return 0 };
                return if copy_to_user(buf_ptr as *mut u8, (&raw const file).cast(), SIZE).is_ok() { 1 } else { EFAULT };
            }
            12 => {
                const LARGEST_PIECE: usize = 64 << 10;
                let count = (count as usize).min(LARGEST_PIECE);
                if check_user_buffer(buf_ptr, count, LARGEST_PIECE).is_err() {
                    return EFAULT;
                }
                let Some(piece) = crate::security::activity::files::read(target_pid, offset, count) else { return ESRCH };
                return if copy_to_user(buf_ptr as *mut u8, piece.as_ptr(), piece.len()).is_ok() { piece.len() as i64 } else { EFAULT };
            }
            13 => crate::security::activity::files::judged(target_pid, count != 0),
            // The question to a person number `target_pid`. 0: there is none.
            16 => {
                use crate::security::capability::questions::{shown, Shown};
                const SIZE: usize = size_of::<Shown>();
                if count != SIZE as u64 || check_user_buffer(buf_ptr, SIZE, SIZE).is_err() {
                    return EFAULT;
                }
                let Some(question) = shown(target_pid as usize) else { return 0 };
                return if copy_to_user(buf_ptr as *mut u8, (&raw const question).cast(), SIZE).is_ok() { 1 } else { EFAULT };
            }
            17 => crate::security::capability::questions::answer(target_pid, count),
            // The command number `target_pid` that waits for a person, and why it was held.
            19 => return crate::security::activity::on_disk::waiting(target_pid as usize).map_or(ESRCH, |(number, why)| i64::from(why) << 32 | i64::from(number)),
            // What a command is: the hash of its program or of its script.
            18 => {
                let Some(code) = crate::security::activity::code_of(target_pid) else { return ESRCH };
                if count != code.len() as u64 || check_user_buffer(buf_ptr, code.len(), code.len()).is_err() || copy_to_user(buf_ptr as *mut u8, code.as_ptr(), code.len()).is_err() {
                    return EFAULT;
                }
                return 0;
            }
            // How many files it has given back, then those that it could not, in two halves.
            15 => return crate::security::activity::end(target_pid).map_or(ESRCH, |given| i64::from(given.back) << 16 | i64::from(given.not)),
            14 => return crate::security::activity::files::ask(target_pid, count as u32).map_or(ESRCH, i64::from),
            // The name of a process, for people.
            6 => {
                let pid = crate::process::core::pid::Pid(target_pid);
                let name = crate::process::core::registry::PROCESS_REGISTRY.find_by_pid(pid).map(|pcb| pcb.name_snapshot());
                let Some(name) = name.or_else(|| crate::security::activity::name_of(target_pid)) else { return ESRCH };
                let size = name.len().min(count as usize);
                if check_user_buffer(buf_ptr, size, name.len()).is_err() || copy_to_user(buf_ptr as *mut u8, name.as_ptr(), size).is_err() {
                    return EFAULT;
                }
                return size as i64;
            }
            _ => return EINVAL,
        };
        return if ok { 0 } else { EINVAL };
    }

    let count = count as usize;
    if count == 0 {
        return 0;
    }
    // At most 64 events / call (~2.5 KiB) — bounds copy + lock.
    let n = count.min(64);
    let bytes = n * SHIELD_EVENT_SIZE;
    if check_user_buffer(buf_ptr, bytes, 64 * SHIELD_EVENT_SIZE).is_err() {
        return EFAULT;
    }

    let mut events = [ShieldEvent::zero(); 64];
    let peeked = crate::security::shield_feed::peek(&mut events[..n]);
    if peeked == 0 {
        return 0;
    }
    let copy_bytes = peeked * SHIELD_EVENT_SIZE;
    if copy_to_user(buf_ptr as *mut u8, events.as_ptr() as *const u8, copy_bytes).is_err() {
        return EFAULT;
    }
    crate::security::shield_feed::advance(peeked);
    peeked as i64
}

#[cfg(test)]
mod capability_syscall_arg_tests {
    use super::*;

    #[test]
    fn checked_u32_sysarg_accepts_full_u32_range() {
        assert_eq!(checked_u32_sysarg(0), Ok(0));
        assert_eq!(checked_u32_sysarg(u32::MAX as u64), Ok(u32::MAX));
    }

    #[test]
    fn checked_u32_sysarg_rejects_high_bits_in_syscall_abi() {
        assert_eq!(checked_u32_sysarg(u32::MAX as u64 + 1), Err(EINVAL));
    }

    #[test]
    fn checked_i32_sysarg_accepts_sign_extended_negative_values() {
        assert_eq!(checked_i32_sysarg(u64::MAX), Ok(-1));
        assert_eq!(checked_i32_sysarg(i32::MIN as i64 as u64), Ok(i32::MIN));
        assert_eq!(checked_i32_sysarg(i32::MAX as u64), Ok(i32::MAX));
    }

    #[test]
    fn checked_i32_sysarg_rejects_non_canonical_positive_high_bits() {
        assert_eq!(checked_i32_sysarg(i32::MAX as u64 + 1), Err(EINVAL));
        assert_eq!(checked_i32_sysarg(0x8000_0000_0000_0000), Err(EINVAL));
    }

    #[test]
    fn checked_usize_sysarg_accepts_native_width() {
        assert_eq!(checked_usize_sysarg(0), Ok(0));
        assert_eq!(checked_usize_sysarg(usize::MAX as u64), Ok(usize::MAX));
    }
}

/// The process that calls, if it is a child of `init` that still runs its code: nobody else speaks for `init`.
fn child_that_still_runs_init() -> Result<&'static crate::process::core::pcb::ProcessControlBlock, i64> {
    use crate::process::core::{pcb::process_flags, pid::Pid, registry::PROCESS_REGISTRY};
    let pcb = PROCESS_REGISTRY.find_by_pid(Pid(current_pid_u32())).ok_or(ESRCH)?;
    let flags = pcb.flags.load(core::sync::atomic::Ordering::Acquire);
    let still_runs_init = flags & process_flags::FORKED != 0 && flags & process_flags::EXEC_DONE == 0;
    if pcb.ppid() == Pid::INIT && still_runs_init { Ok(pcb) } else { Err(EPERM) }
}

/// `exo_place_grant(place, seconds)`: see `security/capability/places.rs`.
pub fn sys_exo_place_grant(place: u64, seconds: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    use crate::security::capability::places;
    stat_inc(SYS_EXO_PLACE_GRANT);
    let pcb = match child_that_still_runs_init() {
        Ok(pcb) => pcb,
        Err(error) => return error,
    };
    match places::Place::from_number(place) {
        Some(place) if seconds != 0 && places::grant(pcb, place, seconds) => 0,
        Some(_) if seconds != 0 => EAGAIN,
        _ => EINVAL,
    }
}

/// `exo_files(operation, path, length, rights)`: see `security/capability/files.rs`. A program can only take rights from itself.
pub fn sys_exo_files(operation: u64, path: u64, length: u64, rights: u64, text: u64, text_length: u64) -> i64 {
    use crate::process::core::{pid::Pid, registry::PROCESS_REGISTRY};
    use crate::security::capability::{files, questions};
    use crate::syscall::fs_bridge;
    const LONGEST: u64 = 4096;
    /// A longer one is no script.
    const LONGEST_SCRIPT: u64 = 4 << 20;
    stat_inc(SYS_EXO_FILES);
    let Some(pcb) = PROCESS_REGISTRY.find_by_pid(Pid(current_pid_u32())) else { return ESRCH };
    let ok = match operation {
        EXO_FILES_BEGIN => files::begin(pcb, rights == EXO_FILES_SILENT),
        EXO_FILES_SEAL => files::seal(pcb),
        EXO_FILES_ADD | EXO_FILES_SCRIPT => {
            if length == 0 || length > LONGEST {
                return EINVAL;
            }
            let Ok(path) = fs_bridge::read_user_bytes(path, length as usize) else { return EFAULT };
            if operation == EXO_FILES_SCRIPT {
                if text_length > LONGEST_SCRIPT {
                    return EINVAL;
                }
                // What the shell has read, and not the file: somebody may have changed it meanwhile.
                let Ok(text) = fs_bridge::read_user_bytes(text, text_length as usize) else { return EFAULT };
                files::is_a_script(pcb, *blake3::hash(&text).as_bytes(), &path)
            } else {
                let there = files::resolved(&path);
                let Some(wanted) = questions::rights_from(rights & !EXO_FILES_ALL) else { return EINVAL };
                match there {
                    Some((path, _)) => files::add(pcb, &path, rights & EXO_FILES_ALL != 0, wanted),
                    None => match files::new_name(&path) {
                        Some(path) => files::add(pcb, &path, false, files::MAKE),
                        None => return ENOENT,
                    },
                }
            }
        }
        _ => return EINVAL,
    };
    if ok { 0 } else { EPERM }
}

/// `exo_service_begin(class, uid, gid)` — the child of `init`, before it starts its program: which service it is going
/// to be, and as which user. `class` 255: none, only the user.
///
/// This is the only way to become a service. The child still runs the code of `init`: nobody else can call this.
pub fn sys_exo_service_begin(class: u64, uid: u64, gid: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    use crate::process::core::pcb::Credentials;
    use crate::security::ipc_policy::{class_has_other_live_owner, ServiceClass};
    use core::sync::atomic::Ordering;
    stat_inc(SYS_EXO_SERVICE_BEGIN);
    let pcb = match child_that_still_runs_init() {
        Ok(pcb) => pcb,
        Err(error) => return error,
    };
    let (Some(class), Ok(uid), Ok(gid)) = (ServiceClass::from_number(class), u32::try_from(uid), u32::try_from(gid)) else {
        return EINVAL;
    };
    if class == ServiceClass::InitServer || uid == u32::MAX || gid == u32::MAX {
        return EINVAL;
    }
    if uid == 0 && !crate::process::core::pcb::ROOT_IS_A_USER {
        // Everything belongs to it. Nothing else than `init` runs as this user.
        return EPERM;
    }
    // One of each, but for the drivers.
    if !matches!(class, ServiceClass::Unknown | ServiceClass::VirtioDriver) && class_has_other_live_owner(class, pcb.pid.0) {
        return EEXIST;
    }
    if class == ServiceClass::Exosh {
        crate::security::ipc_policy::note_console_user(uid);
    }
    if class == ServiceClass::Unknown {
        crate::security::activity::begin(pcb);
    }
    pcb.next_service.store(class as u8, Ordering::Release);
    pcb.set_credentials(Credentials::new(uid, gid));
    0
}
