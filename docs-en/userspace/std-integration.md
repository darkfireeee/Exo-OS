# Native Rust `std` Integration (`target_os = "exo"`)

Exo-OS natively ports the official Rust standard library (`rust-lang/rust` `library/std`) to `target_os = "exo"` using the custom target specification `x86_64-unknown-exo.json`. This lets high-level userspace services and applications use real Rust `std` while preserving a strict `#![no_std]` boundary in Ring 0 and critical logical Stratum 1 (hardware DPL 3) servers.

---

## 1. Architectural `no_std` / `std` Boundary

| Layer | Crates / Components | Rust Environment | Panic Strategy |
| :--- | :--- | :--- | :--- |
| **Ring 0 (Kernel & Boot)** | `kernel/`, `loader/` | Strict `#![no_std]` (`core` + `alloc`) | `panic = "abort"` |
| **ABI & Shared Types** | `libs/exo_types`, `libs/exo-phoenix-ssr`, `servers/syscall_abi` | Strict `#![no_std]` | `panic = "abort"` |
| **Critical Stratum 1 (DPL 3, Waves 0–2)** | `init_server`, `ipc_router`, `memory_server`, `device_server`, `crypto_server`, hardware drivers | `#![no_std]` (`core` + `alloc`) | `panic = "abort"` |
| **Runtime Foundation Libraries** | `libs/exo-syscall`, `libs/exo-alloc`, `libs/exo-rt`, `libs/exo-libc` | `#![no_std]` | `panic = "abort"` |
| **Stratum 2 & Userspace (DPL 3)** | `servers/exosh`, `servers/exo_compositor`, `userspace/apps/coreutils` (33 binaries) | **Real Rust `std`** (`-Z build-std=core,alloc,std,panic_abort`) | `panic = "abort"` |

---

## 2. Target Specification (`x86_64-unknown-exo.json`)

The compiler target specification (`x86_64-unknown-exo.json`, replicated in `targets/x86_64-unknown-exo.json`) defines:

- **`os`**: `"exo"` (`cfg(target_os = "exo")`)
- **`llvm-target`**: `"x86_64-unknown-none-elf"`
- **`has-thread-local`**: `true` (native `#[thread_local]` via `%fs`, `initial-exec` model)
- **`panic-strategy`**: `"abort"`
- **Linker flags (`rust-lld`)**:
  - `--pie`, `--pack-dyn-relocs=relr`: the kernel draws the place of each program, that puts the real addresses in its constants before its first line, then closes them (`runtime::settle`; `exo-srv-rt/src/entry.rs` for the servers)
  - `--gc-sections`
  - `-z separate-loadable-segments` (ensures every `PT_LOAD` segment has a 4 KiB-aligned file offset for safe demand paging)
- **Stacks**: every function that has an array ends with a guard (`-Z stack-protector=strong` in `.cargo/config.toml`) whose value the kernel draws for each program, and a page that nobody can touch ends each stack.

`targets/x86_64-unknown-exo-fixed.json` makes programs that cannot be moved. Nothing of the system is one: it tests that the kernel starts them.

---

## 3. Kernel (Ring 0) Support for `std`

1. **Static TLS (`PT_TLS`) and `GenericTcb` (`%fs:0`)** (`kernel/src/fs/elf_loader_impl/mod.rs`):
   - The ELF loader draws the place of the initial TLS region, as it does for the program, the stack and what `mmap` gives (`loader.rs`).
   - `.tdata` and `.tbss` live at negative offsets from `tls_base` (x86_64 Variant II ABI).
   - `GenericTcb` at `tls_base` (`MSR_FS_BASE`) holds `tls_end` (`%fs:0`), `tls_len` (`%fs:8`), self-pointer `tcb_ptr` (`%fs:16`), `tcb_len` (`%fs:24` = 4096), and `os_specific` (`%fs:32` = `SignalTcb` virtual address).

2. **Shared `SignalTcb` Page (`AT_SIGNAL_TCB = 51`)**:
   - Mapped per process with `VmaFlags::DONTEXPAND`, at a random distance below the TLS region.
   - Enables **0-syscall `sigaction`** via `LOCK CMPXCHG16B` on 16-byte-aligned `SigActionSlot` entries.
   - Enables **0-syscall `sigprocmask`** via `AtomicU64`.
   - Ring 0 signal delivery (`kernel/src/process/signal/delivery.rs`) saves/restores FPU/SSE state (`fxsave64`/`fxrstor64`) before invoking `exo_sigreturn_trampoline` (`SYS_RT_SIGRETURN = 15`).

3. **ELF Auxiliary Vector (`auxv`)** (`kernel/src/fs/elf_loader_impl/stack.rs`):
   - Standard entries: `AT_PHDR` (`3`), `AT_PHENT` (`4`), `AT_PHNUM` (`5`), `AT_PAGESZ` (`6`), `AT_BASE` (`7`), `AT_ENTRY` (`9`), and `AT_RANDOM` (`25`, 16 bytes generated without unconditional `rdrand` for `qemu64` compatibility).
   - Exo-OS entries: `AT_SIGNAL_TCB` (`51`) and `AT_CAP_TOKEN` (`52`).

---

## 4. `library/std` Architecture for Exo-OS

### 4.1 Low-Level PAL (`library/std/src/sys/pal/exo_os/`)

Verified files present in `library/std/src/sys/pal/exo_os/`:

- `mod.rs` — Assembly `_start` entry point, `__exo_crt_start` (parses `argc`, `argv`, `envp`, `auxv`, initializes env, invokes `main`, exits via `SYS_EXIT_GROUP = 231`).
- `runtime.rs` — `GenericTcb`/`ExoTcb`, `SignalTcb`, `sigaction_0syscall`, `sigprocmask_0syscall`, `exo_sigreturn_trampoline`, `fork()`, `execve()`, `allocate_thread_tls()`.
- `syscall.rs` — Direct inline `syscall` x86_64 wrappers covering POSIX I/O, memory, processes/threads, time, BSD sockets, and Exo-OS native syscalls (`SYS_EXO_CAP_DELEGATE = 321`, `SYS_EXO_PLEDGE = 324`, `SYS_MEMFD_CREATE = 319`, ExoFS `500..=520`, ExoPhoenix `523` / `548`, etc.).
- `alloc_dlmalloc.rs` — Pure-Rust Doug Lea (`dlmalloc`) allocator backed by `SYS_MMAP`, `SYS_MREMAP`, and `SYS_MUNMAP`, protected by a `SYS_FUTEX` spinlock with `PROT_PHOENIX_SAFE` (`0x10`) support and zero C symbols.
- `futex.rs` — `futex_wait` / `futex_wake` primitives backing `std::sync` and `std::thread::park`.
- `os.rs`, `time.rs`, `unwind_abi.rs` — OS helpers, clock/time PAL helpers, and unwinding ABI stubs.

### 4.2 Modular `std::sys::*` Backends (Verified in `library/std/src/sys/`)

Actual `exo` backend files present in `library/std/src/sys/`:

- `library/std/src/sys/alloc/exo.rs` — `GlobalAlloc` backed by `alloc_dlmalloc`.
- `library/std/src/sys/args/exo.rs` — `std::env::args()`.
- `library/std/src/sys/env/exo.rs` — `std::env::vars()`, `getenv`/`setenv`/`unsetenv`, `getcwd`, `chdir`.
- `library/std/src/sys/fd/exo.rs` — `FileDesc` over `OwnedFd`.
- `library/std/src/sys/fs/exo.rs` — `File`, `FileAttr`, `ReadDir`, `DirEntry`, `OpenOptions`, `FilePermissions`, `FileTimes` (`SYS_UTIMENSAT = 280`), `flock` (`SYS_FLOCK = 73`), `lstat` symlink detection (`SYS_LSTAT = 6`), `stat` + ExoFS enrichment (`SYS_EXOFS_OBJECT_STAT = 506`), iterative `canonicalize`.
- `library/std/src/sys/io/error/exo.rs` — `errno` decoding to `io::ErrorKind`.
- `library/std/src/sys/io/is_terminal/exo.rs` — Terminal detection via `ioctl(fd, TIOCGWINSZ)`.
- `library/std/src/sys/net/connection/exo.rs` — `TcpStream`, `TcpListener`, `UdpSocket` (timeouts via `poll` + `SO_RCVTIMEO`/`SO_SNDTIMEO`, `connect_timeout`, `MSG_PEEK`, `getpeername`/`getsockname`, `setsockopt`/`getsockopt`, DNS `LookupHost`).
- `library/std/src/sys/net/hostname/exo.rs` — Hostname support.
- `library/std/src/sys/pal/exo_os/` — Low-level platform abstraction layer (see Section 4.1).
- `library/std/src/sys/pipe/exo.rs` — Anonymous pipes (`AnonPipe`) via `SYS_PIPE2`.
- `library/std/src/sys/process/exo.rs` — `Command` (with `PATH` lookup and child `SYS_EXO_PLEDGE = 324` mask before `execve`), `fork`/`dup2`/`execve`/`wait4`.
- `library/std/src/sys/random/exo.rs` — `SYS_GETRANDOM` (`318`) with `AT_RANDOM` + atomic counter fallback.
- `library/std/src/sys/stdio/exo.rs` — `Stdin`, `Stdout`, `Stderr`, `panic_output()` on FDs 0, 1, 2.
- `library/std/src/sys/thread/exo.rs` — Real OS threads via `SYS_CLONE` (`56`) with `PROT_NONE` guard-paged stacks, dynamic per-thread TLS (`CLONE_SETTLS`), `CLONE_CHILD_CLEARTID` futex join, `PR_SET_NAME`, `yield_now`, `sleep`, and `available_parallelism` (`SYS_SCHED_GETAFFINITY = 204`).
- `library/std/src/sys/time/exo.rs` — Time backend (`Instant`, `SystemTime`).

*(Note: `library/std/src/sys/` also retains legacy `vexos` backend files under `alloc/`, `fs/`, `pal/`, `stdio/`, `thread/`, and `time/`; the active target uses `exo.rs` / `pal/exo_os/`.)*

### 4.3 Public Extensions: `std::os::exo` (`library/std/src/os/exo/`)

Verified directly against `library/std/src/os/exo/mod.rs` (submodules: `ffi.rs`, `io.rs`, `mod.rs`, `unix.rs`):

| Item | Actual Signature / Behavior in Code |
| :--- | :--- |
| **`std::os::exo::ffi`** | `OsStrExt`, `OsStringExt` |
| **`std::os::exo::io`** | `AsFd`, `AsRawFd`, `BorrowedFd`, `FromRawFd`, `IntoRawFd`, `OwnedFd`, `RawFd` |
| **`std::os::exo::unix`** | Unix compatibility re-exports used by `wayland-rs` / `exo-rustix` |
| **`CapTokenUser` / `CapToken`** | 48-byte `#[repr(C)]` struct (`raw: [u8; 48]`) with `generation()`, `rights()`, `owner_pid()` |
| **`CapabilityType` / `CapPermissions`** | Object type enum (`IpcEndpoint = 1` .. `BpfProgram = 10`) and bitmask (`NONE`, `READ`, `WRITE`, `EXECUTE`, `GRANT`, `REVOKE`) |
| **`CapTokenExt`** | `current_process_token() -> CapTokenUser` (from `AT_CAP_TOKEN = 52`), `delegate_to(&self, target_pid: u32, rights: CapPermissions) -> io::Result<CapTokenUser>` (`SYS_EXO_CAP_DELEGATE = 321`) |
| **`ExoFsObjectStat` & `ExoFsExt`** | Implemented for `std::fs::File`: `exofs_stat(&self) -> io::Result<ExoFsObjectStat>` (`SYS_EXOFS_OBJECT_STAT = 506`, 104 bytes) and `exofs_generation(&self) -> io::Result<u64>` |
| **`PhoenixSafe` & `PhoenixSafeExt`** | Trait `PhoenixSafe` (`const RECOVERY: PhoenixRecovery`, `is_stateless()`, `on_pre_switch()`, `on_post_switch()`) and `PhoenixSafeExt::trigger_resurrection(&self, mode: u64) -> io::Result<usize>` (`SYS_EXO_RESURRECT = 523`) |
| **`ExoPledgeExt`** | Extension trait on `std::process::Command`: `pledge_permissions(&mut self, perms: CapPermissions) -> &mut Self` (sets `pledge_mask` and `EXO_PLEDGE_PERMS` env var; applied before `execve`) |
| **Free functions** | `sigaction_0syscall`, `sigprocmask_0syscall`, `fork()`, `memfd_create(name_cstr: &[u8], flags: u32) -> io::Result<i32>` (`SYS_MEMFD_CREATE = 319`) |
| **`std::os::exo::prelude`** | Re-exports `io::*`, `ffi::{OsStrExt, OsStringExt}`, and `{CapTokenExt, ExoFsExt, ExoPledgeExt, PhoenixSafeExt}` |

> **Doc-vs-code correction:** Earlier French documentation (`docs/archive/std_integration.md`) described aspirational names that do not match the actual `library/std/src/os/exo/mod.rs` API:
> - `CapTokenExt` implements `current_process_token()` and `delegate_to()` (not `clone_for_child()` / `delegate()`).
> - `ExoFsExt` implements `exofs_stat()` and `exofs_generation()` (not `snapshot()` / `bptree_search()` / `xattr_get()` / `xattr_set()`).
> - `PhoenixSafe` is a trait paired with `PhoenixSafeExt::trigger_resurrection()` via `SYS_EXO_RESURRECT = 523` (not a `PhoenixSafe<T>` arena wrapper calling `SYS_PHOENIX_CHECKPOINT = 548`).
> - `ExoPledgeExt` is a trait on `Command` with `pledge_permissions()` (no `unveil()` function is exposed in `std::os::exo`).

---

## 5. Build Integration (`Makefile`)

When building `make iso` or `make qemu`:

1. The `Makefile` synchronizes `library/std/` into the nightly sysroot (`$(rustc --print sysroot)/lib/rustlib/src/rust/library/std/`).
2. `std`-based userspace crates (`servers/exosh`, `servers/exo_compositor`, and `userspace/apps/coreutils` — 33 binaries) are compiled with:
   ```bash
   cargo +nightly build --target x86_64-unknown-exo.json \
     -Z build-std=core,alloc,std,panic_abort \
     -Z build-std-features=compiler-builtins-mem \
     -Z json-target-spec
   ```
3. Resulting ELF64 binaries are installed into `/bin` inside `exofs-root.img`.
