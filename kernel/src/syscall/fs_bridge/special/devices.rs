//! # syscall/fs_bridge/special/devices.rs — `/dev/null`, `/dev/zero`, `/dev/full` and `/dev/urandom`

use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::syscall::fs_bridge::{
    exofs_to_bridge_error, fd_table_flags, install_process_fd, pseudo_blob_id, FsBridgeError, KernelFdKind, LinuxStat,
    PSEUDO_DEVICE_TAG,
};
use crate::syscall::validation::{copy_from_user, copy_to_user};

/// Path, and number in the pseudo-blob: the same for everybody who opens it.
const DEVICES: [(&[u8], u64); 5] =
    [(b"/dev/null", NULL), (b"/dev/zero", ZERO), (b"/dev/full", FULL), (b"/dev/urandom", RANDOM), (b"/dev/random", RANDOM)];
const NULL: u64 = 1;
const ZERO: u64 = 2;
const FULL: u64 = 3;
const RANDOM: u64 = 4;

const S_IFCHR: u32 = 0o020_000;

fn device_at(path: &[u8]) -> Option<u64> {
    DEVICES.iter().find(|device| device.0 == path).map(|device| device.1)
}

fn device_of(blob: BlobId) -> Option<u64> {
    match KernelFdKind::classify(blob) {
        KernelFdKind::Device(device) => Some(device),
        _ => None,
    }
}

/// One of these files: it is the same for every kernel, and nobody keeps anything of it.
pub fn is_device(blob: &BlobId) -> bool {
    device_of(*blob).is_some()
}

/// Opens one of these paths; `None` for any other.
pub fn open_device(path: &[u8], flags: u32, pid: u32) -> Option<Result<i64, FsBridgeError>> {
    let blob = pseudo_blob_id(PSEUDO_DEVICE_TAG, device_at(path)?);
    let access = flags & (open_flags::O_RDONLY | open_flags::O_WRONLY | open_flags::O_RDWR);
    Some((|| {
        let handle = OBJECT_TABLE.open(blob, access, 0, pid.into()).map_err(exofs_to_bridge_error)?;
        install_process_fd(pid, handle.into(), fd_table_flags(flags, access)).map(i64::from).ok_or_else(|| {
            let _ = OBJECT_TABLE.close(handle);
            FsBridgeError::NoMemory
        })
    })())
}

/// Answer of `stat` for one of these paths.
pub fn stat_device(path: &[u8]) -> Option<LinuxStat> {
    device_at(path).map(|device| device_stat(pseudo_blob_id(PSEUDO_DEVICE_TAG, device)).unwrap_or_default())
}

pub fn device_stat(blob: BlobId) -> Option<LinuxStat> {
    device_of(blob).map(|device| LinuxStat {
        st_ino: device,
        st_nlink: 1,
        st_mode: S_IFCHR | 0o666,
        st_rdev: 1 << 8 | device,
        st_blksize: 4096,
        ..LinuxStat::default()
    })
}

fn has_signal() -> bool {
    // SAFETY: the current thread is alive.
    unsafe { crate::scheduler::core::switch::current_thread_raw().as_ref() }.is_some_and(|thread| thread.has_signal_pending())
}

pub fn read_device(blob: BlobId, buffer: u64, count: usize) -> Option<Result<i64, FsBridgeError>> {
    let device = device_of(blob)?;
    if device == NULL {
        return Some(Ok(0));
    }
    static ZEROS: [u8; 4096] = [0; 4096];
    let mut random = [0u8; 1024];
    let mut done = 0;
    // A program that has a signal gets what is there: it may have asked for hours.
    while done < count && (done == 0 || !has_signal()) {
        let chunk = if device == RANDOM {
            let size = random.len().min(count - done);
            crate::security::crypto::rng_fill(&mut random[..size]);
            &random[..size]
        } else {
            &ZEROS[..ZEROS.len().min(count - done)]
        };
        if copy_to_user((buffer + done as u64) as *mut u8, chunk.as_ptr(), chunk.len()).is_err() {
            return Some(Err(FsBridgeError::Fault));
        }
        done += chunk.len();
        crate::scheduler::core::switch::make_room(0);
    }
    Some(Ok(done as i64))
}

pub fn write_device(blob: BlobId, buffer: u64, count: usize) -> Option<Result<i64, FsBridgeError>> {
    match device_of(blob)? {
        FULL => Some(Err(FsBridgeError::NoSpace)),
        // The generator takes the first bytes: enough for all that it can hold.
        RANDOM if count != 0 => {
            let mut input = [0u8; 256];
            let size = input.len().min(count);
            Some(match copy_from_user(input.as_mut_ptr(), buffer as *const u8, size) {
                Ok(_) => {
                    crate::security::crypto::rng_mix(&input[..size]);
                    Ok(count as i64)
                }
                Err(_) => Err(FsBridgeError::Fault),
            })
        }
        _ => Some(Ok(count as i64)),
    }
}
