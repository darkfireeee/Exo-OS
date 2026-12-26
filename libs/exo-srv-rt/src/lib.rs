#![no_std]
//! `exo-srv-rt` — Shared `#![no_std]` micro-runtime for Exo-OS Ring 1 servers and drivers.
//!
//! Distinct from `libs/exo-rt` (which provides Ring 3 TLS `GenericTcb`, 0-syscall `SignalTcb`,
//! and `std`-substrate hooks). `exo-srv-rt` deduplicates CRT `_exo_ring1_entry`, `boot_log`,
//! `register_endpoint`, `recv_ipc_timeout`, `send_reply`, and `#[panic_handler]` across all
//! Ring 1 binaries.

pub mod entry;

use core::mem::size_of;
pub use entry::sigreturn_trampoline;
pub use exo_abi::*;
pub use exo_wire::*;

pub mod cap_abi {
    pub use exo_abi::cap::*;
}

pub mod display_abi {
    pub use exo_wire::display::*;
}

pub mod netgrant_abi {
    pub use exo_wire::netgrant::*;
}

/// Emits a kernel boot/service diagnostic message via `SYS_EXO_LOG` (`350`).
#[inline]
pub fn boot_log(msg: &[u8]) {
    unsafe {
        let _ = syscall3(SYS_EXO_LOG, msg.as_ptr() as u64, msg.len() as u64, 1);
    }
}

/// Registers a named Ring 1 IPC endpoint with the kernel/router.
#[inline]
pub fn register_endpoint(name: &[u8], endpoint_id: u64) -> bool {
    let rc = unsafe {
        syscall3(
            SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            endpoint_id,
        )
    };
    rc >= 0
}

/// Resolves a named Ring 1 IPC endpoint.
#[inline]
pub fn lookup_endpoint(name: &[u8]) -> Option<u64> {
    let rc = unsafe { syscall3(SYS_IPC_LOOKUP, name.as_ptr() as u64, name.len() as u64, 0) };
    if rc > 0 {
        Some(rc as u64)
    } else {
        None
    }
}

/// Receives a fixed-size `#[repr(C)]` request on `endpoint_id` with an even millisecond timeout.
/// Returns `Ok(false)` on `ETIMEDOUT`, `Ok(true)` on message receipt, or `Err(errno)`.
#[inline]
pub fn recv_ipc_timeout<T>(endpoint_id: u64, out: &mut T, timeout_ms_even: u64) -> Result<bool, i64> {
    let flags = if timeout_ms_even > 0 {
        IPC_FLAG_TIMEOUT | (timeout_ms_even & !1)
    } else {
        0
    };
    let rc = unsafe {
        syscall4(
            SYS_IPC_RECV,
            endpoint_id,
            out as *mut T as u64,
            size_of::<T>() as u64,
            flags,
        )
    };
    if rc == ETIMEDOUT {
        Ok(false)
    } else if rc < 0 {
        Err(rc)
    } else {
        Ok(true)
    }
}

/// Kernel-attested `ServiceClass` wire IDs (mirrors `kernel::security::ipc_policy::ServiceClass`).
pub const SVC_INIT_SERVER: u8 = 0;
pub const SVC_IPC_BROKER: u8 = 1;
pub const SVC_MEMORY_SERVER: u8 = 2;
pub const SVC_VFS_SERVER: u8 = 3;
pub const SVC_CRYPTO_SERVER: u8 = 4;
pub const SVC_DEVICE_SERVER: u8 = 5;
pub const SVC_NETWORK_SERVER: u8 = 6;
pub const SVC_SCHEDULER_SERVER: u8 = 7;
pub const SVC_INPUT_SERVER: u8 = 8;
pub const SVC_TTY_SERVER: u8 = 9;
pub const SVC_FB_SERVER: u8 = 10;
pub const SVC_PS2_DRIVER: u8 = 11;
pub const SVC_VIRTIO_DRIVER: u8 = 12;
pub const SVC_EXO_SHIELD: u8 = 13;
pub const SVC_EXOSH: u8 = 14;
pub const SVC_EXO_COMPOSITOR: u8 = 15;
pub const SVC_AUDIO_SERVER: u8 = 16;
pub const SVC_USB_SERVER: u8 = 17;
pub const SVC_NET_POLICY_SERVER: u8 = 18;
pub const SVC_UNKNOWN: u8 = 255;

/// Encodes a bounded `SYS_IPC_SEND` timeout flag word without colliding with
/// bit 1 (`IPC_FLAG_INJECT_SRC_PID = 0x0002`).
///
/// The kernel `sys_exo_ipc_send` uses bit 0 (`IPC_FLAG_TIMEOUT`) and bit 1
/// (`IPC_FLAG_INJECT_SRC_PID`) as control flags, and bits `2..64` as the timeout
/// in milliseconds. Passing an unmasked value such as `IPC_FLAG_TIMEOUT | 10`
/// accidentally sets bit 1 (`10 == 0b1010`), causing the kernel to overwrite
/// `payload[0..4]` with the broker's own PID.
#[inline]
pub const fn ipc_send_timeout_flags(timeout_ms: u64) -> u64 {
    if timeout_ms == 0 {
        IPC_FLAG_TIMEOUT
    } else {
        let masked = timeout_ms & !(IPC_FLAG_TIMEOUT | IPC_FLAG_INJECT_SRC_PID);
        let safe_ms = if masked == 0 { 4 } else { masked };
        IPC_FLAG_TIMEOUT | safe_ms
    }
}

/// Kernel Zero-Trust restriction flag mirrors (`kernel::security::zero_trust::restriction_flags`).
pub const EXO_RESTRICT_NO_NETWORK: u32 = 1 << 1;
pub const EXO_RESTRICT_SANDBOX_FULL: u32 = 1 << 5;
pub const EXO_RESTRICT_NO_PROCESS_CREATE: u32 = 1 << 7;
pub const EXO_RESTRICT_NO_RING1_CRITICAL_IPC: u32 = 1 << 10;
pub const EXO_RESTRICT_NO_INET: u32 = 1 << 11;

/// Queries the kernel-attested `ServiceClass` of `pid` (Ring 1 services / PID 1 only).
#[inline]
pub fn peer_service_class(pid: u32) -> u8 {
    if pid == 0 {
        return SVC_UNKNOWN;
    }
    if pid == 1 {
        return SVC_INIT_SERVER;
    }
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        // SAFETY: `SYS_EXO_PLEDGE(0, 2, pid)` is a read-only kernel query with scalar arguments.
        let rc = unsafe { syscall3(SYS_EXO_PLEDGE, 0, 2, pid as u64) };
        if rc >= 0 && rc <= 255 {
            rc as u8
        } else {
            SVC_UNKNOWN
        }
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    {
        SVC_UNKNOWN
    }
}

/// Queries the kernel Zero-Trust restriction mask of `pid` (Ring 1 services / PID 1 only).
#[inline]
pub fn peer_restrictions(pid: u32) -> u32 {
    if pid == 0 {
        return 0;
    }
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        // SAFETY: `SYS_EXO_PLEDGE(0, 3, pid)` is a read-only kernel query with scalar arguments.
        let rc = unsafe { syscall3(SYS_EXO_PLEDGE, 0, 3, pid as u64) };
        // Without an answer, the worst is assumed.
        if rc >= 0 { rc as u32 } else { u32::MAX }
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    {
        0
    }
}

/// A number that the process `pid` has and that no other one ever gets, unlike `pid`. `None` once it has ended, and for
/// callers that are not services of the system.
#[inline]
pub fn peer_identity(pid: u32) -> Option<u64> {
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        // SAFETY: `SYS_EXO_PLEDGE(0, 5, pid)` is a read-only kernel query with scalar arguments.
        let rc = unsafe { syscall3(SYS_EXO_PLEDGE, 0, 5, pid as u64) };
        u64::try_from(rc).ok().filter(|&identity| identity != 0)
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    {
        Some(pid as u64).filter(|&pid| pid != 0)
    }
}

/// Order `4` of `SYS_EXO_SHIELD_DRAIN`: a service tells `exo_shield` about one of its clients.
const SHIELD_REPORT: u64 = 4;
/// It has used the key of another client.
pub const SHIELD_REPORT_KEY_OF_ANOTHER: u32 = 0xC401;

/// Tells `exo_shield` what the client `pid` has tried, through the kernel: it never waits, and the report cannot be
/// forged by a program. Only the crypto server may.
#[inline]
pub fn report_to_shield(pid: u32, what: u32) {
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        // SAFETY: scalar arguments. A refusal changes nothing for the caller, that has already said no to its client.
        let _ = unsafe { syscall3(SYS_EXO_SHIELD_DRAIN, 0, what as u64, SHIELD_REPORT << 32 | pid as u64) };
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    let _ = (pid, what);
}

/// Queries the live runtime PID owning registered IPC `endpoint` (system services / PID 1 only).
///
/// Replaces hardcoded legacy PIDs (such as `CRYPTO_SERVER_PID = 5`) so clients remain
/// aligned with dynamic `init_server` PID assignment and ExoPhoenix cold respawns.
#[inline]
pub fn endpoint_owner_pid(endpoint: u64) -> Option<u32> {
    if endpoint == 0 {
        return None;
    }
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        // SAFETY: `SYS_EXO_PLEDGE(0, 4, endpoint)` is a read-only kernel query with scalar arguments.
        let rc = unsafe { syscall3(SYS_EXO_PLEDGE, 0, 4, endpoint) };
        if rc > 0 && rc <= u32::MAX as i64 {
            Some(rc as u32)
        } else {
            None
        }
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    {
        None
    }
}

/// Returns `true` iff `pid` holds one of the kernel-attested `ServiceClass` IDs in `allowed`.
#[inline]
pub fn peer_is_any_service(pid: u32, allowed: &[u8]) -> bool {
    if pid == 0 {
        return false;
    }
    let class = peer_service_class(pid);
    let mut i = 0usize;
    while i < allowed.len() {
        if allowed[i] == class {
            return true;
        }
        i += 1;
    }
    false
}

/// Sends a fixed-size `#[repr(C)]` reply to `destination` (PID or reply endpoint).
#[inline]
pub fn send_reply<T>(destination: u64, reply: &T) -> i64 {
    if destination == 0 {
        return 0;
    }
    unsafe {
        syscall6(
            SYS_IPC_SEND,
            destination,
            reply as *const T as u64,
            size_of::<T>() as u64,
            0,
            0,
            0,
        )
    }
}

/// Text for one call of the log, cut if it is too long.
struct LogLine {
    bytes: [u8; 256],
    used: usize,
}

impl core::fmt::Write for LogLine {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let room = &mut self.bytes[self.used..];
        let size = text.len().min(room.len());
        room[..size].copy_from_slice(&text.as_bytes()[..size]);
        self.used += size;
        Ok(())
    }
}

/// Says where and why a server stops. The place is a file of the server or of a library.
pub fn report_panic(banner: &[u8], info: &core::panic::PanicInfo) {
    use core::fmt::Write;
    if !banner.is_empty() {
        boot_log(banner);
    }
    let mut line = LogLine { bytes: [0; 256], used: 0 };
    let _ = match info.location() {
        Some(place) => writeln!(line, "panic at {}:{}: {}", place.file(), place.line(), info.message()),
        None => writeln!(line, "panic: {}", info.message()),
    };
    line.bytes[line.used - 1] = b'\n';
    boot_log(&line.bytes[..line.used]);
}

/// Ends a server that has panicked, so that `init_server` starts it again.
pub fn panic_exit(banner: &[u8], info: &core::panic::PanicInfo) -> ! {
    report_panic(banner, info);
    loop {
        // SAFETY: no argument is a pointer.
        unsafe {
            let _ = syscall1(SYS_EXIT, 1);
        }
    }
}

/// `#[panic_handler]` of a server for the host and `no_std`
/// (`#![cfg_attr(target_os = "none", no_std)]`): see [`panic_exit`].
#[macro_export]
macro_rules! ring1_panic_handler {
    ($banner:expr) => {
        #[cfg(all(target_os = "none", not(test)))]
        #[panic_handler]
        fn __exo_ring1_panic(info: &core::panic::PanicInfo) -> ! {
            $crate::panic_exit($banner, info)
        }
    };
}

/// `#[panic_handler]` of a `#![no_std]` server: see [`panic_exit`].
#[macro_export]
macro_rules! ring1_nostd_panic_handler {
    ($banner:expr) => {
        #[cfg(not(test))]
        #[panic_handler]
        fn __exo_ring1_panic(info: &core::panic::PanicInfo) -> ! {
            $crate::panic_exit($banner, info)
        }
    };
}

/// `#[panic_handler]` of `init_server`, that must never end: it stays, and leaves the processor to
/// the others.
#[macro_export]
macro_rules! init_panic_handler {
    ($banner:expr) => {
        #[cfg(not(test))]
        #[panic_handler]
        fn __exo_ring1_panic(info: &core::panic::PanicInfo) -> ! {
            $crate::report_panic($banner, info);
            loop {
                // SAFETY: no argument.
                unsafe {
                    let _ = $crate::syscall0($crate::SYS_SCHED_YIELD);
                }
            }
        }
    };
}
