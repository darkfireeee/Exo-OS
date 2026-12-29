//! Words of the image of the kernel, compared and repaired without any other function: the one that would be called may be what
//! is damaged (`exophoenix/vote.rs`).

/// The first of `count` words that is not the same in both.
///
/// # Safety
/// Both have as many words.
#[inline(always)]
pub unsafe fn first_difference(live: *const u64, other: *const u64, count: usize) -> Option<usize> {
    let left: usize;
    let is_same: u8;
    // SAFETY: caller's contract. Only reads them.
    unsafe {
        core::arch::asm!("repe cmpsq", "sete {is_same}", is_same = out(reg_byte) is_same, inout("rcx") count => left,
            inout("rsi") live => _, inout("rdi") other => _, options(nostack, readonly));
    }
    (is_same == 0).then(|| count - left - 1)
}

/// Writes a word of a section that nobody may write.
///
/// # Safety
/// `at` is a word of the code of the kernel, and `word` what it should be.
#[inline(always)]
pub unsafe fn write_protected(at: *mut u64, word: u64) {
    // SAFETY: caller's contract. Ring 0. The protection of read-only pages (`CR0.WP`) is off for one instruction, during which
    // nothing can interrupt it but an NMI, that writes no code either. The one of return addresses (`CR4.CET`) does not go
    // without it, and nothing returns meanwhile. `cpuid` makes the processor forget what it has read of the code.
    #[cfg(target_os = "none")]
    unsafe {
        core::arch::asm!(
            "pushfq", "cli",
            "mov {cr4}, cr4", "mov {off}, {cr4}", "btr {off}, 23", "mov cr4, {off}",
            "mov {cr0}, cr0", "mov {off}, {cr0}", "btr {off}, 16", "mov cr0, {off}",
            "mov [{at}], {word}",
            "mov cr0, {cr0}", "mov cr4, {cr4}",
            "mov {off}, rbx", "xor eax, eax", "cpuid", "mov rbx, {off}",
            "popfq",
            cr0 = out(reg) _, cr4 = out(reg) _, off = out(reg) _, at = in(reg) at, word = in(reg) word,
            out("rax") _, out("rcx") _, out("rdx") _,
        );
    }
    // SAFETY: caller's contract. No protection in the tests.
    #[cfg(not(target_os = "none"))]
    unsafe {
        at.write(word);
    }
}
