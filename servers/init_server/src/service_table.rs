use super::Service;

pub const SERVICE_COUNT: usize = 21;

pub struct ServiceMetadata {
    pub name: &'static str,
    pub bin_path: &'static [u8],
    pub requires: &'static [&'static str],
    pub requires_optional: &'static [&'static str],
    pub ready_timeout_ms: u64,
    pub critical: bool,
}

const NO_DEPS: &[&str] = &[];
const DEPS_MEMORY: &[&str] = &["ipc_router"];
const DEPS_VFS: &[&str] = &["ipc_router", "memory_server"];
const DEPS_CRYPTO: &[&str] = &["ipc_router", "vfs_server"];
const DEPS_DEVICE: &[&str] = &["ipc_router", "memory_server"];
const DEPS_VIRTIO: &[&str] = &["ipc_router", "device_server"];
const DEPS_NET_DRIVER: &[&str] = &["ipc_router", "device_server"];
const DEPS_LOOPBACK: &[&str] = &["ipc_router"];
const DEPS_NETWORK: &[&str] = &["ipc_router", "vfs_server", "device_server"];
const OPT_DEPS_NETWORK: &[&str] = &["e1000_driver", "virtio_net_driver", "loopback_driver"];
// Network/TLS plan phase 4: the Arbiter pushes admissions into network_server.
const DEPS_NET_POLICY: &[&str] = &["ipc_router", "vfs_server", "network_server"];
const DEPS_SCHEDULER: &[&str] = &["ipc_router", "memory_server"];
const DEPS_INPUT: &[&str] = &["ipc_router", "device_server"];
const DEPS_FB: &[&str] = &["ipc_router", "device_server"];
const DEPS_TTY: &[&str] = &["ipc_router", "input_server", "fb_server", "vfs_server"];
const DEPS_PS2: &[&str] = &["ipc_router", "device_server", "input_server", "tty_server"];
const DEPS_AUDIO: &[&str] = &["ipc_router", "device_server"];
const DEPS_USB: &[&str] = &["ipc_router", "device_server"];
const DEPS_EXO_COMPOSITOR: &[&str] = &["ipc_router", "fb_server", "vfs_server"];
// STRATA-SEC-01: exosh MUST wait for exo_shield (wave 5 -> wave 6).
// exosh cannot become interactive before NGAV monitoring is active.
const DEPS_EXOSH: &[&str] = &[
    "ipc_router",
    "tty_server",
    "ps2_driver",
    "vfs_server",
    "exo_shield", // REQUIRED: exosh starts after SHIELD_READY (wave 6)
];
const DEPS_EXO_SHIELD: &[&str] = &[
    "ipc_router",
    "memory_server",
    "vfs_server",
    "crypto_server",
    "device_server",
    "input_server",
    "fb_server",
    "tty_server",
    "ps2_driver",
    // "exosh" REMOVED: exo_shield precedes exosh (Strata wave 5 invariant)
];
const OPT_DEPS_EXO_SHIELD: &[&str] = &["virtio_drivers", "network_server", "scheduler_server"];

pub const INIT_SERVER_BIN: &[u8] = b"/sbin/exo-init-server\0";
pub const IPC_ROUTER_BIN: &[u8] = b"/sbin/exo-ipc-router\0";
pub const MEMORY_SERVER_BIN: &[u8] = b"/sbin/exo-memory-server\0";
pub const VFS_SERVER_BIN: &[u8] = b"/sbin/exo-vfs-server\0";
pub const CRYPTO_SERVER_BIN: &[u8] = b"/sbin/exo-crypto-server\0";
pub const DEVICE_SERVER_BIN: &[u8] = b"/sbin/exo-device-server\0";
pub const VIRTIO_DRIVERS_BIN: &[u8] = b"/sbin/exo-virtio-drivers\0";
pub const E1000_DRIVER_BIN: &[u8] = b"/sbin/exo-e1000-driver\0";
pub const VIRTIO_NET_DRIVER_BIN: &[u8] = b"/sbin/exo-virtio-net-driver\0";
pub const LOOPBACK_DRIVER_BIN: &[u8] = b"/sbin/exo-loopback-driver\0";
pub const NETWORK_SERVER_BIN: &[u8] = b"/sbin/exo-network-server\0";
pub const SCHEDULER_SERVER_BIN: &[u8] = b"/sbin/exo-scheduler-server\0";
pub const INPUT_SERVER_BIN: &[u8] = b"/sbin/exo-input-server\0";
pub const FB_SERVER_BIN: &[u8] = b"/sbin/exo-fb-server\0";
pub const TTY_SERVER_BIN: &[u8] = b"/sbin/exo-tty-server\0";
pub const PS2_DRIVER_BIN: &[u8] = b"/sbin/exo-ps2-input\0";
pub const EXOSH_BIN: &[u8] = b"/bin/exosh\0";
pub const EXO_SHIELD_BIN: &[u8] = b"/sbin/exo-shield\0";
pub const AUDIO_SERVER_BIN: &[u8] = b"/sbin/exo-audio-server\0";
pub const USB_SERVER_BIN: &[u8] = b"/sbin/exo-usb-server\0";
pub const EXO_COMPOSITOR_BIN: &[u8] = b"/sbin/exo-compositor\0";
pub const NET_POLICY_SERVER_BIN: &[u8] = b"/sbin/exo-net-policy-server\0";

pub const CANONICAL_SERVICES: [ServiceMetadata; SERVICE_COUNT] = [
    ServiceMetadata {
        name: "ipc_router",
        bin_path: IPC_ROUTER_BIN,
        requires: NO_DEPS,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 15_000,
        critical: true,
    },
    ServiceMetadata {
        name: "memory_server",
        bin_path: MEMORY_SERVER_BIN,
        requires: DEPS_MEMORY,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 15_000,
        critical: true,
    },
    ServiceMetadata {
        name: "vfs_server",
        bin_path: VFS_SERVER_BIN,
        requires: DEPS_VFS,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 30_000,
        critical: true,
    },
    ServiceMetadata {
        name: "device_server",
        bin_path: DEVICE_SERVER_BIN,
        requires: DEPS_DEVICE,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: true,
    },
    ServiceMetadata {
        name: "input_server",
        bin_path: INPUT_SERVER_BIN,
        requires: DEPS_INPUT,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: true,
    },
    ServiceMetadata {
        name: "fb_server",
        bin_path: FB_SERVER_BIN,
        requires: DEPS_FB,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: true,
    },
    ServiceMetadata {
        name: "tty_server",
        bin_path: TTY_SERVER_BIN,
        requires: DEPS_TTY,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 30_000,
        critical: true,
    },
    ServiceMetadata {
        name: "ps2_driver",
        bin_path: PS2_DRIVER_BIN,
        requires: DEPS_PS2,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: true,
    },
    // STRATA-SEC-01: wave 5 — last Ring1 server, initial scan.
    ServiceMetadata {
        name: "exo_shield",
        bin_path: EXO_SHIELD_BIN,
        requires: DEPS_EXO_SHIELD,
        requires_optional: OPT_DEPS_EXO_SHIELD,
        ready_timeout_ms: 90_000,
        critical: true,
    },
    ServiceMetadata {
        name: "crypto_server",
        bin_path: CRYPTO_SERVER_BIN,
        requires: DEPS_CRYPTO,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 90_000,
        critical: true,
    },
    ServiceMetadata {
        name: "virtio_drivers",
        bin_path: VIRTIO_DRIVERS_BIN,
        requires: DEPS_VIRTIO,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: false,
    },
    ServiceMetadata {
        name: "e1000_driver",
        bin_path: E1000_DRIVER_BIN,
        requires: DEPS_NET_DRIVER,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: false,
    },
    ServiceMetadata {
        name: "virtio_net_driver",
        bin_path: VIRTIO_NET_DRIVER_BIN,
        requires: DEPS_NET_DRIVER,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: false,
    },
    ServiceMetadata {
        name: "loopback_driver",
        bin_path: LOOPBACK_DRIVER_BIN,
        requires: DEPS_LOOPBACK,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 15_000,
        critical: false,
    },
    ServiceMetadata {
        name: "network_server",
        bin_path: NETWORK_SERVER_BIN,
        requires: DEPS_NETWORK,
        requires_optional: OPT_DEPS_NETWORK,
        ready_timeout_ms: 60_000,
        critical: false,
    },
    // Network/TLS plan phase 4: network policy Arbiter. Not critical: without it
    // the Engine stays frozen (loopback only), which is the fail-closed outcome.
    ServiceMetadata {
        name: "net_policy_server",
        bin_path: NET_POLICY_SERVER_BIN,
        requires: DEPS_NET_POLICY,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 30_000,
        critical: false,
    },
    ServiceMetadata {
        name: "scheduler_server",
        bin_path: SCHEDULER_SERVER_BIN,
        requires: DEPS_SCHEDULER,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: false,
    },
    ServiceMetadata {
        name: "audio_server",
        bin_path: AUDIO_SERVER_BIN,
        requires: DEPS_AUDIO,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: false,
    },
    ServiceMetadata {
        name: "usb_server",
        bin_path: USB_SERVER_BIN,
        requires: DEPS_USB,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 20_000,
        critical: false,
    },
    // S5B: Isolated Stratum 2 Wayland compositor (std, zero MMIO, restartable independently of fb_server).
    ServiceMetadata {
        name: "exo_compositor",
        bin_path: EXO_COMPOSITOR_BIN,
        requires: DEPS_EXO_COMPOSITOR,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 30_000,
        critical: false,
    },
    // STRATA-SEC-01: wave 6 — shell after SHIELD_READY.
    ServiceMetadata {
        name: "exosh",
        bin_path: EXOSH_BIN,
        requires: DEPS_EXOSH,
        requires_optional: NO_DEPS,
        ready_timeout_ms: 30_000,
        critical: false,
    },
];

#[inline]
pub fn metadata(name: &str) -> Option<&'static ServiceMetadata> {
    let mut idx = 0usize;
    while idx < CANONICAL_SERVICES.len() {
        let service = &CANONICAL_SERVICES[idx];
        if service.name == name {
            return Some(service);
        }
        idx += 1;
    }
    None
}

#[inline]
pub fn runtime_running_mask(services: &[Service]) -> u64 {
    let mut mask = 0u64;
    let mut idx = 0usize;
    while idx < services.len() {
        if services[idx].current_pid() != 0 {
            mask |= 1u64 << idx;
        }
        idx += 1;
    }
    mask
}

#[inline]
pub fn runtime_index_by_name(services: &[Service], raw_name: &[u8]) -> Option<usize> {
    let mut idx = 0usize;
    while idx < services.len() {
        if name_matches(services[idx].name, raw_name) {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

#[inline]
pub fn name_matches(expected: &str, raw_name: &[u8]) -> bool {
    expected.as_bytes() == raw_name
}
