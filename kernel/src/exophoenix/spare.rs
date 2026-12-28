//! The spare kernel: an untouched copy of this one, that takes its place when nothing else is left.
//!
//! The copy is made before the first instruction of the kernel changes anything (`boot/high_half.rs`), with what the loader has
//! told. It is never used, only watched, until the kernel cannot go on (`recovery.rs`): then the devices are silenced, the
//! other processors stopped, the damaged kernel is written over with the copy, and the copy starts as if the loader had just
//! put it there. The firmware and the loader are not asked for anything: on a server, they are most of a start.
//!
//! What a disk has is never in the middle of a change (`fs/exofs/store`), so the files are as after a power cut. Programs are
//! started again by `init`.
//!
//! The last steps run while the kernel is being written over: they are a few instructions in a page of their own, with tables
//! of their own.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::arch::x86_64::boot::high_half;
use crate::arch::x86_64::terminal::debug_write;

/// `.text`, `.rodata` and `.data`: the linker script checks that they are not larger.
const IMAGE: usize = 8 << 20;
/// What a loader tells: the largest one of the two kinds is smaller.
const INFO: usize = 16 << 10;
const PAGE: usize = 4096;

/// "NEWK": this kernel has taken the place of another one. With it: how many times since the machine has started.
#[cfg(target_os = "none")]
const LEDGER_TAG_REPLACED: u64 = 0x4E45_574B;

/// How many times in a row the kernel may be replaced within [`SOON_NS`] of its start: a machine that cannot start stops.
const MOST: u64 = 5;
const SOON_NS: u64 = 60_000_000_000;

#[repr(C, align(4096))]
struct Spare {
    /// For the last steps: all of the first 4 GiB at their own address, and the kernel where it runs.
    tables: [[u64; 512]; 6],
    /// Their instructions, then their stack.
    code: [u8; PAGE],
    stack: [u8; PAGE],
    /// What the loader has told.
    info: [u8; INFO],
    /// What the next kernel gets of it, and may change: some of it is only used once.
    given: [u8; INFO],
    note: Note,
    /// Whole pages: nobody can write there after the copy (see [`untouched`]).
    image: Image,
}

#[repr(C, align(4096))]
struct Image([u8; IMAGE]);

/// What goes from a kernel to the next one, and what the copy is.
#[repr(C)]
struct Note {
    /// [`READY`]: there is a copy.
    state: AtomicU64,
    magic: AtomicU64,
    size: AtomicU64,
    /// Of the copy and of what the loader has told.
    sums: [AtomicU64; 2],
    /// How many times in a row the kernel was replaced soon after its start, and how many times in all.
    soon: AtomicU64,
    all: AtomicU64,
    /// The clock of the processor when the last one gave its place.
    at: AtomicU64,
}

const READY: u64 = 0x5350_4152_454B_4552;

/// Neither the loader nor the copy clears it: see the linker script.
#[link_section = ".bss.spare"]
static mut SPARE: core::mem::MaybeUninit<Spare> = core::mem::MaybeUninit::uninit();

fn spare() -> *mut Spare {
    (&raw mut SPARE).cast()
}

fn note() -> &'static Note {
    // SAFETY: always there, and only atomic numbers: any value is one.
    unsafe { &*(&raw const (*spare()).note) }
}

/// Of whole words. Not against an attacker, that would have all of the kernel already: against what damages memory.
fn sum(start: *const u64, words: usize) -> u64 {
    (0..words).fold(0x9E37_79B9_7F4A_7C15, |sum: u64, i| {
        // SAFETY: the callers give words that are there.
        (sum ^ unsafe { start.add(i).read_volatile() }).rotate_left(23).wrapping_mul(0xD6E8_FEB8_6659_FD93)
    })
}

/// How many bytes the loader has told at `info`, if this can be copied.
///
/// # Safety
/// `magic` and `info` are what the loader has given.
unsafe fn size_of_info(magic: u32, info: u64) -> Option<usize> {
    const MULTIBOOT2: u32 = 0x36D7_6289;
    let size = match magic {
        // SAFETY: caller's contract: it starts with its size.
        MULTIBOOT2 => unsafe { (info as *const u32).read() as usize },
        crate::arch::x86_64::boot::memory_map::EXOBOOT_MAGIC_U32 => crate::arch::x86_64::boot::memory_map::EXOBOOT_INFO_SIZE,
        _ => return None,
    };
    (info != 0 && (8..=INFO).contains(&size)).then_some(size)
}

/// Makes the copy. Called by the first function of the kernel, before it changes anything of its image. `start` and `end`: the
/// image in memory.
///
/// # Safety
/// The first processor is alone, and addresses are still physical. `magic` and `info` are what the loader has given.
pub unsafe fn keep(magic: u32, info: u64, start: u64, end: u64) {
    let (spare, note) = (spare(), note());
    // SAFETY: caller's contract. Nobody else uses the spare one.
    unsafe {
        // This is a copy that has just started: everything is there.
        if note.state.load(Ordering::Relaxed) == READY && info == &raw mut (*spare).given as u64 {
            return;
        }
        note.state.store(0, Ordering::Relaxed);
        note.soon.store(0, Ordering::Relaxed);
        note.all.store(0, Ordering::Relaxed);
        let size = (end - start) as usize;
        let Some(told) = size_of_info(magic, info).filter(|_| size <= IMAGE) else { return };
        copy(start as *const u8, &raw mut (*spare).image as *mut u8, size);
        core::arch::asm!("rep stosb", inout("rcx") INFO => _, inout("rdi") &raw mut (*spare).info => _, in("al") 0u8, options(nostack));
        copy(info as *const u8, &raw mut (*spare).info as *mut u8, told);
        note.magic.store(u64::from(magic), Ordering::Relaxed);
        note.size.store(size as u64, Ordering::Relaxed);
        let [image, told] = sums_now(size);
        note.sums[0].store(image, Ordering::Relaxed);
        note.sums[1].store(told, Ordering::Relaxed);
        note.state.store(READY, Ordering::Release);
    }
}

fn sums_now(size: usize) -> [u64; 2] {
    let spare = spare();
    // SAFETY: only addresses inside of it.
    unsafe { [sum((&raw const (*spare).image).cast(), size / 8), sum((&raw const (*spare).info).cast(), INFO / 8)] }
}

/// # Safety
/// As for `copy_nonoverlapping`.
unsafe fn copy(from: *const u8, to: *mut u8, size: usize) {
    // SAFETY: caller's contract. Not a function of the library: no pointer of the kernel is right yet.
    unsafe {
        core::arch::asm!("rep movsb", inout("rcx") size => _, inout("rsi") from => _, inout("rdi") to => _, options(nostack, preserves_flags));
    }
}

/// How many times the kernel was replaced since the machine has started.
pub fn times() -> u64 {
    if note().state.load(Ordering::Acquire) == READY { note().all.load(Ordering::Relaxed) } else { 0 }
}

/// Once this kernel runs: if it has taken the place of another one, says how long it took, and leaves a trace of it.
#[cfg(target_os = "none")]
pub fn say_when_it_runs() {
    let times = times();
    if times == 0 {
        return;
    }
    let ms = crate::arch::x86_64::cpu::tsc::read_tsc().wrapping_sub(note().at.load(Ordering::Relaxed)) / crate::arch::x86_64::cpu::tsc::tsc_khz().max(1);
    debug_write(b"\n[ExoPhoenix] noyau de rechange en marche ");
    crate::boot_seq::debug_e9_usize(ms as usize);
    debug_write(b" ms plus tard\n");
    crate::security::exoledger::exo_ledger_append(crate::security::exoledger::ActionTag::Custom { tag: LEDGER_TAG_REPLACED, data: times });
}

/// Whether the copy is there, and what it was.
pub fn is_sound() -> bool {
    let note = note();
    let size = note.size.load(Ordering::Relaxed) as usize;
    note.state.load(Ordering::Acquire) == READY && size <= IMAGE && sums_now(size) == note.sums.each_ref().map(|sum| sum.load(Ordering::Relaxed))
}

/// The part of the spare kernel that nobody writes to once it is made, whole pages. For the tables of the kernel.
pub fn untouched() -> core::ops::Range<u64> {
    // SAFETY: only the address of a part of it.
    let start = unsafe { &raw const (*spare()).image } as u64;
    start..start + IMAGE as u64
}

/// What the loader has told holds random numbers that say where this kernel is: the next one gets others, that do not tell the
/// former ones. `next`: of the random generator, that those of the loader have reached. `offset`: where they are.
pub fn renew_random(next: &[u8; 64], offset: usize) {
    let note = note();
    if note.state.load(Ordering::Acquire) != READY {
        return;
    }
    // SAFETY: the first processor is alone at the start, and the numbers are inside of what the loader has told.
    unsafe {
        let info = &raw mut (*spare()).info;
        copy(next.as_ptr(), info.cast::<u8>().add(offset), next.len());
        note.sums[1].store(sum(info.cast(), INFO / 8), Ordering::Relaxed);
    }
}

/// A processor has been asked to give the place to the spare kernel: only the first one can. The others wait for a start, and the
/// first one, if it was stopped as them, would start the firmware.
static IS_ASKED: AtomicBool = AtomicBool::new(false);
/// The processor that gives the place, plus one.
static WHO: AtomicU32 = AtomicU32::new(0);
const PATIENCE_MS: u64 = 200;

/// Called first by the handler of the interrupts that nothing holds back.
#[inline]
pub fn handle_nmi() {
    if IS_ASKED.load(Ordering::Acquire) && crate::arch::x86_64::smp::percpu::current_cpu_id() == 0 {
        take_over();
    }
}

/// Gives the place to the spare kernel, or starts the machine again if there is none, if it is damaged, or if it has not been
/// able to go on for long. Returns only on a processor that has nothing to do but wait for the end, or if this kernel has not
/// finished to start: a machine that cannot start stops, and says why.
#[cfg(target_os = "none")]
pub fn take_over() {
    use crate::arch::x86_64::acpi::hpet;
    use crate::arch::x86_64::apic::{self, ipi};
    use crate::arch::x86_64::boot::multiboot2_trampoline::uefi_entry;
    use crate::arch::x86_64::smp::percpu;
    use crate::arch::x86_64::cpu::tsc::tsc_delay_ms;

    crate::arch::x86_64::disable_interrupts();
    if !crate::scheduler::sync::held::tracking_enabled() && times() == 0 {
        return;
    }
    let me = percpu::current_cpu_id();
    if me != 0 {
        if !IS_ASKED.swap(true, Ordering::AcqRel) {
            ipi::send_ipi_nmi(percpu::per_cpu(0).lapic_id as u32);
            // The first processor stops this one.
            tsc_delay_ms(PATIENCE_MS);
            start_the_machine_again("le premier processeur ne répond pas");
        }
        return;
    }
    if WHO.swap(me + 1, Ordering::AcqRel) != 0 {
        start_the_machine_again("faute pendant le remplacement");
    }
    let note = note();
    if !is_sound() {
        start_the_machine_again("pas de noyau de rechange intact");
    }
    let is_soon = crate::scheduler::timer::monotonic_ns() < SOON_NS;
    let soon = if is_soon { note.soon.load(Ordering::Relaxed) + 1 } else { 1 };
    if soon > MOST {
        start_the_machine_again("le noyau de rechange ne tient pas non plus");
    }
    note.soon.store(soon, Ordering::Relaxed);
    note.all.fetch_add(1, Ordering::Relaxed);
    note.at.store(crate::arch::x86_64::cpu::tsc::read_tsc(), Ordering::Relaxed);
    debug_write("\n[ExoPhoenix] noyau remplacé par sa copie intacte\n".as_bytes());

    // Nothing else may write in memory, nor interrupt, from here on.
    ipi::stop_the_others();
    hpet::stop_interrupts();
    crate::drivers::stop_all_cards();
    apic::local_apic::reset();

    let slide = crate::memory::core::layout::kernel_slide();
    let physical = |address: u64| address - slide;
    let spare = spare();
    let bounds = high_half::bounds();
    crate::security::exocage::turn_off_here();
    // SAFETY: interrupts are off and the other processors are stopped: nobody else uses the spare one. The tables have the
    // code that runs now, where it runs, and the last steps, at their physical address.
    unsafe {
        let tables = &mut (*spare).tables;
        let at = |i: usize| physical(tables[i].as_ptr() as u64);
        let places: [u64; 6] = core::array::from_fn(at);
        const HERE: u64 = 0b11;
        const LARGE: u64 = 1 << 7;
        const UNCACHED: u64 = 0b11 << 3;
        let own = crate::memory::virt::page_table::phys_to_table_mut(crate::memory::virt::address_space::KERNEL_AS.pml4_phys());
        tables[0].fill(0);
        tables[0][0] = places[1] | HERE;
        tables[0][256] = places[1] | HERE;
        tables[0][511] = own[511].raw();
        tables[1].fill(0);
        for gib in 0..4u64 {
            tables[1][gib as usize] = places[2 + gib as usize] | HERE;
            for i in 0..512u64 {
                // The last one has the registers of devices.
                let cache = if gib == 3 { UNCACHED } else { 0 };
                tables[2 + gib as usize][i as usize] = gib << 30 | i << 21 | HERE | LARGE | cache;
            }
        }
        let (code, end) = (&raw const spare_last_steps as *const u8, &raw const spare_last_steps_end as *const u8);
        copy(code, &raw mut (*spare).code as *mut u8, end.offset_from(code) as usize);
        copy(&raw const (*spare).info as *const u8, &raw mut (*spare).given as *mut u8, INFO);
        let last = Last {
            root: places[0],
            stack: physical(&raw const (*spare).stack as u64) + PAGE as u64,
            image: physical(&raw const (*spare).image as u64),
            to: bounds.start,
            size: note.size.load(Ordering::Relaxed),
            empty: bounds.empty.start,
            empty_size: bounds.empty.end - bounds.empty.start,
            magic: note.magic.load(Ordering::Relaxed),
            info: physical(&raw const (*spare).given as u64),
            entry: physical(uefi_entry()),
        };
        // In the page of the code, that has the same place in both tables' views.
        let place = (&raw mut (*spare).code as *mut u8).add(PAGE / 2);
        place.cast::<Last>().write(last);
        core::arch::asm!(
            "mov cr3, {root}",
            "jmp {go}",
            root = in(reg) places[0],
            go = in(reg) physical(&raw const (*spare).code as u64),
            in("rdi") physical(place as u64),
            options(noreturn),
        );
    }
}

#[cfg(target_os = "none")]
fn start_the_machine_again(why: &str) -> ! {
    debug_write("\n[ExoPhoenix] la machine redémarre : ".as_bytes());
    debug_write(why.as_bytes());
    debug_write(b"\n");
    crate::arch::x86_64::power::arch_reboot()
}

/// What the last steps need, in the order in which they read it.
#[cfg(target_os = "none")]
#[repr(C)]
struct Last {
    root: u64,
    stack: u64,
    image: u64,
    to: u64,
    size: u64,
    empty: u64,
    empty_size: u64,
    magic: u64,
    info: u64,
    entry: u64,
}

#[cfg(target_os = "none")]
extern "C" {
    static spare_last_steps: u8;
    static spare_last_steps_end: u8;
}

// Runs in the spare page, at its physical address, with rdi = `Last`. Only relative addresses.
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
    // The kernel, over the one that was there, then nothing where it expects nothing.
    "mov  rsi, [r15 + 16]",
    "mov  rdi, [r15 + 24]",
    "mov  rcx, [r15 + 32]",
    "rep movsb",
    "mov  rdi, [r15 + 40]",
    "mov  rcx, [r15 + 48]",
    "xor  eax, eax",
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
    ".short 0",
    ".quad 0",
    ".global spare_last_steps_end",
    "spare_last_steps_end:",
);

#[cfg(not(target_os = "none"))]
pub fn take_over() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// One bit anywhere changes the sum, and so does the order.
    #[test]
    fn damage_is_seen() {
        let words: alloc::vec::Vec<u64> = (0..512).collect();
        let good = sum(words.as_ptr(), 512);
        for bit in (0..512 * 64).step_by(37) {
            let mut damaged = words.clone();
            damaged[bit / 64] ^= 1 << (bit % 64);
            assert_ne!(sum(damaged.as_ptr(), 512), good, "{bit}");
        }
        let mut other = words.clone();
        other.swap(3, 4);
        assert_ne!(sum(other.as_ptr(), 512), good);
    }
}
