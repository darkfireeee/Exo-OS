//! The guard of the kernel stacks.
//!
//! The compiler puts `__stack_chk_guard` between the arrays of a function and its return address, and looks at it again
//! before the function returns (`-Z stack-protector=strong` in `.cargo/config.toml`). A write that goes past an array
//! has to change it: the kernel stops there, before it goes where the attacker wants.

use core::sync::atomic::{AtomicU64, Ordering};

/// Read by the compiled code, on every processor.
#[no_mangle]
pub static __stack_chk_guard: AtomicU64 = AtomicU64::new(0);

/// Called by the compiled code when the guard of a function has changed.
#[no_mangle]
pub extern "C" fn __stack_chk_fail() -> ! {
    panic!("kernel stack overflow: the guard of a function has changed");
}

/// Draws the guard. Only for the first function of the kernel, which never returns: a function that is running when the
/// guard changes would be stopped at its end.
#[inline(always)]
pub fn draw_guard(random: u64) {
    __stack_chk_guard.store(guard_for(random), Ordering::SeqCst);
}

/// Its first byte in memory is 0: a copy that stops at the end of a text can neither read the guard nor rewrite it.
const fn guard_for(random: u64) -> u64 {
    // The numbers of a machine without a generator are close to each other: every bit must count.
    let mixed = (random ^ random >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
    let guard = (mixed ^ mixed >> 31) << 8;
    if guard == 0 { 0x9E37_79B9_7F4A_7C00 } else { guard }
}

/// Two copies of the guard, for [`mend`].
static COPIES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Keeps copies of the guard, once it is drawn.
pub fn keep_copies() {
    COPIES.iter().for_each(|copy| copy.store(__stack_chk_guard.load(Ordering::Relaxed), Ordering::Relaxed));
}

/// If the guard itself was damaged, every function would seem to be attacked: what two of the three say is right. Only for a
/// function that never returns, as [`draw_guard`].
#[inline(always)]
pub fn mend() {
    let [first, second] = [COPIES[0].load(Ordering::Relaxed), COPIES[1].load(Ordering::Relaxed)];
    if first == second && first != 0 {
        __stack_chk_guard.store(first, Ordering::SeqCst);
    }
}

/// True once the guard cannot be guessed.
pub fn is_drawn() -> bool {
    __stack_chk_guard.load(Ordering::Relaxed) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_is_never_empty_and_stops_texts() {
        let guards: alloc::collections::BTreeSet<u64> = (0..10_000).chain([u64::MAX, 1 << 63]).map(guard_for).collect();
        assert_eq!(guards.len(), 10_002);
        assert!(guards.iter().all(|guard| guard.to_le_bytes()[0] == 0 && *guard != 0));
    }
}
