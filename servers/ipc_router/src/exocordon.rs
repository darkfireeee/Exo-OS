//! ExoCordon IPC authorization DAG for `ipc_router`.
//!
//! Strictly mirrors `kernel/src/security/ipc_policy.rs::POLICY` (122 directed pairs)
//! and separates **sender PID classification** (kernel-attested via `peer_service_class`)
//! from **destination endpoint classification** (dynamic registry + canonical endpoints
//! from `libs/exo-wire/src/ipc.rs`).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use exo_syscall_abi as syscall;

pub type Pid = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcError {
    UnknownService,
    UnauthorizedPath,
    QuotaExhausted,
}

/// Logical Stratum 1 & shell service identifiers (mirrors kernel `ServiceClass`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ServiceId {
    Init          = 1,
    IpcBroker     = 2,
    Memory        = 3,
    Vfs           = 4,
    Crypto        = 5,
    Device        = 6,
    Network       = 7,
    Scheduler     = 8,
    VirtioDrivers = 9,
    ExoShield     = 10,
    Input         = 11,
    Tty           = 12,
    Fb            = 13,
    Exosh         = 14,
    Ps2           = 15,
    Audio         = 16,
    Usb           = 17,
    ExoCompositor = 18,
    NetPolicy     = 19,
}

impl ServiceId {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1  => Some(Self::Init),
            2  => Some(Self::IpcBroker),
            3  => Some(Self::Memory),
            4  => Some(Self::Vfs),
            5  => Some(Self::Crypto),
            6  => Some(Self::Device),
            7  => Some(Self::Network),
            8  => Some(Self::Scheduler),
            9  => Some(Self::VirtioDrivers),
            10 => Some(Self::ExoShield),
            11 => Some(Self::Input),
            12 => Some(Self::Tty),
            13 => Some(Self::Fb),
            14 => Some(Self::Exosh),
            15 => Some(Self::Ps2),
            16 => Some(Self::Audio),
            17 => Some(Self::Usb),
            18 => Some(Self::ExoCompositor),
            19 => Some(Self::NetPolicy),
            _  => None,
        }
    }

    /// Maps a kernel-attested `ServiceClass` wire ID (`exo_syscall_abi::SVC_*`)
    /// directly to its corresponding `ServiceId`.
    pub const fn from_kernel_class(class: u8) -> Option<Self> {
        match class {
            syscall::SVC_INIT_SERVER      => Some(Self::Init),
            syscall::SVC_IPC_BROKER       => Some(Self::IpcBroker),
            syscall::SVC_MEMORY_SERVER    => Some(Self::Memory),
            syscall::SVC_VFS_SERVER       => Some(Self::Vfs),
            syscall::SVC_CRYPTO_SERVER    => Some(Self::Crypto),
            syscall::SVC_DEVICE_SERVER    => Some(Self::Device),
            syscall::SVC_NETWORK_SERVER   => Some(Self::Network),
            syscall::SVC_SCHEDULER_SERVER => Some(Self::Scheduler),
            syscall::SVC_INPUT_SERVER     => Some(Self::Input),
            syscall::SVC_TTY_SERVER       => Some(Self::Tty),
            syscall::SVC_FB_SERVER        => Some(Self::Fb),
            syscall::SVC_PS2_DRIVER       => Some(Self::Ps2),
            syscall::SVC_VIRTIO_DRIVER    => Some(Self::VirtioDrivers),
            syscall::SVC_EXO_SHIELD       => Some(Self::ExoShield),
            syscall::SVC_EXOSH            => Some(Self::Exosh),
            syscall::SVC_EXO_COMPOSITOR   => Some(Self::ExoCompositor),
            syscall::SVC_AUDIO_SERVER     => Some(Self::Audio),
            syscall::SVC_USB_SERVER       => Some(Self::Usb),
            syscall::SVC_NET_POLICY_SERVER => Some(Self::NetPolicy),
            _ => None,
        }
    }

    /// Returns `true` for service classes legitimately shared by multiple distinct processes
    /// (`virtio_drivers`, `e1000_driver`, `virtio_net_driver`, `loopback_driver`).
    #[inline]
    pub const fn is_multi_instance(self) -> bool {
        matches!(self, Self::VirtioDrivers)
    }

    /// Returns `true` for critical Stratum 1 services blocked for `NO_RING1_CRITICAL_IPC`
    /// confined processes (exact mirror of `kernel/src/syscall/table/ipc/channel.rs`).
    #[inline]
    pub const fn is_critical(self) -> bool {
        matches!(
            self,
            Self::Init | Self::Crypto | Self::Memory | Self::Device | Self::ExoShield
        )
    }
}

/// Resolves a canonical service endpoint name to its `ServiceId`.
///
/// Mirrors `kernel/src/syscall/table/ipc/endpoints.rs::service_class_for_endpoint_name`.
pub fn service_id_for_name(name: &[u8]) -> Option<ServiceId> {
    match name {
        b"memory_server" => Some(ServiceId::Memory),
        b"vfs_server" => Some(ServiceId::Vfs),
        b"crypto_server" => Some(ServiceId::Crypto),
        b"device_server" => Some(ServiceId::Device),
        b"virtio_drivers" | b"e1000_driver" | b"virtio_net_driver" | b"loopback_driver" => {
            Some(ServiceId::VirtioDrivers)
        }
        b"ps2_driver" => Some(ServiceId::Ps2),
        b"network_server" => Some(ServiceId::Network),
        b"scheduler_server" => Some(ServiceId::Scheduler),
        b"input_server" => Some(ServiceId::Input),
        b"tty_server" | b"tty_input_stream" => Some(ServiceId::Tty),
        b"fb_server" | b"fb_server_input" => Some(ServiceId::Fb),
        b"exo_shield" => Some(ServiceId::ExoShield),
        b"exosh" | b"exosh_input_reply" => Some(ServiceId::Exosh),
        b"audio_server" => Some(ServiceId::Audio),
        b"usb_server" => Some(ServiceId::Usb),
        b"net_policy_server" => Some(ServiceId::NetPolicy),
        b"exo_compositor" | b"exo_compositor_input" => Some(ServiceId::ExoCompositor),
        _ => None,
    }
}

#[repr(C)]
pub struct AuthEdge {
    pub src: ServiceId,
    pub dst: ServiceId,
    pub depth_max: u8,
    pub quota_default: u64,
    pub quota_left: AtomicU64,
}

impl AuthEdge {
    const fn new(src: ServiceId, dst: ServiceId, depth_max: u8, quota_default: u64) -> Self {
        Self {
            src,
            dst,
            depth_max,
            quota_default,
            quota_left: AtomicU64::new(quota_default),
        }
    }

    fn consume_quota(&self) -> Result<(), IpcError> {
        let mut current = self.quota_left.load(Ordering::Acquire);
        loop {
            if current == 0 {
                return Err(IpcError::QuotaExhausted);
            }
            match self.quota_left.compare_exchange_weak(
                current,
                current - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(next) => current = next,
            }
        }
    }
}

/// ExoCordon DAG — EXACT mirror of `kernel/src/security/ipc_policy.rs::POLICY` (122 pairs).
///
/// Checked in CI by `tools/check_ipc_policy_mirror.py`.
/// Quota conventions (router-local QoS):
///   10_000   — critical services (init, security)
///   50_000   — infrastructure services (fs, crypto, network)
///   100_000  — display/input services (tty, fb, input)
///   500_000+ — drivers and shell (high throughput)
static AUTHORIZED_GRAPH: [AuthEdge; 122] = [
    // ── Init <-> core services (requests + replies) ──────────────────────────
    AuthEdge::new(ServiceId::Init,      ServiceId::Memory,        4, 10_000),
    AuthEdge::new(ServiceId::Memory,    ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::Vfs,           4, 10_000),
    AuthEdge::new(ServiceId::Vfs,       ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::Crypto,        4, 10_000),
    AuthEdge::new(ServiceId::Crypto,    ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::Device,        4, 10_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::Scheduler,     4, 10_000),
    AuthEdge::new(ServiceId::Scheduler, ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::ExoShield,     4, 10_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Init,          2, 10_000),

    // ── Infrastructure fs/crypto/network ─────────────────────────────────────
    AuthEdge::new(ServiceId::Vfs,       ServiceId::Crypto,        2, 50_000),
    AuthEdge::new(ServiceId::Crypto,    ServiceId::Vfs,           2, 50_000),
    AuthEdge::new(ServiceId::Vfs,       ServiceId::Network,       2, 50_000),
    AuthEdge::new(ServiceId::Network,   ServiceId::Vfs,           2, 100_000),

    // ── Device <-> drivers and peripherals ───────────────────────────────────
    AuthEdge::new(ServiceId::Device,    ServiceId::VirtioDrivers, 1, 1_000_000),
    AuthEdge::new(ServiceId::VirtioDrivers, ServiceId::Device,    1, 1_000_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Input,         2, 100_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Device,        2, 100_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Ps2,           2, 100_000),
    AuthEdge::new(ServiceId::Ps2,       ServiceId::Device,        2, 100_000),

    // ── Input chain: Ps2 <-> Input <-> Tty ───────────────────────────────────
    AuthEdge::new(ServiceId::Ps2,       ServiceId::Input,         4, 500_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Ps2,           2, 100_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Tty,           4, 100_000),
    AuthEdge::new(ServiceId::Tty,       ServiceId::Input,         2, 100_000),

    // ── Display pipeline: Tty <-> Fb, Device <-> Fb ──────────────────────────
    AuthEdge::new(ServiceId::Tty,       ServiceId::Fb,            4, 500_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::Tty,           2, 100_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Fb,            2, 100_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::Device,        2, 100_000),

    // ── Tty <-> Vfs (session log, device files) ──────────────────────────────
    AuthEdge::new(ServiceId::Tty,       ServiceId::Vfs,           2, 100_000),
    AuthEdge::new(ServiceId::Vfs,       ServiceId::Tty,           2, 100_000),

    // ── ExoShield <-> monitored services ─────────────────────────────────────
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Crypto,        2, 50_000),
    AuthEdge::new(ServiceId::Crypto,    ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Input,         2, 100_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::ExoShield,     2, 100_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Tty,           2, 100_000),
    AuthEdge::new(ServiceId::Tty,       ServiceId::ExoShield,     2, 100_000),

    // ── exosh shell <-> authorized services ──────────────────────────────────
    AuthEdge::new(ServiceId::Exosh,     ServiceId::IpcBroker,     4, 500_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Crypto,        2, 100_000),
    AuthEdge::new(ServiceId::Crypto,    ServiceId::Exosh,         2, 100_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Input,         2, 100_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Exosh,         2, 100_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Tty,           4, 500_000),
    AuthEdge::new(ServiceId::Tty,       ServiceId::Exosh,         4, 500_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Exosh,         2, 50_000),

    // ── Network <-> device/drivers ───────────────────────────────────────────
    AuthEdge::new(ServiceId::Network,   ServiceId::Device,        2, 100_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Network,       2, 100_000),
    AuthEdge::new(ServiceId::Network,   ServiceId::VirtioDrivers, 1, 1_000_000),
    AuthEdge::new(ServiceId::VirtioDrivers, ServiceId::Network,   1, 1_000_000),

    // ── Audio <-> authorized services ────────────────────────────────────────
    AuthEdge::new(ServiceId::Init,      ServiceId::Audio,         2, 10_000),
    AuthEdge::new(ServiceId::Audio,     ServiceId::Init,          2, 10_000),
    AuthEdge::new(ServiceId::Tty,       ServiceId::Audio,         2, 100_000),
    AuthEdge::new(ServiceId::Audio,     ServiceId::Tty,           2, 100_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Audio,         2, 50_000),
    AuthEdge::new(ServiceId::Audio,     ServiceId::ExoShield,     2, 50_000),

    // ── USB <-> authorized services ──────────────────────────────────────────
    AuthEdge::new(ServiceId::Init,      ServiceId::Usb,           2, 10_000),
    AuthEdge::new(ServiceId::Usb,       ServiceId::Init,          2, 10_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Usb,           2, 100_000),
    AuthEdge::new(ServiceId::Usb,       ServiceId::Device,        2, 100_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Usb,           2, 100_000),
    AuthEdge::new(ServiceId::Usb,       ServiceId::Input,         2, 100_000),
    AuthEdge::new(ServiceId::Vfs,       ServiceId::Usb,           2, 100_000),
    AuthEdge::new(ServiceId::Usb,       ServiceId::Vfs,           2, 100_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Usb,           2, 50_000),
    AuthEdge::new(ServiceId::Usb,       ServiceId::ExoShield,     2, 50_000),

    // ── Input <-> Fb ─────────────────────────────────────────────────────────
    AuthEdge::new(ServiceId::Input,     ServiceId::Fb,            2, 100_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::Input,         2, 100_000),

    // ── Exosh <-> core & UI services ─────────────────────────────────────────
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Fb,            4, 500_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::Exosh,         4, 500_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Vfs,           4, 500_000),
    AuthEdge::new(ServiceId::Vfs,       ServiceId::Exosh,         4, 500_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Network,       2, 100_000),
    AuthEdge::new(ServiceId::Network,   ServiceId::Exosh,         2, 100_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Audio,         2, 100_000),
    AuthEdge::new(ServiceId::Audio,     ServiceId::Exosh,         2, 100_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Usb,           2, 100_000),
    AuthEdge::new(ServiceId::Usb,       ServiceId::Exosh,         2, 100_000),

    // ── Init <-> remaining Stratum 1 & shell services ────────────────────────
    AuthEdge::new(ServiceId::Init,      ServiceId::Network,       4, 10_000),
    AuthEdge::new(ServiceId::Network,   ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::Input,         4, 10_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::Tty,           4, 10_000),
    AuthEdge::new(ServiceId::Tty,       ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::Fb,            4, 10_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::Ps2,           4, 10_000),
    AuthEdge::new(ServiceId::Ps2,       ServiceId::Init,          2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::VirtioDrivers, 4, 10_000),
    AuthEdge::new(ServiceId::VirtioDrivers, ServiceId::Init,      2, 50_000),
    AuthEdge::new(ServiceId::Init,      ServiceId::Exosh,         4, 10_000),

    // ── ExoShield <-> monitored Stratum 1 services ───────────────────────────
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Network,       2, 50_000),
    AuthEdge::new(ServiceId::Network,   ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Vfs,           2, 50_000),
    AuthEdge::new(ServiceId::Vfs,       ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Memory,        2, 50_000),
    AuthEdge::new(ServiceId::Memory,    ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Device,        2, 50_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Scheduler,     2, 50_000),
    AuthEdge::new(ServiceId::Scheduler, ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Fb,            2, 50_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::VirtioDrivers, 2, 100_000),
    AuthEdge::new(ServiceId::VirtioDrivers, ServiceId::Fb,        2, 100_000),

    // ── ExoCompositor <-> Fb/Input/Init/ExoShield/Memory/Exosh ───────────────
    AuthEdge::new(ServiceId::ExoCompositor, ServiceId::Fb,        4, 500_000),
    AuthEdge::new(ServiceId::Fb,            ServiceId::ExoCompositor, 4, 500_000),
    AuthEdge::new(ServiceId::ExoCompositor, ServiceId::Input,     2, 100_000),
    AuthEdge::new(ServiceId::Input,         ServiceId::ExoCompositor, 2, 100_000),
    AuthEdge::new(ServiceId::ExoCompositor, ServiceId::Init,      2, 50_000),
    AuthEdge::new(ServiceId::Init,          ServiceId::ExoCompositor, 4, 10_000),
    AuthEdge::new(ServiceId::ExoCompositor, ServiceId::ExoShield, 2, 50_000),
    AuthEdge::new(ServiceId::ExoShield,     ServiceId::ExoCompositor, 2, 50_000),
    AuthEdge::new(ServiceId::ExoCompositor, ServiceId::Memory,    2, 100_000),
    AuthEdge::new(ServiceId::Memory,        ServiceId::ExoCompositor, 2, 100_000),
    AuthEdge::new(ServiceId::Exosh,         ServiceId::ExoCompositor, 4, 500_000),
    AuthEdge::new(ServiceId::ExoCompositor, ServiceId::Exosh,     4, 500_000),
    AuthEdge::new(ServiceId::Init,          ServiceId::NetPolicy, 4, 10_000),
    AuthEdge::new(ServiceId::NetPolicy,     ServiceId::Init,      2, 50_000),
    AuthEdge::new(ServiceId::NetPolicy,     ServiceId::Network,   2, 50_000),
    AuthEdge::new(ServiceId::Network,       ServiceId::NetPolicy, 2, 50_000),
];

const _: () = assert!(
    ServiceId::ExoShield as u8 == 10,
    "ExoShield must remain at ServiceId 10 (Strata Wave 5 invariant)"
);

const _: () = assert!(
    AUTHORIZED_GRAPH.len() == 122,
    "ExoCordon DAG must remain an exact mirror of the 122 kernel ipc_policy.rs pairs"
);

/// Refill interval for per-edge quotas (1 second in monotonic nanoseconds).
const REFILL_INTERVAL_NS: u64 = 1_000_000_000;
static LAST_REFILL_NS: AtomicU64 = AtomicU64::new(0);

/// Dynamic runtime PID -> ServiceId table.
///
/// Lock-free encoding: `pid (bits 0..32) | service_id (bits 32..40)`. `0` = free slot.
const MAX_DYNAMIC_SERVICES: usize = 64;
static DYNAMIC_PIDS: [AtomicU64; MAX_DYNAMIC_SERVICES] = {
    const Z: AtomicU64 = AtomicU64::new(0);
    [Z; MAX_DYNAMIC_SERVICES]
};

/// Dynamic endpoint -> ServiceId table (separates endpoint IDs from PIDs).
///
/// Lock-free encoding: `endpoint (bits 0..32) | service_id (bits 32..40)`. `0` = free slot.
static ENDPOINT_CLASSES: [AtomicU64; MAX_DYNAMIC_SERVICES] = {
    const Z: AtomicU64 = AtomicU64::new(0);
    [Z; MAX_DYNAMIC_SERVICES]
};

/// Owner PID corresponding to each slot in `ENDPOINT_CLASSES`. `0` = free/unowned.
static ENDPOINT_OWNERS: [AtomicU32; MAX_DYNAMIC_SERVICES] = {
    const Z: AtomicU32 = AtomicU32::new(0);
    [Z; MAX_DYNAMIC_SERVICES]
};

/// Associates a runtime PID with a `ServiceId`.
///
/// - Rejects reserved PIDs (`<= 2`) and reserved classes (`Init`, `IpcBroker`).
/// - Allows multiple distinct PIDs for multi-instance driver classes (`VirtioDrivers`).
/// - Rejects hijacking of a singleton `ServiceId` already owned by another PID.
pub fn register_pid(pid: Pid, id: ServiceId) -> bool {
    if pid <= 2 || id == ServiceId::Init || id == ServiceId::IpcBroker {
        return false;
    }
    let packed = (pid as u64) | ((id as u8 as u64) << 32);
    for slot in DYNAMIC_PIDS.iter() {
        let cur = slot.load(Ordering::Acquire);
        if cur != 0 {
            let slot_pid = cur as u32;
            let slot_id = (cur >> 32) as u8;
            if slot_pid == pid {
                return slot_id == id as u8;
            }
            if slot_id == id as u8 && !id.is_multi_instance() {
                return false;
            }
        }
    }
    for slot in DYNAMIC_PIDS.iter() {
        if slot
            .compare_exchange(0, packed, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
    false
}

/// Associates a routable endpoint ID with its `ServiceId` and owning PID.
///
/// Rejects endpoint `0` or attempts by another PID to hijack a live endpoint.
pub fn register_endpoint(endpoint: u32, owner_pid: Pid, id: ServiceId) -> bool {
    if endpoint == 0 || owner_pid == 0 {
        return false;
    }
    let packed = (endpoint as u64) | ((id as u8 as u64) << 32);
    for i in 0..MAX_DYNAMIC_SERVICES {
        let cur = ENDPOINT_CLASSES[i].load(Ordering::Acquire);
        if cur != 0 && cur as u32 == endpoint {
            let cur_owner = ENDPOINT_OWNERS[i].load(Ordering::Acquire);
            if cur_owner != 0 && cur_owner != owner_pid {
                return false;
            }
            ENDPOINT_CLASSES[i].store(packed, Ordering::Release);
            ENDPOINT_OWNERS[i].store(owner_pid, Ordering::Release);
            return true;
        }
    }
    for i in 0..MAX_DYNAMIC_SERVICES {
        if ENDPOINT_CLASSES[i]
            .compare_exchange(0, packed, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            ENDPOINT_OWNERS[i].store(owner_pid, Ordering::Release);
            return true;
        }
    }
    false
}

/// Removes `pid` from `DYNAMIC_PIDS` and releases all dynamic endpoint bindings owned
/// by `pid`, enabling clean service restart after crash or ExoPhoenix respawn.
pub fn unregister_pid(pid: Pid) -> usize {
    if pid <= 2 {
        return 0;
    }
    let mut removed = 0usize;
    for slot in DYNAMIC_PIDS.iter() {
        let cur = slot.load(Ordering::Acquire);
        if cur != 0 && cur as u32 == pid
            && slot
                .compare_exchange(cur, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            removed += 1;
        }
    }
    for i in 0..MAX_DYNAMIC_SERVICES {
        if ENDPOINT_OWNERS[i].load(Ordering::Acquire) == pid {
            ENDPOINT_OWNERS[i].store(0, Ordering::Release);
            ENDPOINT_CLASSES[i].store(0, Ordering::Release);
            removed += 1;
        }
    }
    removed
}

fn dynamic_service_id_of(pid: Pid) -> Option<ServiceId> {
    for slot in DYNAMIC_PIDS.iter() {
        let cur = slot.load(Ordering::Acquire);
        if cur != 0 && cur as u32 == pid {
            return ServiceId::from_u8((cur >> 32) as u8);
        }
    }
    None
}

/// Returns the live registered PID for `id`, if registered dynamically.
pub fn live_pid_of(id: ServiceId) -> Option<Pid> {
    let want = id as u8;
    for slot in DYNAMIC_PIDS.iter() {
        let cur = slot.load(Ordering::Acquire);
        if cur != 0 && ((cur >> 32) as u8) == want {
            return Some(cur as u32);
        }
    }
    None
}

/// Returns the owning PID registered for `endpoint` in `ENDPOINT_CLASSES`, if any.
pub fn endpoint_owner_of(endpoint: u32) -> Option<Pid> {
    if endpoint == 0 {
        return None;
    }
    for i in 0..MAX_DYNAMIC_SERVICES {
        let cur = ENDPOINT_CLASSES[i].load(Ordering::Acquire);
        if cur != 0 && cur as u32 == endpoint {
            let owner = ENDPOINT_OWNERS[i].load(Ordering::Acquire);
            if owner != 0 {
                return Some(owner);
            }
        }
    }
    None
}

/// Resolves a destination **endpoint ID** to its `ServiceId`.
///
/// Checks dynamic registrations first, then falls back to the 19 canonical well-known
/// endpoint IDs defined across `libs/exo-wire/src/ipc.rs` and the Stratum 1 servers:
/// - `1`  `init_server`, `2` `ipc_router`, `3` `vfs_server`, `4` `crypto_server`,
/// - `5`  `memory_server`, `6` `device_server`, `7` `network_server`, `8` `scheduler_server`,
/// - `10` `exo_shield`, `11` `input_server`, `12` `tty_server`,
/// - `13`/`14`/`15`/`21` `virtio`/`net`/`loopback`/`e1000` drivers,
/// - `16` `audio_server`, `17` `ps2_driver`, `18` `usb_server`, `19` `net_policy_server`,
///   `20` `fb_server`.
///
/// Endpoint IDs are strictly distinct from `ServiceId` discriminants and PIDs:
/// e.g. endpoint `3` is `Vfs`, endpoint `4` is `Crypto`, and endpoint `5` is `Memory`.
pub fn service_id_of_endpoint(endpoint: u32) -> Option<ServiceId> {
    if endpoint == 0 {
        return None;
    }
    for slot in ENDPOINT_CLASSES.iter() {
        let cur = slot.load(Ordering::Acquire);
        if cur != 0 && cur as u32 == endpoint {
            return ServiceId::from_u8((cur >> 32) as u8);
        }
    }
    match endpoint as u64 {
        1 => Some(ServiceId::Init),
        2 => Some(ServiceId::IpcBroker),
        3 => Some(ServiceId::Vfs),
        syscall::CRYPTO_SERVER_ENDPOINT => Some(ServiceId::Crypto),
        5 => Some(ServiceId::Memory),
        6 => Some(ServiceId::Device),
        syscall::NETWORK_SERVER_ENDPOINT => Some(ServiceId::Network),
        8 => Some(ServiceId::Scheduler),
        10 => Some(ServiceId::ExoShield),
        syscall::INPUT_SERVER_ENDPOINT => Some(ServiceId::Input),
        syscall::TTY_SERVER_ENDPOINT => Some(ServiceId::Tty),
        syscall::VIRTIO_DRIVERS_ENDPOINT
        | syscall::VIRTIO_NET_ENDPOINT
        | syscall::LOOPBACK_DRIVER_ENDPOINT
        | syscall::E1000_DRIVER_ENDPOINT => Some(ServiceId::VirtioDrivers),
        syscall::AUDIO_SERVER_ENDPOINT => Some(ServiceId::Audio),
        syscall::PS2_DRIVER_IRQ_CHANNEL => Some(ServiceId::Ps2),
        syscall::USB_SERVER_ENDPOINT => Some(ServiceId::Usb),
        syscall::NET_POLICY_SERVER_ENDPOINT => Some(ServiceId::NetPolicy),
        syscall::FB_SERVER_ENDPOINT => Some(ServiceId::Fb),
        _ => None,
    }
}

/// Resolves a sender **PID** to its `ServiceId`.
///
/// - On bare-metal (`target_os = "none"`): queries the kernel-attested class via
///   `exo_syscall_abi::peer_service_class(pid)` first, falling back only to
///   kernel-verified dynamic registrations. Never guesses privileged identities from
///   arbitrary PID numbers.
/// - On host unit tests (`not(target_os = "none")`): checks dynamic registrations first,
///   then maps `ServiceId` discriminants (`1..=18`) directly for isolated DAG tests.
pub fn service_id_of(raw: Pid) -> Option<ServiceId> {
    if raw == 0 {
        return None;
    }
    if raw == 1 {
        return Some(ServiceId::Init);
    }
    if raw == 2 {
        return Some(ServiceId::IpcBroker);
    }

    #[cfg(target_os = "none")]
    {
        let kernel_class = syscall::peer_service_class(raw);
        if let Some(id) = ServiceId::from_kernel_class(kernel_class) {
            return Some(id);
        }
        dynamic_service_id_of(raw)
    }

    #[cfg(not(target_os = "none"))]
    {
        if let Some(id) = dynamic_service_id_of(raw) {
            return Some(id);
        }
        ServiceId::from_u8(raw as u8)
    }
}

pub fn find_edge(src: ServiceId, dst: ServiceId) -> Option<&'static AuthEdge> {
    AUTHORIZED_GRAPH
        .iter()
        .find(|edge| edge.src == src && edge.dst == dst && edge.depth_max != 0)
}

fn maybe_refill_quotas_at(now_ns: u64) {
    let last = LAST_REFILL_NS.load(Ordering::Relaxed);
    if last != 0 && now_ns.saturating_sub(last) < REFILL_INTERVAL_NS {
        return;
    }
    if LAST_REFILL_NS
        .compare_exchange(last, now_ns, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    if last == 0 {
        return;
    }

    for edge in AUTHORIZED_GRAPH.iter() {
        let current = edge.quota_left.load(Ordering::Acquire);
        let refill = (edge.quota_default / 10).max(1);
        let new_val = current.saturating_add(refill).min(edge.quota_default);
        edge.quota_left.store(new_val, Ordering::Release);
    }
}

/// Checks ExoCordon authorization and consumes quota for a `(src, dst)` service pair.
pub fn check_ipc_classes(src: ServiceId, dst: ServiceId) -> Result<(), IpcError> {
    maybe_refill_quotas_at(crate::monotonic_ns());
    if src == ServiceId::IpcBroker {
        return Ok(());
    }
    let edge = find_edge(src, dst).ok_or(IpcError::UnauthorizedPath)?;
    edge.consume_quota()
}

/// Checks ExoCordon authorization between two PIDs.
pub fn check_ipc(src: Pid, dst: Pid) -> Result<(), IpcError> {
    let src = service_id_of(src).ok_or(IpcError::UnknownService)?;
    let dst = service_id_of(dst).ok_or(IpcError::UnknownService)?;
    check_ipc_classes(src, dst)
}

#[cfg(not(target_os = "none"))]
pub fn reset_quotas() {
    LAST_REFILL_NS.store(0, Ordering::Release);
    for edge in AUTHORIZED_GRAPH.iter() {
        edge.quota_left.store(edge.quota_default, Ordering::Release);
    }
}

#[cfg(not(target_os = "none"))]
pub fn reset_dynamic_state() {
    for slot in DYNAMIC_PIDS.iter() {
        slot.store(0, Ordering::Release);
    }
    for i in 0..MAX_DYNAMIC_SERVICES {
        ENDPOINT_CLASSES[i].store(0, Ordering::Release);
        ENDPOINT_OWNERS[i].store(0, Ordering::Release);
    }
}

#[cfg(not(target_os = "none"))]
pub fn remaining_quota(src: Pid, dst: Pid) -> Option<u64> {
    let src = service_id_of(src)?;
    let dst = service_id_of(dst)?;
    find_edge(src, dst).map(|edge| edge.quota_left.load(Ordering::Acquire))
}
