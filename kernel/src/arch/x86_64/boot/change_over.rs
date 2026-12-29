//! The instructions with which a kernel gives its place to another one (`exophoenix/spare.rs`). They run in a page that neither of
//! them has, with a stack and tables of their own: the kernel is written over meanwhile.

/// As `copy_nonoverlapping`. Not a function of the library: no pointer of the kernel is right when this runs first.
///
/// # Safety
/// As for `copy_nonoverlapping`.
pub unsafe fn copy(from: *const u8, to: *mut u8, size: usize) {
    // SAFETY: caller's contract.
    unsafe {
        // Eight bytes at a time, then what is left.
        core::arch::asm!("rep movsq", "mov ecx, {rest:e}", "rep movsb", rest = in(reg) size % 8, inout("rcx") size / 8 => _, inout("rsi") from => _, inout("rdi") to => _, options(nostack, preserves_flags));
    }
}

/// Writes zeros. The same.
///
/// # Safety
/// As for `write_bytes`.
pub unsafe fn clear(at: *mut u8, size: usize) {
    // SAFETY: caller's contract.
    unsafe {
        core::arch::asm!("rep stosq", "mov ecx, {rest:e}", "rep stosb", rest = in(reg) size % 8, inout("rcx") size / 8 => _, inout("rdi") at => _, in("rax") 0u64, options(nostack, preserves_flags));
    }
}

/// Interrupts that nothing holds back (NMI) may come again: none does as long as the processor deals with one, and only `iretq`
/// says that it is done.
///
/// # Safety
/// Nothing that was interrupted by one will run again, and this does not run on the stack that they use.
#[cfg(target_os = "none")]
pub unsafe fn let_nmis_come() {
    // SAFETY: goes on just after, on the same stack, with the same flags and segments.
    unsafe {
        core::arch::asm!(
            "mov  {at}, rsp",
            "mov  {word:e}, ss",
            "push {word}",
            "push {at}",
            "pushfq",
            "mov  {word:e}, cs",
            "push {word}",
            "lea  {word}, [rip + 2f]",
            "push {word}",
            "iretq",
            "2:",
            at = out(reg) _,
            word = out(reg) _,
        );
    }
}

/// What the last steps need, in the order in which they read it. Physical addresses.
#[repr(C)]
pub struct Last {
    /// The tables that map all of the first 4 GiB at their own address.
    pub root: u64,
    pub stack: u64,
    /// The kernel that comes, where it goes, and its size.
    pub image: u64,
    pub to: u64,
    pub size: u64,
    /// What it expects to be empty.
    pub empty: u64,
    pub empty_size: u64,
    /// What the loader has told, and where the kernel starts.
    pub magic: u64,
    pub info: u64,
    pub entry: u64,
}

#[cfg(target_os = "none")]
extern "C" {
    static spare_last_steps: u8;
    static spare_last_steps_end: u8;
}

/// Puts the last steps in a page, and goes there.
///
/// # Safety
/// Interrupts are off, and the other processors are stopped. `page` is a free page, `physical` its physical address, and the
/// tables of `last` have it there, and the code that runs now where it is.
#[cfg(target_os = "none")]
pub unsafe fn begin(page: *mut u8, physical: u64, last: Last) -> ! {
    const HALF: usize = 2048;
    // SAFETY: caller's contract. The steps are shorter than half of a page.
    unsafe {
        let (code, end) = (&raw const spare_last_steps, &raw const spare_last_steps_end);
        copy(code, page, end.offset_from(code) as usize);
        let root = last.root;
        page.add(HALF).cast::<Last>().write(last);
        core::arch::asm!("mov cr3, {root}", "jmp {go}", root = in(reg) root, go = in(reg) physical, in("rdi") physical + HALF as u64, options(noreturn));
    }
}

// Runs in the page that `begin` has filled, at its physical address, with rdi = `Last`. Only relative addresses.
#[cfg(target_os = "none")]
core::arch::global_asm!(
    ".section .text",
    ".balign 16",
    ".global spare_last_steps",
    "spare_last_steps:",
    "cli",
    "cld",
    "mov  r15, rdi",
    "mov  rsp, [r15 + 8]",
    // As a loader leaves it: no protection that the kernel has turned on.
    "mov  rax, cr4",
    "and  eax, 0x620", // PAE, and the registers of SSE
    "mov  cr4, rax",
    "mov  rax, [r15]",
    "mov  cr3, rax", // nothing global is left
    "mov  rax, 0x80010033", // PG, WP, NE, ET, MP, PE
    "mov  cr0, rax",
    // Its own segments, as those of the first start.
    "lea  rax, [rip + 5f]",
    "mov  [rip + 4f + 2], rax",
    "lgdt [rip + 4f]",
    // An NMI that has come while this one ran comes as soon as `iretq` is over. Without anybody to receive it, the machine
    // would start again.
    "lea  rax, [rip + 7f]",
    "mov  [rip + 8f + 32], ax",
    "shr  rax, 16",
    "mov  [rip + 8f + 38], ax",
    "lea  rax, [rip + 8f]",
    "mov  [rip + 6f + 2], rax",
    "lidt [rip + 6f]",
    "mov  eax, 0x10",
    "mov  ds, eax",
    "mov  es, eax",
    "mov  ss, eax",
    "xor  eax, eax",
    "mov  fs, eax",
    "mov  gs, eax",
    // This way of going on also ends an interrupt that nothing holds back, if this runs in one.
    "mov  rcx, rsp",
    "push 0x10",
    "push rcx",
    "push 0x02",
    "push 0x08",
    "lea  rax, [rip + 2f]",
    "push rax",
    "iretq",
    "2:",
    // The kernel, over the one that was there, then nothing where it expects nothing. Eight bytes at a time, then what is left.
    "mov  rsi, [r15 + 16]",
    "mov  rdi, [r15 + 24]",
    "mov  rdx, [r15 + 32]",
    "mov  rcx, rdx",
    "shr  rcx, 3",
    "rep movsq",
    "mov  ecx, edx",
    "and  ecx, 7",
    "rep movsb",
    "mov  rdi, [r15 + 40]",
    "mov  rdx, [r15 + 48]",
    "mov  rcx, rdx",
    "shr  rcx, 3",
    "xor  eax, eax",
    "rep stosq",
    "mov  ecx, edx",
    "and  ecx, 7",
    "rep stosb",
    "mov  ecx, 0xC0000100", // the base of FS, of GS, and the other one
    "xor  edx, edx",
    "wrmsr",
    "inc  ecx",
    "wrmsr",
    "inc  ecx",
    "wrmsr",
    "mov  rax, [r15 + 56]",
    "mov  rbx, [r15 + 64]",
    "mov  rcx, [r15 + 72]",
    "jmp  rcx",
    "7:",
    "iretq",
    ".balign 8",
    "4:",
    ".short 23",
    ".quad 0",
    ".balign 8",
    "5:",
    ".quad 0",
    ".quad 0x00af9a000000ffff",
    ".quad 0x00cf92000000ffff",
    "6:",
    ".short 47",
    ".quad 0",
    // Only the third one, that of the NMI. This page is below 4 GiB.
    ".balign 8",
    "8:",
    ".quad 0, 0, 0, 0",
    ".short 0, 8, 0x8e00, 0",
    ".quad 0",
    ".global spare_last_steps_end",
    "spare_last_steps_end:",
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_of_any_size_are_whole_and_go_no_further() {
        let from: [u8; 64] = core::array::from_fn(|i| i as u8 + 1);
        for (start, size) in (0..9).flat_map(|start| (0..40).map(move |size| (start, size))) {
            let mut to = [0xEEu8; 64];
            // SAFETY: inside of both.
            unsafe { copy(from.as_ptr().add(start), to.as_mut_ptr().add(8), size) };
            assert_eq!(to[8..8 + size], from[start..start + size]);
            assert!(to[..8].iter().chain(&to[8 + size..]).all(|&byte| byte == 0xEE), "{start} {size}");
            // SAFETY: as above.
            unsafe { clear(to.as_mut_ptr().add(8), size) };
            assert!(to[8..8 + size].iter().all(|&byte| byte == 0) && to[8 + size..].iter().all(|&byte| byte == 0xEE), "{start} {size}");
        }
    }
}
