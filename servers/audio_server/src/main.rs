#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

//! # `audio_server` — Stratum 1 System Audio Server (Endpoint `16`)
//!
//! Thin single-threaded IPC event loop pairing `exo_audio_server::AudioService`
//! with disjoint hardware state (`HdaDriver` / `DummyAudioDevice`) so there is
//! zero `&mut` aliasing UB, bounded replies, and respawn-friendly panic exit semantics.

#[cfg(target_os = "none")]
use core::cell::UnsafeCell;
#[cfg(target_os = "none")]
use exo_audio_drivers::{
    dummy::DummyAudioDevice, hda::HdaDriver, AudioDevice, AudioError, DeviceHandle, DeviceInfo,
    ExoDriver,
};
#[cfg(target_os = "none")]
use exo_audio_server::protocol::{
    current_pid, decode_audio_request, recv_raw_message, register_endpoint, send_reply,
};
#[cfg(target_os = "none")]
use exo_audio_server::{dispatch_request_with, AudioBackendKind, AudioOps, AudioService};
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;

#[cfg(target_os = "none")]
const CLOCK_MONOTONIC: u64 = 1;

#[cfg(target_os = "none")]
#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[cfg(target_os = "none")]
struct AudioServiceCell(UnsafeCell<AudioService>);

// SAFETY: INVARIANT: `audio_server` is strictly single-threaded (no thread creation or ISR);
// all `UnsafeCell` access to `AUDIO_SERVICE` is serialized on the main IPC loop.
#[cfg(target_os = "none")]
unsafe impl Sync for AudioServiceCell {}

#[cfg(target_os = "none")]
static AUDIO_SERVICE: AudioServiceCell = AudioServiceCell(UnsafeCell::new(AudioService::new()));

#[cfg(target_os = "none")]
struct HardwareAudioOps {
    hda: HdaDriver,
    dummy: DummyAudioDevice,
    backend: AudioBackendKind,
}

#[cfg(target_os = "none")]
impl HardwareAudioOps {
    const fn new() -> Self {
        Self {
            hda: HdaDriver::new(),
            dummy: DummyAudioDevice::new(),
            backend: AudioBackendKind::Dummy,
        }
    }

    fn probe_hardware(&mut self) {
        let mut dev_info = syscall::PciDeviceInfo::default();
        // SAFETY: `dev_info` is a valid mutable stack `PciDeviceInfo` for `SYS_PCI_FIND_DEVICE`.
        let rc = unsafe {
            syscall::syscall6(
                syscall::SYS_PCI_FIND_DEVICE,
                0,
                0,
                0x04, // Multimedia
                0x03, // Audio Controller (Intel HDA)
                0,
                &mut dev_info as *mut syscall::PciDeviceInfo as u64,
            )
        };

        if rc >= 0 && dev_info.bar0_phys != 0 && dev_info.bar0_size >= 0xA0 {
            syscall::boot_log(b"audio_server: Intel HDA controller discovered\n");
            let bdf = ((dev_info.bus as u32) << 8)
                | ((dev_info.device as u32) << 3)
                | (dev_info.function as u32);
            let info = DeviceInfo {
                vendor_id: dev_info.vendor_id,
                device_id: dev_info.device_id,
                class: dev_info.class_code,
                subclass: dev_info.subclass,
                bdf_raw: bdf,
                bar0_phys: dev_info.bar0_phys,
                bar0_size: dev_info.bar0_size,
                irq_line: dev_info.irq_line,
            };

            if let Ok(handle) = DeviceHandle::claim_and_map(info) {
                if self.hda.attach(handle).is_ok() {
                    syscall::boot_log(b"audio_server: Intel HDA attached and ready\n");
                    self.backend = AudioBackendKind::Hda;
                    return;
                }
            }
        }

        syscall::boot_log(b"audio_server: no supported hardware audio detected, using silent fallback\n");
        self.backend = AudioBackendKind::Dummy;
    }
}

#[cfg(target_os = "none")]
impl AudioOps for HardwareAudioOps {
    fn play_pcm(&mut self, samples: &[i16], rate: u32, channels: u8) -> Result<(), AudioError> {
        match self.backend {
            AudioBackendKind::Hda => self.hda.play_pcm(samples, rate, channels),
            AudioBackendKind::Dummy | AudioBackendKind::Virtio => {
                self.dummy.play_pcm(samples, rate, channels)
            }
        }
    }

    fn stop(&mut self) {
        match self.backend {
            AudioBackendKind::Hda => self.hda.stop(),
            AudioBackendKind::Dummy | AudioBackendKind::Virtio => self.dummy.stop(),
        }
    }

    fn backend_kind(&self) -> AudioBackendKind {
        self.backend
    }

    fn peer_class(&self, pid: u32) -> u8 {
        syscall::peer_service_class(pid)
    }

    fn peer_restrictions(&self, pid: u32) -> u32 {
        syscall::peer_restrictions(pid)
    }

    fn monotonic_ms(&self) -> u64 {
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
}

#[cfg(target_os = "none")]
#[inline]
fn service_mut() -> &'static mut AudioService {
    // SAFETY: Single-threaded event loop invariant — `_start` is the sole caller and
    // finishes each request before acquiring the next mutable borrow.
    unsafe { &mut *AUDIO_SERVICE.0.get() }
}

#[cfg(target_os = "none")]
fn exit_failed() -> ! {
    // SAFETY: Terminates this process with exit code 127 so `init_server` detects and respawns it.
    unsafe {
        let _ = syscall::syscall1(syscall::SYS_EXIT, 127);
        let _ = syscall::syscall1(syscall::SYS_EXIT_GROUP, 127);
    }
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(target_os = "none")]
#[no_mangle]
pub extern "C" fn _start() -> ! {
    syscall::boot_log(b"audio_server: starting\n");
    if !register_endpoint() {
        syscall::boot_log(b"audio_server: register failed\n");
        exit_failed();
    }

    let mut ops = HardwareAudioOps::new();
    ops.probe_hardware();
    syscall::boot_log(b"audio_server: service online\n");

    let self_pid = current_pid();
    let service = service_mut();
    let mut recv_buf = [0u8; syscall::IPC_KERNEL_MAX_MSG_SIZE];

    loop {
        let received = match recv_raw_message(&mut recv_buf) {
            Ok(Some(len)) => len,
            Ok(None) | Err(_) => continue,
        };

        let Ok((req, decoded_len)) = decode_audio_request(&recv_buf[..received]) else {
            service.record_denied();
            continue;
        };

        let outcome = dispatch_request_with(service, &mut ops, &req, decoded_len, self_pid);
        if outcome.reply_target != 0 {
            let _ = send_reply(outcome.reply_target, &outcome.reply);
        }
    }
}

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
exo_syscall_abi::ring1_nostd_panic_handler!(b"audio_server: PANIC!\n");
