use core::sync::atomic::{AtomicU64, Ordering};

pub type Pid = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcError {
    UnknownService,
    UnauthorizedPath,
    QuotaExhausted,
}

/// Ring 1 service identifiers.
///
/// FIX-EXOCORDON-01: added Input(11), Tty(12), Fb(13), Exosh(14), and Ps2(15)
/// services that were absent from the initial DAG. Without these ServiceIds,
/// any IPC from/to these services systematically returned
/// `IpcError::UnknownService`, blocking the tty→fb display pipeline, input
/// chain, and shell interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ServiceId {
    Init           = 1,
    IpcBroker      = 2,
    Memory         = 3,
    Vfs            = 4,
    Crypto         = 5,
    Device         = 6,
    Network        = 7,
    Scheduler      = 8,
    VirtioDrivers  = 9,
    ExoShield      = 10,
    // ── FIX-EXOCORDON-01 additions ───────────────────────────────────────────
    Input          = 11,  // input_server  — PS/2 + USB HID input hub
    Tty            = 12,  // tty_server    — line discipline, pty, vt100
    Fb             = 13,  // fb_server     — Ring 1 GOP framebuffer
    Exosh          = 14,  // exosh         — interactive shell
    Ps2            = 15,  // ps2_driver    — PS/2 keyboard/mouse driver
    Audio          = 16,  // audio_server  — Ring 1 system audio
    Usb            = 17,  // usb_server    — xHCI controller / USB devices
    ExoCompositor  = 18,  // exo_compositor — isolated Stratum 2 Wayland compositor
}

impl ServiceId {
    pub fn from_u8(v: u8) -> Option<Self> {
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
            _  => None,
        }
    }
}

/// Resolves a canonical service name to its ServiceId.
///
/// FIX-EXOCORDON-03: same table as the kernel
/// (`kernel/src/syscall/table.rs::service_class_for_endpoint_name`) so that
/// router and kernel classification stay identical.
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
        b"exo_compositor" | b"exo_compositor_input" => Some(ServiceId::ExoCompositor),
        _ => None,
    }
}

#[repr(C)]
pub struct AuthEdge {
    pub src: ServiceId,
    pub dst: ServiceId,
    pub depth_max: u8,
    #[allow(dead_code)]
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

/// ExoCordon DAG — EXACT mirror of `kernel/src/security/ipc_policy.rs::POLICY`.
///
/// FIX-EXOCORDON-01: the original DAG only contained 5 edges, silently blocking
/// 46/51 paths (display pipeline, input chain, exosh↔services).
///
/// FIX-EXOCORDON-02 (exoos_ipc_incoherences.md §1, Security_Application_Audit
/// GAP-03): strict alignment with the 51 pairs of the kernel policy.
/// RULE IPC-01: the DAG is an OVERLAY on the kernel policy, not a replacement
/// — it must neither open a path that the kernel rejects directly (since the
/// router, being IpcBroker, would launder the path), nor close a path that the
/// kernel allows. The 9 out-of-policy edges (Init→Network/Input/Tty/Fb/Exosh,
/// ExoShield→Memory/Vfs/Device, Exosh→Vfs) were removed and the 16 missing
/// kernel pairs were added. The IpcBroker→ExoShield edge (violation auditing)
/// is covered by the src==IpcBroker wildcard in check_ipc(), identical to
/// kernel behavior (check_direct_ipc).
///
/// Quota conventions (router-local QoS, no kernel equivalent):
///   10_000   — critical services (init, security)
///   50_000   — infrastructure services (fs, crypto, network)
///   100_000  — display/input services (tty, fb, input)
///   500_000+ — drivers and shell (high throughput)
static AUTHORIZED_GRAPH: [AuthEdge; 118] = [
    // ── Init ↔ core services (requests + replies) ────────────────────────────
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

    // ── Device ↔ drivers and peripherals ─────────────────────────────────────
    AuthEdge::new(ServiceId::Device,    ServiceId::VirtioDrivers, 1, 1_000_000),
    AuthEdge::new(ServiceId::VirtioDrivers, ServiceId::Device,    1, 1_000_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Input,         2, 100_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Device,        2, 100_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Ps2,           2, 100_000),
    AuthEdge::new(ServiceId::Ps2,       ServiceId::Device,        2, 100_000),

    // ── Input chain: Ps2 ↔ Input ↔ Tty ───────────────────────────────────────
    AuthEdge::new(ServiceId::Ps2,       ServiceId::Input,         4, 500_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Ps2,           2, 100_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Tty,           4, 100_000),
    AuthEdge::new(ServiceId::Tty,       ServiceId::Input,         2, 100_000),

    // ── Display pipeline: Tty ↔ Fb, Device ↔ Fb ──────────────────────────────
    AuthEdge::new(ServiceId::Tty,       ServiceId::Fb,            4, 500_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::Tty,           2, 100_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Fb,            2, 100_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::Device,        2, 100_000),

    // ── Tty ↔ Vfs (session log, device files) ────────────────────────────────
    AuthEdge::new(ServiceId::Tty,       ServiceId::Vfs,           2, 100_000),
    AuthEdge::new(ServiceId::Vfs,       ServiceId::Tty,           2, 100_000),

    // ── ExoShield ↔ monitored services ───────────────────────────────────────
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Crypto,        2, 50_000),
    AuthEdge::new(ServiceId::Crypto,    ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Input,         2, 100_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::ExoShield,     2, 100_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Tty,           2, 100_000),
    AuthEdge::new(ServiceId::Tty,       ServiceId::ExoShield,     2, 100_000),

    // ── exosh shell ↔ authorized services ────────────────────────────────────
    AuthEdge::new(ServiceId::Exosh,     ServiceId::IpcBroker,     4, 500_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Crypto,        2, 100_000),
    AuthEdge::new(ServiceId::Crypto,    ServiceId::Exosh,         2, 100_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Input,         2, 100_000),
    AuthEdge::new(ServiceId::Input,     ServiceId::Exosh,         2, 100_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::Tty,           4, 500_000),
    AuthEdge::new(ServiceId::Tty,       ServiceId::Exosh,         4, 500_000),
    AuthEdge::new(ServiceId::Exosh,     ServiceId::ExoShield,     2, 50_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Exosh,         2, 50_000),

    // ── Network ↔ device/drivers ─────────────────────────────────────────────
    AuthEdge::new(ServiceId::Network,   ServiceId::Device,        2, 100_000),
    AuthEdge::new(ServiceId::Device,    ServiceId::Network,       2, 100_000),
    AuthEdge::new(ServiceId::Network,   ServiceId::VirtioDrivers, 1, 1_000_000),
    AuthEdge::new(ServiceId::VirtioDrivers, ServiceId::Network,   1, 1_000_000),

    // ── Audio ↔ authorized services (SPEC-AUDIO-STRATA) ──────────────────────
    AuthEdge::new(ServiceId::Init,      ServiceId::Audio,         2, 10_000),
    AuthEdge::new(ServiceId::Audio,     ServiceId::Init,          2, 10_000),
    AuthEdge::new(ServiceId::Tty,       ServiceId::Audio,         2, 100_000),
    AuthEdge::new(ServiceId::Audio,     ServiceId::Tty,           2, 100_000),
    AuthEdge::new(ServiceId::ExoShield, ServiceId::Audio,         2, 50_000),
    AuthEdge::new(ServiceId::Audio,     ServiceId::ExoShield,     2, 50_000),

    // ── USB ↔ authorized services (SPEC-USB-STRATA) ──────────────────────────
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

    // ── Input <-> Fb (exact alignment with ipc_policy.rs::POLICY) ────────────
    AuthEdge::new(ServiceId::Input,     ServiceId::Fb,            2, 100_000),
    AuthEdge::new(ServiceId::Fb,        ServiceId::Input,         2, 100_000),

    // ── Exosh <-> core & UI services (FIX-03: narrowed critical edges) ───────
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

    // ── Init <-> remaining Ring 1 & shell services ───────────────────────────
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

    // ── ExoShield <-> monitored Ring 1 services ──────────────────────────────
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
    // ── S5B: ExoCompositor <-> Fb/Input/Init/ExoShield/Memory/Exosh ─────────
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
];

const _: () = assert!(
    ServiceId::ExoShield as u8 == 10,
    "ExoShield doit rester à l'identifiant 10 (invariant Strata vague 5)"
);

// FIX-EXOCORDON-02: strict mirror — same cardinality as the kernel policy.
// kernel/src/security/ipc_policy.rs verifies `POLICY.len() == 118`; any
// evolution of the kernel policy must be mirrored here (and vice versa).
const _: () = assert!(
    AUTHORIZED_GRAPH.len() == 118,
    "DAG ExoCordon doit rester le miroir exact des 118 paires de ipc_policy.rs"
);

static LAST_REFILL_TSC: AtomicU64 = AtomicU64::new(0);
const REFILL_INTERVAL_TSC: u64 = 3_000_000_000;

/// Dynamic PID→ServiceId table (FIX-EXOCORDON-03).
///
/// Ring 1 PIDs are assigned dynamically by init_server according to the actual
/// order of Strata waves — the static table below therefore cannot accurately
/// classify a runtime sender. Like the kernel (SERVICE_REGISTRY populated at
/// SYS_IPC_CREATE), the router records the pid→service mapping when a service
/// announces itself via IPC_MSG_REGISTER (after validation against the kernel
/// registry, see FIX-REGISTRY-SYNC).
///
/// Lock-free encoding: AtomicU64 slot = pid (bits 0..32) | service_id (bits 32..40).
/// 0 = free slot.
const MAX_DYNAMIC_SERVICES: usize = 64;
static DYNAMIC_PIDS: [AtomicU64; MAX_DYNAMIC_SERVICES] = {
    const Z: AtomicU64 = AtomicU64::new(0);
    [Z; MAX_DYNAMIC_SERVICES]
};

/// Associates a runtime PID with a ServiceId. Returns false if the table is full,
/// if the PID/class is reserved, or if a different identity is already registered.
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
            if slot_id == id as u8 {
                // Prevent another PID from hijacking an already assigned ServiceId.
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

fn dynamic_service_id_of(pid: Pid) -> Option<ServiceId> {
    for slot in DYNAMIC_PIDS.iter() {
        let cur = slot.load(Ordering::Acquire);
        if cur != 0 && cur as u32 == pid {
            return ServiceId::from_u8((cur >> 32) as u8);
        }
    }
    None
}

/// Returns the live registered PID for `id` (or its static convention fallback).
pub fn live_pid_of(id: ServiceId) -> Pid {
    let want = id as u8;
    for slot in DYNAMIC_PIDS.iter() {
        let cur = slot.load(Ordering::Acquire);
        if cur != 0 && ((cur >> 32) as u8) == want {
            return cur as u32;
        }
    }
    id as u32
}

/// Resolves a PID (or fixed endpoint) to a ServiceId.
///
/// FIX-EXOCORDON-01: added mappings 11–15 (Input, Tty, Fb, Exosh, Ps2).
/// FIX-EXOCORDON-03: the dynamic table (populated by IPC_MSG_REGISTER) takes
/// precedence over the static convention; added fixed endpoint 20
/// (FB_SERVER_ENDPOINT) for resolving destinations addressed by endpoint.
pub fn service_id_of(raw: Pid) -> Option<ServiceId> {
    if let Some(id) = dynamic_service_id_of(raw) {
        return Some(id);
    }
    match raw {
        1  => Some(ServiceId::Init),
        2  => Some(ServiceId::IpcBroker),
        3  => Some(ServiceId::Memory),
        4  => Some(ServiceId::Vfs),
        5  => Some(ServiceId::Crypto),
        6  => Some(ServiceId::Device),
        7  => Some(ServiceId::Network),
        8  => Some(ServiceId::Scheduler),
        9  => Some(ServiceId::VirtioDrivers),
        10 => Some(ServiceId::ExoShield),
        11 => Some(ServiceId::Input),
        12 => Some(ServiceId::Tty),
        13 => Some(ServiceId::Fb),
        14 => Some(ServiceId::Exosh),
        15 => Some(ServiceId::Ps2),
        16 => Some(ServiceId::Audio),
        17 | 18 => Some(ServiceId::Usb),
        20 => Some(ServiceId::Fb), // FB_SERVER_ENDPOINT (syscall_abi)
        _  => None,
    }
}

pub fn find_edge(src: ServiceId, dst: ServiceId) -> Option<&'static AuthEdge> {
    AUTHORIZED_GRAPH
        .iter()
        .find(|edge| edge.src == src && edge.dst == dst && edge.depth_max != 0)
}

#[inline(always)]
pub fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: local TSC read, with no memory side effects.
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nostack, nomem),
        );
    }
    ((hi as u64) << 32) | lo as u64
}

fn maybe_refill_quotas() {
    let now = read_tsc();
    let last = LAST_REFILL_TSC.load(Ordering::Relaxed);
    if now.wrapping_sub(last) < REFILL_INTERVAL_TSC {
        return;
    }
    if LAST_REFILL_TSC
        .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    for edge in AUTHORIZED_GRAPH.iter() {
        let current = edge.quota_left.load(Ordering::Acquire);
        let refill = (edge.quota_default / 10).max(1);
        let new_val = current.saturating_add(refill).min(edge.quota_default);
        edge.quota_left.store(new_val, Ordering::Release);
    }
}

pub fn check_ipc(src: Pid, dst: Pid) -> Result<(), IpcError> {
    maybe_refill_quotas();
    let src = service_id_of(src).ok_or(IpcError::UnknownService)?;
    let dst = service_id_of(dst).ok_or(IpcError::UnknownService)?;
    if src == ServiceId::IpcBroker {
        return Ok(());
    }
    let edge = find_edge(src, dst).ok_or(IpcError::UnauthorizedPath)?;
    edge.consume_quota()
}

#[cfg(not(target_os = "none"))]
pub fn reset_quotas() {
    LAST_REFILL_TSC.store(0, Ordering::Release);
    for edge in AUTHORIZED_GRAPH.iter() {
        edge.quota_left.store(edge.quota_default, Ordering::Release);
    }
}

#[cfg(not(target_os = "none"))]
pub fn remaining_quota(src: Pid, dst: Pid) -> Option<u64> {
    let src = service_id_of(src)?;
    let dst = service_id_of(dst)?;
    find_edge(src, dst).map(|edge| edge.quota_left.load(Ordering::Acquire))
}
