//! # arch/x86_64/user_store.rs — A few bytes for the current program, without the lock of the kernel
//!
//! Everywhere else, the kernel finds the page of an address in the tables of the program. Without the lock, another
//! processor may change these tables, or free them. The processor itself has no such trouble: it is told to forget
//! an address before the page goes to somebody else, and this waits until it is back in the program.
//!
//! So the bytes are stored at the address of the program itself. If anything is wrong with it, or if the page is not
//! there yet, nothing is done: [`gave_up`] ends the store, and the caller takes the usual way, with the lock.

use super::exceptions::ExceptionFrame;
use crate::memory::protection::smap::{clac, stac};
use crate::syscall::validation::USER_ADDR_MAX;

extern "C" {
    /// 1 if all the bytes were stored.
    fn user_store_bytes(to: u64, from: *const u8, count_low: u64, count: u64) -> u64;
    static user_store_here: u8;
    static user_store_failed: u8;
}

core::arch::global_asm!(
    ".global user_store_bytes",
    ".global user_store_here",
    ".global user_store_failed",
    "user_store_bytes:", // rdi: to, rsi: from, rcx: how many
    "user_store_here:",
    "rep movsb",
    "mov eax, 1",
    "ret",
    "user_store_failed:",
    "xor eax, eax",
    "ret",
);

/// Stores `bytes` at `to`, in the memory of the program that runs here. `false`: perhaps only some of them were.
///
/// Interrupts must be off: the program has to stay on this processor.
pub fn store(to: u64, bytes: &[u8]) -> bool {
    if to == 0 || to.checked_add(bytes.len() as u64).is_none_or(|end| end > USER_ADDR_MAX) {
        return false;
    }
    // SAFETY: the addresses are below those of the kernel, whatever is there belongs to the program, and a fault ends
    // the store. The window is closed right after.
    unsafe {
        stac();
        let is_done = user_store_bytes(to, bytes.as_ptr(), 0, bytes.len() as u64) == 1;
        clac();
        is_done
    }
}

/// For the handler of page faults: ends the store that caused this one, if it was one.
pub fn gave_up(frame: &mut ExceptionFrame) -> bool {
    // SAFETY: only their addresses are taken.
    let (here, failed) = unsafe { (&raw const user_store_here as u64, &raw const user_store_failed as u64) };
    if !frame.from_kernel() || frame.rip != here {
        return false;
    }
    frame.rip = failed;
    true
}
