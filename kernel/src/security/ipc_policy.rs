use crate::process::core::pid::Pid;
use spin::RwLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcPolicyResult {
    Allowed,
    Denied,
    UnknownService,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ServiceClass {
    InitServer = 0,
    IpcBroker = 1,
    MemoryServer = 2,
    VfsServer = 3,
    CryptoServer = 4,
    DeviceServer = 5,
    NetworkServer = 6,
    SchedulerServer = 7,
    InputServer = 8,
    TtyServer = 9,
    FbServer = 10,
    Ps2Driver = 11,
    VirtioDriver = 12,
    ExoShield = 13,
    Exosh = 14,
    ExoCompositor = 15,
    AudioServer = 16,
    UsbServer = 17,
    /// Network policy Arbiter (`net_policy_server`, network/TLS plan phase 4).
    NetPolicyServer = 18,
    Unknown = 255,
}

#[derive(Clone, Copy)]
struct ServiceEntry {
    pid: Pid,
    class: ServiceClass,
}

const INIT_SERVER_PID: u32 = 1;
const MAX_REGISTERED_SERVICES: usize = 32;

static SERVICE_REGISTRY: RwLock<[Option<ServiceEntry>; MAX_REGISTERED_SERVICES]> =
    RwLock::new([None; MAX_REGISTERED_SERVICES]);

static POLICY: &[(ServiceClass, ServiceClass)] = &[
    (ServiceClass::InitServer, ServiceClass::MemoryServer),
    (ServiceClass::MemoryServer, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::VfsServer),
    (ServiceClass::VfsServer, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::CryptoServer),
    (ServiceClass::CryptoServer, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::DeviceServer),
    (ServiceClass::DeviceServer, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::SchedulerServer),
    (ServiceClass::SchedulerServer, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::ExoShield),
    (ServiceClass::ExoShield, ServiceClass::InitServer),
    (ServiceClass::VfsServer, ServiceClass::CryptoServer),
    (ServiceClass::CryptoServer, ServiceClass::VfsServer),
    (ServiceClass::VfsServer, ServiceClass::NetworkServer),
    (ServiceClass::NetworkServer, ServiceClass::VfsServer),
    (ServiceClass::DeviceServer, ServiceClass::VirtioDriver),
    (ServiceClass::VirtioDriver, ServiceClass::DeviceServer),
    (ServiceClass::DeviceServer, ServiceClass::InputServer),
    (ServiceClass::InputServer, ServiceClass::DeviceServer),
    (ServiceClass::DeviceServer, ServiceClass::Ps2Driver),
    (ServiceClass::Ps2Driver, ServiceClass::DeviceServer),
    (ServiceClass::Ps2Driver, ServiceClass::InputServer),
    (ServiceClass::InputServer, ServiceClass::Ps2Driver),
    (ServiceClass::InputServer, ServiceClass::TtyServer),
    (ServiceClass::TtyServer, ServiceClass::InputServer),
    (ServiceClass::InputServer, ServiceClass::FbServer),
    (ServiceClass::FbServer, ServiceClass::InputServer),
    (ServiceClass::TtyServer, ServiceClass::FbServer),
    (ServiceClass::FbServer, ServiceClass::TtyServer),
    (ServiceClass::DeviceServer, ServiceClass::FbServer),
    (ServiceClass::FbServer, ServiceClass::DeviceServer),
    (ServiceClass::TtyServer, ServiceClass::VfsServer),
    (ServiceClass::VfsServer, ServiceClass::TtyServer),
    (ServiceClass::Exosh, ServiceClass::IpcBroker),
    // `init` tells the router that a service has died: it forgets its routes. The router answers nothing.
    (ServiceClass::InitServer, ServiceClass::IpcBroker),
    (ServiceClass::Exosh, ServiceClass::CryptoServer),
    (ServiceClass::CryptoServer, ServiceClass::Exosh),
    (ServiceClass::Exosh, ServiceClass::InputServer),
    (ServiceClass::InputServer, ServiceClass::Exosh),
    (ServiceClass::Exosh, ServiceClass::TtyServer),
    (ServiceClass::TtyServer, ServiceClass::Exosh),
    (ServiceClass::Exosh, ServiceClass::ExoShield),
    (ServiceClass::ExoShield, ServiceClass::Exosh),
    (ServiceClass::NetworkServer, ServiceClass::DeviceServer),
    (ServiceClass::DeviceServer, ServiceClass::NetworkServer),
    (ServiceClass::NetworkServer, ServiceClass::VirtioDriver),
    (ServiceClass::VirtioDriver, ServiceClass::NetworkServer),
    (ServiceClass::InitServer, ServiceClass::AudioServer),
    (ServiceClass::AudioServer, ServiceClass::InitServer),
    (ServiceClass::TtyServer, ServiceClass::AudioServer),
    (ServiceClass::AudioServer, ServiceClass::TtyServer),
    (ServiceClass::InitServer, ServiceClass::UsbServer),
    (ServiceClass::UsbServer, ServiceClass::InitServer),
    (ServiceClass::DeviceServer, ServiceClass::UsbServer),
    (ServiceClass::UsbServer, ServiceClass::DeviceServer),
    (ServiceClass::InputServer, ServiceClass::UsbServer),
    (ServiceClass::UsbServer, ServiceClass::InputServer),
    (ServiceClass::VfsServer, ServiceClass::UsbServer),
    (ServiceClass::UsbServer, ServiceClass::VfsServer),
    // Network policy Arbiter: supervised by init, pushes admissions to the Engine.
    (ServiceClass::InitServer, ServiceClass::NetPolicyServer),
    (ServiceClass::NetPolicyServer, ServiceClass::InitServer),
    (ServiceClass::NetPolicyServer, ServiceClass::NetworkServer),
    (ServiceClass::NetworkServer, ServiceClass::NetPolicyServer),
    // Exosh <-> core & UI services: neither MemoryServer, nor DeviceServer, nor SchedulerServer.
    (ServiceClass::Exosh, ServiceClass::FbServer),
    (ServiceClass::FbServer, ServiceClass::Exosh),
    (ServiceClass::Exosh, ServiceClass::VfsServer),
    (ServiceClass::VfsServer, ServiceClass::Exosh),
    (ServiceClass::Exosh, ServiceClass::NetworkServer),
    (ServiceClass::NetworkServer, ServiceClass::Exosh),
    (ServiceClass::Exosh, ServiceClass::AudioServer),
    (ServiceClass::AudioServer, ServiceClass::Exosh),
    (ServiceClass::Exosh, ServiceClass::UsbServer),
    (ServiceClass::UsbServer, ServiceClass::Exosh),
    // InitServer <-> remaining Ring 1 & shell services
    (ServiceClass::InitServer, ServiceClass::NetworkServer),
    (ServiceClass::NetworkServer, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::InputServer),
    (ServiceClass::InputServer, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::TtyServer),
    (ServiceClass::TtyServer, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::FbServer),
    (ServiceClass::FbServer, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::Ps2Driver),
    (ServiceClass::Ps2Driver, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::VirtioDriver),
    (ServiceClass::VirtioDriver, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::Exosh),
    // `admin` and `reboot`. Not enough by itself: the message has a token for `init`, that only listens to the shell of the
    // console, and asks for the password of the administrator.
    (ServiceClass::Exosh, ServiceClass::InitServer),
    (ServiceClass::FbServer, ServiceClass::VirtioDriver),
    (ServiceClass::VirtioDriver, ServiceClass::FbServer),
    // S5B: Isolated Strate 2 ExoCompositor <-> FbServer/InputServer/InitServer/ExoShield/MemoryServer
    (ServiceClass::ExoCompositor, ServiceClass::FbServer),
    (ServiceClass::FbServer, ServiceClass::ExoCompositor),
    (ServiceClass::ExoCompositor, ServiceClass::InputServer),
    (ServiceClass::InputServer, ServiceClass::ExoCompositor),
    (ServiceClass::ExoCompositor, ServiceClass::InitServer),
    (ServiceClass::InitServer, ServiceClass::ExoCompositor),
    (ServiceClass::ExoCompositor, ServiceClass::ExoShield),
    (ServiceClass::ExoShield, ServiceClass::ExoCompositor),
    (ServiceClass::ExoCompositor, ServiceClass::MemoryServer),
    (ServiceClass::MemoryServer, ServiceClass::ExoCompositor),
    (ServiceClass::Exosh, ServiceClass::ExoCompositor),
    (ServiceClass::ExoCompositor, ServiceClass::Exosh),
];

const _: () = assert!(
    POLICY.len() == 102,
    "IPC policy Ring 1 doit rester synchronisée avec Architecture v7"
);

#[inline]
pub(crate) fn is_ring1_trusted_class(class: ServiceClass) -> bool {
    matches!(
        class,
        ServiceClass::InitServer
            | ServiceClass::IpcBroker
            | ServiceClass::MemoryServer
            | ServiceClass::VfsServer
            | ServiceClass::CryptoServer
            | ServiceClass::DeviceServer
            | ServiceClass::NetworkServer
            | ServiceClass::SchedulerServer
            | ServiceClass::InputServer
            | ServiceClass::TtyServer
            | ServiceClass::FbServer
            | ServiceClass::Ps2Driver
            | ServiceClass::VirtioDriver
            | ServiceClass::ExoShield
            | ServiceClass::AudioServer
            | ServiceClass::UsbServer
            | ServiceClass::NetPolicyServer
    )
}

/// The user of the shell of the console, as `init` has announced it. `root` until then.
static CONSOLE_USER: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

pub fn console_user() -> u32 {
    CONSOLE_USER.load(core::sync::atomic::Ordering::Acquire)
}

pub(crate) fn note_console_user(uid: u32) {
    CONSOLE_USER.store(uid, core::sync::atomic::Ordering::Release);
}

impl ServiceClass {
    /// From the number that `init` gives.
    pub fn from_number(number: u64) -> Option<Self> {
        const ALL: [ServiceClass; 19] = [
            ServiceClass::InitServer,
            ServiceClass::IpcBroker,
            ServiceClass::MemoryServer,
            ServiceClass::VfsServer,
            ServiceClass::CryptoServer,
            ServiceClass::DeviceServer,
            ServiceClass::NetworkServer,
            ServiceClass::SchedulerServer,
            ServiceClass::InputServer,
            ServiceClass::TtyServer,
            ServiceClass::FbServer,
            ServiceClass::Ps2Driver,
            ServiceClass::VirtioDriver,
            ServiceClass::ExoShield,
            ServiceClass::Exosh,
            ServiceClass::ExoCompositor,
            ServiceClass::AudioServer,
            ServiceClass::UsbServer,
            ServiceClass::NetPolicyServer,
        ];
        if number == Self::Unknown as u64 { Some(Self::Unknown) } else { ALL.get(usize::try_from(number).ok()?).copied() }
    }
}

/// A new program runs as `pid`: it is the service that `init` has announced for it, or none. Neither its name nor its
/// user makes it a service, and a service that starts another program is not one any more.
pub fn program_started(pid: Pid, announced: ServiceClass) {
    if !register_service_class(pid, announced) {
        unregister_service(pid);
    }
}

pub fn register_service_class(pid: Pid, class: ServiceClass) -> bool {
    if pid.0 == INIT_SERVER_PID || class == ServiceClass::InitServer || class == ServiceClass::Unknown {
        return false;
    }
    let mut services = SERVICE_REGISTRY.write();
    let slot = match services.iter().position(|slot| slot.is_some_and(|entry| entry.pid == pid)) {
        Some(known) => Some(known),
        None => services.iter().position(Option::is_none),
    };
    match slot {
        Some(slot) => {
            services[slot] = Some(ServiceEntry { pid, class });
            true
        }
        None => false,
    }
}

pub fn unregister_service(pid: Pid) -> bool {
    let mut services = SERVICE_REGISTRY.write();
    let slot = services.iter_mut().find(|slot| slot.is_some_and(|entry| entry.pid == pid));
    slot.is_some_and(|slot| slot.take().is_some())
}

fn class_of(pid: Pid) -> ServiceClass {
    match pid.0 {
        INIT_SERVER_PID => ServiceClass::InitServer,
        _ => {
            let reg = SERVICE_REGISTRY.read();
            reg.iter()
                .flatten()
                .find(|entry| entry.pid == pid)
                .map(|entry| entry.class)
                .unwrap_or(ServiceClass::Unknown)
        }
    }
}

pub fn service_class_of(pid: Pid) -> ServiceClass {
    class_of(pid)
}

/// Whether a process may take one more place of a table of `size` places that everybody shares, when `used` are taken. The
/// last eighth is for the system: programs that take all that they can get do not stop it.
pub fn may_take_a_place(used: usize, size: usize, pid: u32) -> bool {
    used < size - size / 8 || (used < size && (pid <= 1 || class_of(Pid(pid)) != ServiceClass::Unknown))
}

/// Returns `true` if another live PID already holds `class` in `SERVICE_REGISTRY`.
#[cfg_attr(test, allow(dead_code))]
pub fn class_has_other_live_owner(class: ServiceClass, caller_pid: u32) -> bool {
    let reg = SERVICE_REGISTRY.read();
    reg.iter().flatten().any(|entry| {
        entry.class == class
            && entry.pid.0 != caller_pid
            && crate::process::is_alive(entry.pid.0)
    })
}

pub fn can_inject_src_pid(pid: Pid) -> bool {
    is_ring1_trusted_class(class_of(pid))
}

pub fn check_direct_ipc(src: Pid, dst: Pid) -> IpcPolicyResult {
    let src_class = class_of(src);
    let dst_class = class_of(dst);

    if src_class == ServiceClass::Unknown || dst_class == ServiceClass::Unknown {
        return IpcPolicyResult::UnknownService;
    }

    if src_class == ServiceClass::IpcBroker {
        return IpcPolicyResult::Allowed;
    }

    if POLICY
        .iter()
        .any(|&(allowed_src, allowed_dst)| allowed_src == src_class && allowed_dst == dst_class)
    {
        IpcPolicyResult::Allowed
    } else {
        IpcPolicyResult::Denied
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_service(pid: u32, class: ServiceClass) -> Pid {
        let pid = Pid(pid);
        let _ = register_service_class(pid, class);
        pid
    }

    #[test]
    fn ipc_broker_is_allowed_to_all_registered_services() {
        let shield = with_service(42, ServiceClass::ExoShield);
        let broker = with_service(41, ServiceClass::IpcBroker);
        assert_eq!(
            check_direct_ipc(broker, shield),
            IpcPolicyResult::Allowed
        );
        let _ = unregister_service(shield);
        let _ = unregister_service(broker);
    }

    #[test]
    fn unauthorized_direct_path_is_denied() {
        let network = with_service(43, ServiceClass::NetworkServer);
        let crypto = with_service(44, ServiceClass::CryptoServer);
        assert_eq!(check_direct_ipc(network, crypto), IpcPolicyResult::Denied);
        let _ = unregister_service(network);
        let _ = unregister_service(crypto);
    }

    #[test]
    fn init_has_required_request_reply_paths() {
        let crypto = with_service(45, ServiceClass::CryptoServer);
        let device = with_service(46, ServiceClass::DeviceServer);
        let scheduler = with_service(47, ServiceClass::SchedulerServer);

        assert_eq!(
            check_direct_ipc(Pid(INIT_SERVER_PID), crypto),
            IpcPolicyResult::Allowed
        );
        assert_eq!(
            check_direct_ipc(crypto, Pid(INIT_SERVER_PID)),
            IpcPolicyResult::Allowed
        );
        assert_eq!(
            check_direct_ipc(Pid(INIT_SERVER_PID), device),
            IpcPolicyResult::Allowed
        );
        assert_eq!(
            check_direct_ipc(scheduler, Pid(INIT_SERVER_PID)),
            IpcPolicyResult::Allowed
        );

        let _ = unregister_service(crypto);
        let _ = unregister_service(device);
        let _ = unregister_service(scheduler);
    }

    #[test]
    fn network_server_has_bidirectional_driver_control_path() {
        let network = with_service(54, ServiceClass::NetworkServer);
        let driver = with_service(55, ServiceClass::VirtioDriver);

        assert_eq!(check_direct_ipc(network, driver), IpcPolicyResult::Allowed);
        assert_eq!(check_direct_ipc(driver, network), IpcPolicyResult::Allowed);

        let _ = unregister_service(network);
        let _ = unregister_service(driver);
    }

    #[test]
    fn init_tells_the_router_that_a_service_has_died() {
        let broker = with_service(56, ServiceClass::IpcBroker);
        let network = with_service(57, ServiceClass::NetworkServer);
        assert_eq!(check_direct_ipc(Pid(INIT_SERVER_PID), broker), IpcPolicyResult::Allowed);
        assert_eq!(check_direct_ipc(network, broker), IpcPolicyResult::Denied);
        let _ = unregister_service(broker);
        let _ = unregister_service(network);
    }

    #[test]
    fn unknown_dynamic_pid_is_not_treated_as_a_service() {
        assert_eq!(
            check_direct_ipc(Pid(INIT_SERVER_PID), Pid(9000)),
            IpcPolicyResult::UnknownService
        );
        assert!(!can_inject_src_pid(Pid(9000)));
    }

    #[test]
    fn only_ring1_services_can_request_kernel_pid_injection() {
        let network = with_service(52, ServiceClass::NetworkServer);
        let shell = with_service(53, ServiceClass::Exosh);

        assert!(can_inject_src_pid(Pid(INIT_SERVER_PID)));
        assert!(can_inject_src_pid(network));
        assert!(!can_inject_src_pid(shell));

        let _ = unregister_service(network);
        let _ = unregister_service(shell);
    }

    #[test]
    fn only_what_init_has_announced_makes_a_service() {
        // The number that the router used to have, and the one of a server that has ended.
        for pid in [Pid(2), Pid(48)] {
            assert_eq!(service_class_of(pid), ServiceClass::Unknown);
            program_started(pid, ServiceClass::CryptoServer);
            assert_eq!(check_direct_ipc(Pid(INIT_SERVER_PID), pid), IpcPolicyResult::Allowed);
            // It starts another program: a service does not give its place.
            program_started(pid, ServiceClass::Unknown);
            assert_eq!(service_class_of(pid), ServiceClass::Unknown);
            assert_eq!(check_direct_ipc(Pid(INIT_SERVER_PID), pid), IpcPolicyResult::UnknownService);
        }
        // Nobody becomes `init`.
        program_started(Pid(49), ServiceClass::InitServer);
        assert_eq!(service_class_of(Pid(49)), ServiceClass::Unknown);
        for number in 0..=255 {
            assert!(ServiceClass::from_number(number).is_none_or(|class| class as u64 == number));
        }
        assert_eq!((0..=300).filter(|&number| ServiceClass::from_number(number).is_some()).count(), 20);
    }

    #[test]
    fn the_shell_only_asks_init_for_what_is_critical() {
        let shell = with_service(61, ServiceClass::Exosh);
        let program = Pid(65);
        for (pid, class) in [(62, ServiceClass::MemoryServer), (63, ServiceClass::DeviceServer), (64, ServiceClass::SchedulerServer)] {
            let server = with_service(pid, class);
            assert_eq!(check_direct_ipc(shell, server), IpcPolicyResult::Denied);
            assert!(unregister_service(server));
        }
        // `init` asks for the password of the administrator. A program of the user is not the shell of the console.
        assert_eq!(check_direct_ipc(shell, Pid(INIT_SERVER_PID)), IpcPolicyResult::Allowed);
        assert_eq!(check_direct_ipc(program, Pid(INIT_SERVER_PID)), IpcPolicyResult::UnknownService);
        // And the kernel wants a token for this message, whatever the route.
        assert!(!can_inject_src_pid(shell));
        assert!(unregister_service(shell));
    }
}
