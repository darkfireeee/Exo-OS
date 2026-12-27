//! # syscall/table/ipc/endpoints.rs — IPC endpoints and mailboxes management and registration

use crate::syscall::table::common::*;
use crate::ipc::core::types::EndpointId;
use crate::process::core::pid::Pid;
use crate::syscall::numbers::*;
use crate::syscall::validation::{copy_from_user, check_user_buffer};

const IPC_ENDPOINT_OWNER_SLOTS: usize = 128;

#[derive(Clone, Copy)]
pub(super) struct IpcEndpointOwner {
    pub(super) endpoint: u64,
    pub(super) owner_pid: u32,
}

impl IpcEndpointOwner {
    pub(super) const EMPTY: Self = Self {
        endpoint: 0,
        owner_pid: 0,
    };
}

pub(super) static IPC_ENDPOINT_OWNERS: spin::Mutex<[IpcEndpointOwner; IPC_ENDPOINT_OWNER_SLOTS]> =
    spin::Mutex::new([IpcEndpointOwner::EMPTY; IPC_ENDPOINT_OWNER_SLOTS]);

#[inline]
pub(super) fn service_class_for_endpoint_name(name: &[u8]) -> Option<crate::security::ServiceClass> {
    match name {
        b"memory_server" => Some(crate::security::ServiceClass::MemoryServer),
        b"vfs_server" => Some(crate::security::ServiceClass::VfsServer),
        b"crypto_server" => Some(crate::security::ServiceClass::CryptoServer),
        b"device_server" => Some(crate::security::ServiceClass::DeviceServer),
        b"virtio_drivers" | b"e1000_driver" | b"virtio_net_driver" | b"loopback_driver" | b"virtio_net" | b"e1000_net"
        | b"loopback_net" => Some(crate::security::ServiceClass::VirtioDriver),
        b"ps2_driver" => Some(crate::security::ServiceClass::Ps2Driver),
        b"network_server" => Some(crate::security::ServiceClass::NetworkServer),
        b"scheduler_server" => Some(crate::security::ServiceClass::SchedulerServer),
        b"input_server" => Some(crate::security::ServiceClass::InputServer),
        b"tty_server" | b"tty_input_stream" => Some(crate::security::ServiceClass::TtyServer),
        b"fb_server" | b"fb_server_input" => Some(crate::security::ServiceClass::FbServer),
        b"ipc_router" => Some(crate::security::ServiceClass::IpcBroker),
        b"exo_shield" => Some(crate::security::ServiceClass::ExoShield),
        b"exosh" | b"exosh_input_reply" => Some(crate::security::ServiceClass::Exosh),
        b"exo_compositor" | b"exo_compositor_input" => {
            Some(crate::security::ServiceClass::ExoCompositor)
        }
        b"audio_server" => Some(crate::security::ServiceClass::AudioServer),
        b"usb_server" => Some(crate::security::ServiceClass::UsbServer),
        b"net_policy_server" => Some(crate::security::ServiceClass::NetPolicyServer),
        _ => None,
    }
}

#[cfg(test)]
mod ipc_service_endpoint_class_tests {
    use super::*;
    use crate::security::ServiceClass;

    /// `net_policy_server` could not register its second endpoint after a restart.
    #[test]
    fn restarted_server_gets_its_name_back() {
        // SAFETY: only sets the "ready" flag.
        unsafe { crate::ipc::endpoint::registry::init_endpoint_registry() };
        let of = |pid: u64| EndpointId::new((pid << 32) | 0x77).expect("endpoint");
        let name = b"restart_test";
        crate::ipc::endpoint::register_endpoint(name, of(30_001)).expect("first start");
        // No process has this PID any more.
        release_name_of_dead_owner(name, of(30_002));
        assert_eq!(crate::ipc::endpoint::lookup_endpoint(name), None);
        crate::ipc::endpoint::register_endpoint(name, of(30_002)).expect("second start");
        // The same endpoint is left alone.
        release_name_of_dead_owner(name, of(30_002));
        assert_eq!(crate::ipc::endpoint::lookup_endpoint(name), Some(of(30_002)));
    }

    #[test]
    fn a_dead_process_leaves_nothing_but_the_fixed_numbers() {
        use crate::ipc::channel::raw::{has_mailbox, mailbox_open};
        // SAFETY: only sets the "ready" flag.
        unsafe { crate::ipc::endpoint::registry::init_endpoint_registry() };
        let [dead, alive] = [40_001u32, 40_002];
        let of = |pid: u32, number: u64| EndpointId::new(u64::from(pid) << 32 | number).expect("endpoint");
        let fixed = EndpointId::new(9_999).expect("endpoint");
        let own = EndpointId::new(dead.into()).expect("endpoint");
        for (endpoint, pid, name) in [(of(dead, 1), dead, b"left_1"), (of(alive, 1), alive, b"left_2"), (fixed, dead, b"left_3")] {
            reserve_ipc_endpoint_owner(endpoint.get(), pid, true).expect("free place");
            crate::ipc::endpoint::register_endpoint(name, endpoint).expect("new name");
            assert!(mailbox_open(endpoint));
        }
        assert!(mailbox_open(own) && mailbox_open(of(dead, 2)));
        forget_process(dead);
        assert!(!has_mailbox(of(dead, 1)) && !has_mailbox(of(dead, 2)) && !has_mailbox(own));
        assert!(has_mailbox(of(alive, 1)) && has_mailbox(fixed));
        assert_eq!(crate::ipc::endpoint::lookup_endpoint(b"left_1"), None);
        assert_eq!(crate::ipc::endpoint::lookup_endpoint(b"left_2"), Some(of(alive, 1)));
        assert_eq!(crate::ipc::endpoint::lookup_endpoint(b"left_3"), Some(fixed));
        // Its number will serve again: whoever gets it does not get the box.
        assert_eq!(ipc_endpoint_owner_pid(fixed.get()), Some(u32::MAX));
    }

    #[test]
    fn only_a_server_gets_a_box_by_waiting_and_only_a_few() {
        use crate::ipc::channel::raw::{has_mailbox, mailbox_close, MAILBOXES_PER_PROCESS};
        let of = |pid: u32, number: u64| EndpointId::new(u64::from(pid) << 32 | number).expect("endpoint");
        let (stranger, server) = (40_101, 40_102);
        assert!(crate::security::ipc_policy::register_service_class(Pid(server), ServiceClass::InputServer));
        assert_eq!(own_mailbox(of(stranger, 1), stranger), Err(ENOENT));
        assert!(!has_mailbox(of(stranger, 1)));
        let numbers = 1..=MAILBOXES_PER_PROCESS as u64;
        assert!(numbers.clone().all(|number| own_mailbox(of(server, number), server) == Ok(())));
        assert_eq!(own_mailbox(of(server, 99), server), Err(ENOMEM));
        // One that it has stays its own.
        assert_eq!(own_mailbox(of(server, 1), server), Ok(()));
        numbers.for_each(|number| mailbox_close(of(server, number)));
        assert!(crate::security::unregister_service(Pid(server)));
    }

    #[test]
    fn network_driver_service_endpoints_register_driver_class() {
        for name in [
            b"virtio_drivers".as_slice(),
            b"e1000_driver".as_slice(),
            b"virtio_net_driver".as_slice(),
            b"loopback_driver".as_slice(),
        ] {
            assert_eq!(
                service_class_for_endpoint_name(name),
                Some(ServiceClass::VirtioDriver)
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReserveEndpointOwnerOutcome {
    ReservedNew { evicted_dead_endpoint: Option<u64> },
    ReplacedDead,
    AlreadyOwned,
}

pub(super) fn reserve_ipc_endpoint_owner(
    endpoint: u64,
    owner_pid: u32,
    is_system: bool,
) -> Result<ReserveEndpointOwnerOutcome, i64> {
    if endpoint == 0 || owner_pid == 0 {
        return Err(EINVAL);
    }

    let packed_pid = (endpoint >> 32) as u32;
    if packed_pid != 0 && packed_pid != owner_pid {
        return Err(EACCES);
    }
    #[cfg(not(test))]
    if !is_system && packed_pid == 0 && endpoint != owner_pid as u64 {
        return Err(EACCES);
    }
    let _ = is_system;

    let mut owners = IPC_ENDPOINT_OWNERS.lock();
    let mut empty_slot = None;
    let mut dead_slot: Option<(usize, u64)> = None;
    let mut idx = 0usize;
    while idx < owners.len() {
        let entry = owners[idx];
        if entry.endpoint == endpoint {
            if entry.owner_pid == owner_pid {
                return Ok(ReserveEndpointOwnerOutcome::AlreadyOwned);
            }
            // FIX-03: Never allow overwriting an endpoint owned by a live process,
            // even when `is_system` is true.
            if !crate::process::is_alive(entry.owner_pid) {
                owners[idx] = IpcEndpointOwner {
                    endpoint,
                    owner_pid,
                };
                return Ok(ReserveEndpointOwnerOutcome::ReplacedDead);
            }
            return Err(EBUSY);
        }
        if entry.endpoint == 0 && empty_slot.is_none() {
            empty_slot = Some(idx);
        } else if entry.endpoint != 0
            && dead_slot.is_none()
            && !crate::process::is_alive(entry.owner_pid)
        {
            dead_slot = Some((idx, entry.endpoint));
        }
        idx += 1;
    }

    if let Some(slot) = empty_slot {
        owners[slot] = IpcEndpointOwner {
            endpoint,
            owner_pid,
        };
        return Ok(ReserveEndpointOwnerOutcome::ReservedNew {
            evicted_dead_endpoint: None,
        });
    }
    if let Some((slot, evicted_ep)) = dead_slot {
        owners[slot] = IpcEndpointOwner {
            endpoint,
            owner_pid,
        };
        return Ok(ReserveEndpointOwnerOutcome::ReservedNew {
            evicted_dead_endpoint: Some(evicted_ep),
        });
    }
    Err(ENOMEM)
}

pub(super) fn release_ipc_endpoint_owner(endpoint: u64, owner_pid: u32) -> Result<(), i64> {
    if endpoint == 0 || owner_pid == 0 {
        return Err(EINVAL);
    }

    let packed_pid = (endpoint >> 32) as u32;
    if packed_pid != 0 && packed_pid != owner_pid {
        return Err(EACCES);
    }

    let mut owners = IPC_ENDPOINT_OWNERS.lock();
    let mut idx = 0usize;
    while idx < owners.len() {
        if owners[idx].endpoint == endpoint {
            if owners[idx].owner_pid != owner_pid {
                return Err(EACCES);
            }
            owners[idx] = IpcEndpointOwner::EMPTY;
            return Ok(());
        }
        idx += 1;
    }
    Ok(())
}

pub(crate) fn endpoint_owner_pid(endpoint: u64) -> Option<u32> {
    ipc_endpoint_owner_pid(endpoint)
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) fn force_release_named_endpoint(ep_name: &[u8]) {
    if let Some(ep) = crate::ipc::endpoint::lookup_endpoint(ep_name) {
        crate::ipc::channel::raw::mailbox_close(ep);
        let mut owners = IPC_ENDPOINT_OWNERS.lock();
        for slot in owners.iter_mut() {
            if slot.endpoint == ep.get() {
                *slot = IpcEndpointOwner::EMPTY;
            }
        }
    }
    let _ = crate::ipc::endpoint::unregister_endpoint(ep_name);
}

/// The owner of a fixed number whose server has ended: nobody has this number, while the one of the server will
/// serve again.
const GONE: u32 = u32::MAX;

/// Gives back what a process that has ended had here: nobody else can answer in its place. An endpoint with a fixed
/// number keeps its name and its box for the next server, that starts with an empty one.
pub(crate) fn forget_process(pid: u32) {
    let mut own = [0u64; IPC_ENDPOINT_OWNER_SLOTS];
    for (entry, own) in IPC_ENDPOINT_OWNERS.lock().iter_mut().zip(&mut own) {
        if entry.owner_pid == pid {
            if entry.endpoint >> 32 != 0 {
                *own = entry.endpoint;
                *entry = IpcEndpointOwner::EMPTY;
            } else {
                entry.owner_pid = GONE;
            }
        }
    }
    for endpoint in own.into_iter().filter_map(EndpointId::new) {
        crate::ipc::endpoint::unregister_endpoint_by_id(endpoint);
    }
    crate::ipc::channel::raw::close_mailboxes_of(pid);
}

pub(super) fn ipc_endpoint_owner_pid(endpoint: u64) -> Option<u32> {
    let packed_pid = (endpoint >> 32) as u32;
    if packed_pid != 0 {
        return Some(packed_pid);
    }

    let owners = IPC_ENDPOINT_OWNERS.lock();
    owners
        .iter()
        .find(|entry| entry.endpoint == endpoint && entry.owner_pid != 0)
        .map(|entry| entry.owner_pid)
}

/// Returns `true` when `endpoint` is a well-known registered Ring 1 service
/// request mailbox (`(endpoint >> 32) == 0`) owned by a different process with
/// a recognized `ServiceClass` (never a raw Ring 3 client PID reply target).
pub(super) fn is_registered_service_request_mailbox(endpoint: u64, caller_pid: u32) -> bool {
    if endpoint == 0 || (endpoint >> 32) != 0 {
        return false;
    }
    let owner_pid = {
        let owners = IPC_ENDPOINT_OWNERS.lock();
        owners
            .iter()
            .find(|entry| entry.endpoint == endpoint && entry.owner_pid != 0)
            .map(|entry| entry.owner_pid)
    };
    match owner_pid {
        Some(owner) if owner != caller_pid => {
            crate::security::service_class_of(Pid(owner)) != crate::security::ServiceClass::Unknown
        }
        _ => false,
    }
}

pub(super) fn primary_ipc_endpoint_for_owner(owner_pid: u32) -> Option<u64> {
    if owner_pid == 0 {
        return None;
    }
    let owners = IPC_ENDPOINT_OWNERS.lock();
    owners
        .iter()
        .find(|entry| entry.owner_pid == owner_pid && entry.endpoint != 0)
        .map(|entry| entry.endpoint)
}

#[inline(always)]
pub(super) fn exo_ipc_endpoint_pid(endpoint: u64) -> u32 {
    let packed_pid = (endpoint >> 32) as u32;
    if packed_pid != 0 {
        packed_pid
    } else if let Some(owner_pid) = ipc_endpoint_owner_pid(endpoint) {
        owner_pid
    } else {
        endpoint as u32
    }
}

/// Whether `pid` may have one more box.
fn may_open_a_mailbox(pid: u32) -> bool {
    crate::ipc::channel::raw::count_mailboxes_for_pid(pid) < crate::ipc::channel::raw::MAILBOXES_PER_PROCESS
}

/// Before `pid` waits on one of its endpoints: the box is there, or a server gets it now. Nobody can send to the
/// others, and every box that one of them takes is one that a call of the machine does not get for its answer.
pub(super) fn own_mailbox(endpoint: EndpointId, pid: u32) -> Result<(), i64> {
    use crate::ipc::channel::raw::{has_mailbox, mailbox_open};
    if has_mailbox(endpoint) {
        return Ok(());
    }
    if crate::security::service_class_of(Pid(pid)) == crate::security::ServiceClass::Unknown {
        return Err(ENOENT);
    }
    if may_open_a_mailbox(pid) && mailbox_open(endpoint) { Ok(()) } else { Err(ENOMEM) }
}

/// `exo_ipc_create(name_ptr, name_len, endpoint)` — opens server raw mailbox.
pub fn sys_exo_ipc_create(
    name_ptr: u64,
    name_len: u64,
    endpoint: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_IPC_CREATE);
    let len = name_len as usize;
    if len == 0 || len >= crate::ipc::core::constants::MAX_ENDPOINT_NAME_LEN {
        return EINVAL;
    }
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }
    let ep = match EndpointId::new(endpoint) {
        Some(id) => id,
        None => return EINVAL,
    };

    if let Err(err) = check_user_buffer(name_ptr, len, crate::ipc::core::constants::MAX_ENDPOINT_NAME_LEN) {
        return err.to_errno();
    }
    let mut name_buf = [0u8; 128];
    let name = &mut name_buf[..len];
    if copy_from_user(name.as_mut_ptr(), name_ptr as *const u8, len).is_err() {
        return EFAULT;
    }

    // Messages only go between services: nobody could send anything to the endpoint of another program, and there are
    // few places. The reserved names are for those that `init` has announced.
    let class = crate::security::service_class_of(Pid(caller_pid));
    if class == crate::security::ServiceClass::Unknown && !cfg!(test) {
        return EPERM;
    }
    let is_system = cfg!(test) || crate::security::can_inject_src_pid(Pid(caller_pid));
    if service_class_for_endpoint_name(name).is_some_and(|reserved| reserved != class && !cfg!(test)) {
        return EPERM;
    }

    // FIX-03: Never overwrite a live endpoint name owned by another live process.
    if let Some(existing_ep) = crate::ipc::endpoint::lookup_endpoint(name) {
        if let Some(existing_owner) = ipc_endpoint_owner_pid(existing_ep.get()) {
            if existing_owner != caller_pid && crate::process::is_alive(existing_owner) {
                return EEXIST;
            }
        }
    }

    if !crate::ipc::channel::raw::has_mailbox(ep) && !may_open_a_mailbox(caller_pid) {
        return ENOMEM;
    }

    let reserve_outcome = match reserve_ipc_endpoint_owner(endpoint, caller_pid, is_system) {
        Ok(outcome) => outcome,
        Err(errno) => return errno,
    };
    match reserve_outcome {
        ReserveEndpointOwnerOutcome::ReplacedDead => {
            crate::ipc::channel::raw::mailbox_close(ep);
            crate::ipc::endpoint::unregister_endpoint_by_id(ep);
        }
        ReserveEndpointOwnerOutcome::ReservedNew {
            evicted_dead_endpoint: Some(old_raw),
        } => {
            if let Some(old_ep) = EndpointId::new(old_raw) {
                crate::ipc::channel::raw::mailbox_close(old_ep);
                crate::ipc::endpoint::unregister_endpoint_by_id(old_ep);
            }
        }
        ReserveEndpointOwnerOutcome::ReservedNew {
            evicted_dead_endpoint: None,
        }
        | ReserveEndpointOwnerOutcome::AlreadyOwned => {}
    }

    release_name_of_dead_owner(name, ep);

    let newly_owned = reserve_outcome != ReserveEndpointOwnerOutcome::AlreadyOwned;
    if crate::ipc::channel::raw::mailbox_open(ep) {
        if let Err(err) = crate::ipc::endpoint::register_endpoint(name, ep) {
            if newly_owned {
                crate::ipc::channel::raw::mailbox_close(ep);
                let _ = release_ipc_endpoint_owner(endpoint, caller_pid);
            }
            return super::channel::ipc_error_to_errno(err);
        }
        if name == b"network_server" && newly_owned {
            crate::syscall::net_bridge::server_started();
        }
        if name == b"usb_server" && newly_owned {
            crate::syscall::fs_bridge::removable::server_started();
        }
        if name == b"fb_server" {
            crate::arch::x86_64::framebuffer_early::deactivate_for_userspace();
        }
        0
    } else {
        if newly_owned {
            let _ = release_ipc_endpoint_owner(endpoint, caller_pid);
        }
        ENOMEM
    }
}

/// Frees `name` if the process that registered it is dead. An endpoint number may contain the
/// PID of its owner: a restarted server then comes with another number, and its own name was
/// refused to it.
fn release_name_of_dead_owner(name: &[u8], new_ep: EndpointId) {
    let Some(old_ep) = crate::ipc::endpoint::lookup_endpoint(name) else {
        return;
    };
    let dead = ipc_endpoint_owner_pid(old_ep.get()).is_some_and(|pid| !crate::process::is_alive(pid));
    if old_ep != new_ep && dead {
        crate::ipc::channel::raw::mailbox_close(old_ep);
        crate::ipc::endpoint::unregister_endpoint_by_id(old_ep);
    }
}

/// `exo_ipc_destroy(endpoint)` — closes server raw mailbox.
pub fn sys_exo_ipc_destroy(endpoint: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXO_IPC_DESTROY);
    let endpoint_pid = exo_ipc_endpoint_pid(endpoint);
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if endpoint_pid == 0 {
        return EINVAL;
    }
    if caller_pid == 0 || endpoint_pid != caller_pid {
        return EACCES;
    }
    let ep = match EndpointId::new(endpoint) {
        Some(id) => id,
        None => return EINVAL,
    };
    crate::ipc::channel::raw::mailbox_close(ep);
    crate::ipc::endpoint::unregister_endpoint_by_id(ep);
    let _ = release_ipc_endpoint_owner(endpoint, caller_pid);
    0
}

/// `exo_ipc_lookup(name_ptr, name_len)` — resolves an IPC endpoint by name.
pub fn sys_exo_ipc_lookup(
    name_ptr: u64,
    name_len: u64,
    _a3: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_EXO_IPC_LOOKUP);

    let len = name_len as usize;
    let max_len = crate::ipc::core::constants::MAX_ENDPOINT_NAME_LEN;
    if len == 0 || len >= max_len {
        return EINVAL;
    }
    if name_ptr == 0 {
        return EFAULT;
    }

    if let Err(err) = check_user_buffer(name_ptr, len, max_len) {
        return err.to_errno();
    }

    let mut name_buf = [0u8; 128];
    let name = &mut name_buf[..len];
    if copy_from_user(name.as_mut_ptr(), name_ptr as *const u8, len).is_err() {
        return EFAULT;
    }

    // S2.3: Block confined compat processes (`NO_RING1_CRITICAL_IPC`) from resolving
    // direct critical Ring 1 service endpoints (`device_server`, `crypto_server`,
    // `memory_server`, `init_server`, `exo_shield`).
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid != 0
        && (crate::security::zero_trust::process_restrictions(caller_pid)
            & crate::security::zero_trust::restriction_flags::NO_RING1_CRITICAL_IPC)
            != 0
    {
        let is_critical_name = matches!(
            service_class_for_endpoint_name(name),
            Some(
                crate::security::ServiceClass::InitServer
                    | crate::security::ServiceClass::CryptoServer
                    | crate::security::ServiceClass::MemoryServer
                    | crate::security::ServiceClass::DeviceServer
                    | crate::security::ServiceClass::ExoShield
            )
        ) || name == b"init_server";
        if is_critical_name {
            crate::security::exoledger::exo_ledger_append(
                crate::security::exoledger::ActionTag::IpcUnauthorized {
                    src_pid: caller_pid,
                    dst_pid: 1,
                },
            );
            crate::security::shield_feed::push_event(
                caller_pid,
                crate::security::shield_feed::event_type::IPC,
                crate::security::shield_feed::severity::HIGH,
                0xC047,
                1,
                0,
            );
            return EACCES;
        }
    }

    match crate::ipc::endpoint::lookup_endpoint(name) {
        Some(endpoint) => endpoint.get() as i64,
        None => ENOENT,
    }
}
