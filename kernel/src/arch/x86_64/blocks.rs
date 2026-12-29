//! `memcpy`, `memmove` and `memset` of the kernel.
//!
//! Those that the compiler brings do the same, as fast. But they are among the instructions that the kernel runs most, and one of them
//! that is damaged (`exophoenix/vote.rs`) may give any number of bytes to `rep`: it then writes over all the memory of the machine, and
//! nothing is left that could repair anything. Here, each number is compared with the one that was asked for, that was kept
//! elsewhere. If it is more, the kernel stops there, as for any other fault, and the code is repaired before the work is made again.
//! At the end, as many bytes have to be done as were asked for: with less, somebody would get what was there before.
//! Nobody asks for 4 GiB: such a size is the result of a wrong subtraction, and is refused as well.

macro_rules! blocks {
    ($copy:literal, $move:literal, $set:literal) => {
        core::arch::global_asm!(
            ".section .text",
            ".balign 16",
            concat!(".global ", $copy),
            concat!(".type ", $copy, ", @function"),
            concat!($copy, ":"),
            "mov  rax, rdi",
            "mov  r10, rdx", // what was asked for
            "mov  r9, rdx",
            "shr  r9, 32",
            "jnz  9f",
            // Forwards. Up to a multiple of 8, by words, then what is left.
            "2:",
            "mov  ecx, edi",
            "neg  ecx",
            "and  ecx, 7",
            "cmp  rdx, rcx",
            "cmovb rcx, rdx",
            "sub  rdx, rcx",
            "cmp  rcx, r10",
            "ja   9f",
            "rep movsb",
            "mov  rcx, rdx",
            "shr  rcx, 3",
            "lea  r9, [rcx * 8]",
            "cmp  r9, r10",
            "ja   9f",
            "rep movsq",
            "mov  ecx, edx",
            "and  ecx, 7",
            "cmp  rcx, r10",
            "ja   9f",
            "rep movsb",
            "lea  r9, [rax + r10]",
            "cmp  rdi, r9",
            "jne  9f",
            "ret",
            "9:",
            "cld",
            "ud2",
            concat!(".size ", $copy, ", . - ", $copy),
            ".balign 16",
            concat!(".global ", $move),
            concat!(".type ", $move, ", @function"),
            concat!($move, ":"),
            "mov  rax, rdi",
            "mov  r10, rdx",
            "mov  r9, rdx",
            "shr  r9, 32",
            "jnz  9b",
            "mov  rcx, rdi",
            "sub  rcx, rsi",
            "cmp  rcx, rdx",
            "jae  2b",
            // It starts inside of what is read: backwards.
            "lea  rdi, [rdi + rdx - 1]",
            "lea  rsi, [rsi + rdx - 1]",
            "mov  ecx, edx",
            "and  ecx, 7",
            "cmp  rcx, r10",
            "ja   9b",
            "std",
            "rep movsb",
            "sub  rdi, 7",
            "sub  rsi, 7",
            "mov  rcx, rdx",
            "shr  rcx, 3",
            "lea  r9, [rcx * 8]",
            "cmp  r9, r10",
            "ja   9b",
            "rep movsq",
            "cld",
            "lea  r9, [rdi + 8]", // before the first word
            "cmp  r9, rax",
            "jne  9b",
            "ret",
            concat!(".size ", $move, ", . - ", $move),
            ".balign 16",
            concat!(".global ", $set),
            concat!(".type ", $set, ", @function"),
            concat!($set, ":"),
            "mov  r8, rdi",
            "mov  r10, rdx",
            "mov  r9, rdx",
            "shr  r9, 32",
            "jnz  9b",
            "movzx eax, sil",
            "movabs rcx, 0x0101010101010101",
            "imul rax, rcx",
            "mov  ecx, edi",
            "neg  ecx",
            "and  ecx, 7",
            "cmp  rdx, rcx",
            "cmovb rcx, rdx",
            "sub  rdx, rcx",
            "cmp  rcx, r10",
            "ja   9b",
            "rep stosb",
            "mov  rcx, rdx",
            "shr  rcx, 3",
            "lea  r9, [rcx * 8]",
            "cmp  r9, r10",
            "ja   9b",
            "rep stosq",
            "mov  ecx, edx",
            "and  ecx, 7",
            "cmp  rcx, r10",
            "ja   9b",
            "rep stosb",
            "lea  r9, [r8 + r10]",
            "cmp  rdi, r9",
            "jne  9b",
            "mov  rax, r8",
            "ret",
            concat!(".size ", $set, ", . - ", $set),
        );
    };
}

#[cfg(target_os = "none")]
blocks!("memcpy", "memmove", "memset");
// The tests have those of their own system: these are only for the test below.
#[cfg(all(test, not(target_os = "none")))]
blocks!("exo_memcpy", "exo_memmove", "exo_memset");

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use std::vec::Vec;

    extern "C" {
        fn exo_memcpy(to: *mut u8, from: *const u8, size: usize) -> *mut u8;
        fn exo_memmove(to: *mut u8, from: *const u8, size: usize) -> *mut u8;
        fn exo_memset(to: *mut u8, byte: i32, size: usize) -> *mut u8;
    }

    /// Every size and every place, with what is before and after: nothing else changes.
    #[test]
    fn blocks_go_where_they_are_asked_to() {
        const ROOM: usize = 160;
        let fresh = || -> Vec<u8> { (0..ROOM).map(|i| (i * 37 + 11) as u8).collect() };
        for size in 0..70 {
            for to in 8..24 {
                let (from, mut there, mut expected) = (fresh(), vec![0xEE; ROOM], vec![0xEE; ROOM]);
                expected[to..to + size].copy_from_slice(&from[13..13 + size]);
                // SAFETY: inside of both.
                let answer = unsafe { exo_memcpy(there.as_mut_ptr().add(to), from.as_ptr().add(13), size) };
                assert!(answer == there[to..].as_mut_ptr() && there == expected, "{size} bytes to {to}");

                let mut expected = there.clone();
                expected[to..to + size].fill(size as u8 | 0x80);
                // SAFETY: as above. Only the last byte of the number counts.
                let answer = unsafe { exo_memset(there.as_mut_ptr().add(to), 0x700 | size as i32 | 0x80, size) };
                assert!(answer == there[to..].as_mut_ptr() && there == expected, "{size} bytes at {to}");

                // Both ways, by any distance.
                let (mut there, mut expected) = (fresh(), fresh());
                expected.copy_within(16..16 + size, to);
                // SAFETY: as above.
                let answer = unsafe { exo_memmove(there.as_mut_ptr().add(to), there.as_ptr().add(16), size) };
                assert!(answer == there[to..].as_mut_ptr() && there == expected, "{size} bytes from 16 to {to}");
            }
        }
    }

    /// A size that is the result of a wrong subtraction stops there, instead of writing over all the memory.
    #[test]
    fn a_size_that_nobody_has_is_refused() {
        use std::os::unix::process::ExitStatusExt;
        const WHICH: &str = "EXO_BLOCKS_WHICH";
        const SIGILL: i32 = 4;
        let sizes = [1usize << 32, 1 << 63, usize::MAX - 9];
        if let Ok(which) = std::env::var(WHICH) {
            let (which, mut there, from) = (which.parse::<usize>().unwrap(), [0u8; 64], [1u8; 64]);
            let size = sizes[which / 3];
            // SAFETY: none: this process is there to be stopped.
            unsafe {
                match which % 3 {
                    0 => exo_memcpy(there.as_mut_ptr(), from.as_ptr(), size),
                    1 => exo_memmove(there.as_mut_ptr(), from.as_ptr(), size),
                    _ => exo_memset(there.as_mut_ptr(), 1, size),
                };
            }
            std::process::exit(0);
        }
        for which in 0..9 {
            let mut again = std::process::Command::new(std::env::current_exe().unwrap());
            again.args(["--exact", "arch::x86_64::blocks::tests::a_size_that_nobody_has_is_refused"]).env(WHICH, which.to_string());
            let output = again.output().unwrap();
            // Each test may have a process of its own: then only these words say how it has ended.
            let words = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.signal() == Some(SIGILL) || words.contains("exited with signal 4\n"), "case {which}: {words}");
        }
    }

    #[test]
    fn large_blocks_are_whole() {
        let from: Vec<u8> = (0..100_003u32).map(|i| (i * 7 + (i >> 8)) as u8).collect();
        let mut to = vec![0; from.len()];
        // SAFETY: both have that size, and `to` one more part.
        unsafe {
            exo_memcpy(to.as_mut_ptr(), from.as_ptr(), from.len());
            assert!(to == from);
            exo_memmove(to.as_mut_ptr().add(5), to.as_ptr(), from.len() - 5);
            assert!(to[5..] == from[..from.len() - 5]);
            exo_memmove(to.as_mut_ptr(), to.as_ptr().add(5), from.len() - 5);
            assert!(to[..from.len() - 5] == from[..from.len() - 5]);
        }
    }
}
