//! `exo-libc` — Local implementation of the Platform Abstraction Layer (`Pal for ExoOs`)
//! and stdio / errno primitives without an external `relibc` dependency (`LIB-09` / `O-10`).

#![no_std]
#![forbid(unsafe_op_in_unsafe_fn)]

pub mod platform;

pub use platform::exo_os::ExoOs;
pub use platform::{Pal, PalSignal, PalSocket, PalThread};

use core::sync::atomic::{AtomicI32, Ordering};
use exo_rt::ExoTcb;

static EARLY_ERRNO: AtomicI32 = AtomicI32::new(0);
static STDIO_FLUSH_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Returns the pointer to the current thread's `errno` (`%fs:0x34`).
#[inline]
pub fn errno_location() -> *mut i32 {
    let ptr = unsafe { ExoTcb::errno_ptr() };
    if ptr.is_null() {
        EARLY_ERRNO.as_ptr()
    } else {
        ptr
    }
}

/// Reads the current `errno` (per-thread via TCB `%fs:0x34`).
#[inline]
pub fn errno() -> i32 {
    let ptr = unsafe { ExoTcb::errno_ptr() };
    if ptr.is_null() {
        EARLY_ERRNO.load(Ordering::Acquire)
    } else {
        unsafe { ptr.read() }
    }
}

/// Updates the current `errno` (per-thread via TCB `%fs:0x34`).
#[inline]
pub fn set_errno(err: i32) {
    let ptr = unsafe { ExoTcb::errno_ptr() };
    if ptr.is_null() {
        EARLY_ERRNO.store(err, Ordering::Release);
    } else {
        unsafe { ptr.write(err) };
    }
}

/// Registers a user stdio buffer flush hook (used by `std::io::stdout`).
#[inline]
pub fn register_stdio_flush_hook(hook: fn()) {
    STDIO_FLUSH_HOOK.store(hook as usize, Ordering::Release);
}

/// Flushes all stdio buffers before `fork()` or `exit()` (`RULE PROC-04`).
#[inline]
pub fn fflush_all() {
    let hook_addr = STDIO_FLUSH_HOOK.load(Ordering::Acquire);
    if hook_addr != 0 {
        let hook: fn() = unsafe { core::mem::transmute(hook_addr) };
        hook();
    }
    core::sync::atomic::fence(Ordering::SeqCst);
}
