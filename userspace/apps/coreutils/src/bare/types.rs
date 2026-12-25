#![allow(unused_imports, dead_code)]
extern crate alloc;

use alloc::vec::Vec;
use core::panic::PanicInfo;
use exo_syscall_abi as syscall;


    pub const STDOUT: u64 = 1;
    pub const STDERR: u64 = 2;
    pub const AT_FDCWD: u64 = (-100i64) as u64;
    pub const PATH_MAX: usize = 256;
    pub const IO_BUF: usize = 64 * 1024;
    pub const DIRENT64_HEADER_SIZE: usize = 19;
    pub const DT_DIR: u8 = 4;
    pub const S_IFMT: u32 = 0o170000;
    pub const S_IFDIR: u32 = 0o040000;
    pub const S_IFREG: u32 = 0o100000;
    pub const SIGTERM: u64 = 15;
    pub const CLOCK_MONOTONIC: u64 = 1;
    pub const EXDEV: i64 = -18;
    pub const EISDIR: i64 = -21;
    pub const ANSI_RESET: &[u8] = b"\x1b[0m";
    pub const ANSI_DIR: &[u8] = b"\x1b[1;34m";
    pub const ANSI_EXEC: &[u8] = b"\x1b[1;32m";

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct LinuxTimespec {
        pub tv_sec: i64,
        pub tv_nsec: i64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct LinuxStat {
        pub st_dev: u64,
        pub st_ino: u64,
        pub st_nlink: u64,
        pub st_mode: u32,
        pub st_uid: u32,
        pub st_gid: u32,
        pub __pad0: i32,
        pub st_rdev: u64,
        pub st_size: i64,
        pub st_blksize: i64,
        pub st_blocks: i64,
        pub st_atim: LinuxTimespec,
        pub st_mtim: LinuxTimespec,
        pub st_ctim: LinuxTimespec,
        pub __unused: [i64; 3],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct LinuxSysInfo {
        pub uptime: i64,
        pub loads: [u64; 3],
        pub totalram: u64,
        pub freeram: u64,
        pub sharedram: u64,
        pub bufferram: u64,
        pub totalswap: u64,
        pub freeswap: u64,
        pub procs: u16,
        pub pad: u16,
        pub _pad2: u32,
        pub totalhigh: u64,
        pub freehigh: u64,
        pub mem_unit: u32,
        pub _pad3: [u8; 8],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct LinuxUtsname {
        pub sysname: [u8; 65],
        pub nodename: [u8; 65],
        pub release: [u8; 65],
        pub version: [u8; 65],
        pub machine: [u8; 65],
        pub domainname: [u8; 65],
    }

    impl Default for LinuxUtsname {
        fn default() -> Self {
            Self {
                sysname: [0; 65],
                nodename: [0; 65],
                release: [0; 65],
                version: [0; 65],
                machine: [0; 65],
                domainname: [0; 65],
            }
        }
    }

    pub struct Args<'a> {
        argv: Vec<&'a [u8]>,
        envp: Vec<&'a [u8]>,
    }

    impl<'a> Args<'a> {
        /// All of them: whoever forgot the end of `cp a b c directory` would write into `c`.
        ///
        /// # Safety
        /// `stack` is the address of what the kernel gives to a new program: the number of arguments, their
        /// addresses, zero, the addresses of the environment, zero.
        pub unsafe fn from_stack(stack: usize) -> Self {
            let stack = stack as *const u64;
            let texts = |mut at: *const u64| {
                let mut texts = Vec::new();
                // SAFETY: the list ends with a zero, and each address is the one of a text that ends with a zero.
                unsafe {
                    while *at != 0 {
                        texts.push(core::ffi::CStr::from_ptr(*at as *const _).to_bytes());
                        at = at.add(1);
                    }
                }
                texts
            };
            // SAFETY: as the caller says.
            let environment = unsafe { stack.add(*stack as usize + 2) };
            Self { argv: texts(stack.wrapping_add(1)), envp: texts(environment) }
        }

        pub fn from_slices(arg_slices: &[&'a [u8]], env_slices: &[&'a [u8]]) -> Self {
            Self { argv: arg_slices.to_vec(), envp: env_slices.to_vec() }
        }

        pub fn len(&self) -> usize {
            self.argv.len()
        }

        pub fn get(&self, idx: usize) -> &'a [u8] {
            self.argv.get(idx).copied().unwrap_or_default()
        }

        pub fn pwd(&self) -> &'a [u8] {
            self.envp.iter().find_map(|text| text.strip_prefix(b"PWD=")).filter(|path| !path.is_empty()).unwrap_or(b"/")
        }
    }

    pub fn exit(code: i32) -> ! {
        unsafe {
            let _ = syscall::syscall1(syscall::SYS_EXIT, (code as u64) & 0xff);
            let _ = syscall::syscall1(syscall::SYS_EXIT_GROUP, (code as u64) & 0xff);
        }
        loop {
            core::hint::spin_loop();
        }
    }

    #[cfg(target_os = "none")]
    #[panic_handler]
    fn panic(_info: &PanicInfo) -> ! {
        unsafe {
            let msg = b"coreutils: panic\n";
            let _ = syscall::syscall3(syscall::SYS_WRITE, STDERR, msg.as_ptr() as u64, msg.len() as u64);
        }
        exit(125);
    }

