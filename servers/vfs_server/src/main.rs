#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

//! # vfs_server — the names under which file systems are mounted
//!
//! Files themselves are the work of the kernel (ExoFS, and `/proc`, `/sys` and `/dev`): it knows who asks, and checks the
//! rights of each file. This server only keeps the table of the mounts, that `init` alone changes. It opens no file, and
//! needs no right: a server that opened them for others would lend them its own rights.
//!
//! Messages: `VFS_MOUNT` (0): kind, flags, root, path; `VFS_UMOUNT` (1): path. The answer: status, root, and place.

#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;

#[cfg(target_os = "none")]
mod server {
    use super::syscall;
    use exo_vfs_server::mount_table::{parse_and_mount, MountTable};

    const ENDPOINT: u64 = 3;
    const WAIT_MS: u64 = 5_000;
    const VFS_MOUNT: u32 = 0;
    const VFS_UMOUNT: u32 = 1;

    #[repr(C)]
    struct Request {
        sender_pid: u32,
        msg_type: u32,
        payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
    }

    const _: () = assert!(core::mem::size_of::<Request>() == syscall::IPC_ENVELOPE_SIZE);

    #[repr(C)]
    struct Reply {
        status: i64,
        root: u64,
        place: i64,
        _pad: [u8; 40],
    }

    fn answer(mounts: &mut MountTable, request: &Request) -> Reply {
        let done = match request.msg_type {
            VFS_MOUNT | VFS_UMOUNT if request.sender_pid != 1 => Err(syscall::EPERM),
            VFS_MOUNT => parse_and_mount(mounts, &request.payload),
            VFS_UMOUNT => {
                let path = request.payload.split(|&byte| byte == 0).next().unwrap_or_default();
                mounts.remove(path).map(|place| (place, 0)).ok_or(syscall::ENOENT)
            }
            _ => Err(syscall::EINVAL),
        };
        match done {
            Ok((place, root)) => Reply { status: 0, root, place: place as i64, _pad: [0; 40] },
            Err(status) => Reply { status, root: 0, place: -1, _pad: [0; 40] },
        }
    }

    #[no_mangle]
    pub extern "C" fn _start() -> ! {
        let mut mounts = MountTable::new();
        mounts.mount_defaults();
        if !syscall::register_endpoint(b"vfs_server", ENDPOINT) {
            syscall::boot_log(b"vfs_server: register failed\n");
            panic!("another server has the endpoint");
        }
        syscall::boot_log(b"vfs_server: registered\n");
        loop {
            // Nothing of the last message stays in the next one.
            let mut request = Request { sender_pid: 0, msg_type: 0, payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE] };
            // SAFETY: the kernel writes at most the size of `request`.
            let size = unsafe {
                syscall::syscall4(
                    syscall::SYS_IPC_RECV,
                    ENDPOINT,
                    &mut request as *mut Request as u64,
                    core::mem::size_of::<Request>() as u64,
                    syscall::IPC_FLAG_TIMEOUT | WAIT_MS,
                )
            };
            if size >= syscall::IPC_HEADER_SIZE as i64 {
                syscall::send_reply(request.sender_pid.into(), &answer(&mut mounts, &request));
            }
        }
    }
}

#[cfg(target_os = "none")]
exo_syscall_abi::ring1_nostd_panic_handler!(b"vfs_server: panic\n");

#[cfg(not(target_os = "none"))]
fn main() {}
