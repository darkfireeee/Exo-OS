//! The spare kernel: an untouched copy of this one, that takes its place when nothing else is left.
//!
//! The copy is made before the first instruction of the kernel changes anything (`boot/high_half.rs`), with what the loader has
//! told. It is never used, only watched, until the kernel cannot go on (`recovery.rs`): then the devices are silenced, the
//! other processors stopped, the damaged kernel is written over with the copy, and the copy starts as if the loader had just
//! put it there. The firmware and the loader are not asked for anything: on a server, they are most of a start.
//!
//! What a disk has is never in the middle of a change (`fs/exofs/store`), and what it did not have yet is left to the copy
//! (`heritage/`): files are as they were. Programs are started again by `init`.
//!
//! The last steps run while the kernel is being written over: they are a few instructions in a page of their own, with tables
//! of their own.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::heritage;
use crate::arch::x86_64::boot::change_over::{self, copy};
use crate::arch::x86_64::boot::high_half;
use crate::arch::x86_64::exceptions::ExceptionFrame;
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
    /// The clock of the processor when the last one gave its place, and that of the programs (ns).
    at: AtomicU64,
    time: AtomicU64,
    /// The letters that the last one has left (`heritage/`), for the files and for the programs. 0 if there is none.
    left: [AtomicU64; 2],
    /// What the numbers of files depend on (`activity::secret_of`), 0 if nobody has asked for any.
    secret: [AtomicU64; 4],
}

const READY: u64 = 0x5350_4152_454B_4552;

/// Neither the loader nor the copy clears it: see the linker script.
#[link_section = ".bss.spare"]
static mut SPARE: core::mem::MaybeUninit<Spare> = core::mem::MaybeUninit::uninit();

/// What is there may come from the kernel before this one. The compiler only sees memory that nobody has written, for which it may
/// answer anything: it is not told where this address comes from.
fn spare() -> *mut Spare {
    core::hint::black_box((&raw mut SPARE).cast())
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
        note.left.iter().chain(&note.secret).for_each(|word| word.store(0, Ordering::Relaxed));
        let size = (end - start) as usize;
        let Some(told) = size_of_info(magic, info).filter(|_| size <= IMAGE) else { return };
        copy(start as *const u8, &raw mut (*spare).image as *mut u8, size);
        change_over::clear(&raw mut (*spare).info as *mut u8, INFO);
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

/// That of the kernel before this one.
pub fn former_secret() -> Option<[u8; 32]> {
    if times() == 0 {
        return None;
    }
    let mut key = [0; 32];
    key.as_chunks_mut().0.iter_mut().zip(&note().secret).for_each(|(part, word)| *part = word.load(Ordering::Relaxed).to_le_bytes());
    (key != [0; 32]).then_some(key)
}

fn letter(which: usize) -> u64 {
    if cfg!(test) || note().state.load(Ordering::Acquire) == READY { note().left[which].load(Ordering::Acquire) } else { 0 }
}

/// What the kernel before this one has left of its files, 0 if there is nothing.
pub fn left() -> u64 {
    letter(0)
}

/// This letter is for the next kernel. 0: there is none any more.
pub fn leave(letter: u64) {
    note().left[0].store(letter, Ordering::Release);
}

/// As [`left`], for the programs.
pub fn left_programs() -> u64 {
    letter(1)
}

pub fn leave_programs(letter: u64) {
    note().left[1].store(letter, Ordering::Release);
}

/// Where the clock of the programs starts (ns), when that of the processor is `now` and does `hz` a second: it never goes back, and
/// some of them were there before this kernel.
pub fn first_time(now: u64, hz: u64) -> u64 {
    if times() == 0 {
        return 0;
    }
    let first = goes_on_from(note().time.load(Ordering::Relaxed), now.wrapping_sub(note().at.load(Ordering::Relaxed)), hz);
    STARTED_AT.store(first, Ordering::Relaxed);
    first
}

/// The clock of the programs when this kernel has started (ns).
static STARTED_AT: AtomicU64 = AtomicU64::new(0);

/// `last`, and what has gone by since: `turns` of a clock that does `hz` a second. What a damaged kernel could not have told is 0.
fn goes_on_from(last: u64, turns: u64, hz: u64) -> u64 {
    const SECOND: u64 = 1_000_000_000;
    /// No machine is on for so long, and no kernel takes so long to start.
    const MOST: [u64; 2] = [100 * 365 * 86_400 * SECOND, 3_600 * SECOND];
    let since = u64::try_from(u128::from(turns) * u128::from(SECOND) / u128::from(hz.max(1))).unwrap_or(u64::MAX);
    if last > MOST[0] || since > MOST[1] { 0 } else { last + since }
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
/// How long the first processor is waited for: to come, then to be done. In between it reads the whole copy, which alone takes
/// longer than to come on a slow computer: started again meanwhile, the machine would lose what is about to be saved.
#[cfg(target_os = "none")]
const COMES_IN_MS: u64 = 1_000;
#[cfg(target_os = "none")]
const IS_DONE_IN_MS: u64 = 10_000;

/// Called first by the handler of the interrupts that nothing holds back. `true`: there is nothing else to do.
#[inline]
pub fn handle_nmi(frame: &ExceptionFrame) -> bool {
    let is_first = crate::arch::x86_64::smp::percpu::current_cpu_id() == 0;
    let is_leaving = WHO.load(Ordering::Acquire) != 0;
    // Whoever asks does so again and again.
    if (if is_first { !is_leaving && IS_ASKED.load(Ordering::Acquire) } else { is_leaving }) && heritage::stopped::is_at_a_door(frame) {
        return true;
    }
    if is_leaving {
        if !is_first {
            // SAFETY: the first processor stops this one: nothing else runs here any more.
            unsafe { heritage::stopped::write_down(Some(frame)) };
            crate::arch::x86_64::halt_cpu();
        }
        // It is already leaving: whoever else asks has nothing to add.
        if heritage::is_stuck() {
            heritage::say_that_it_is_cut("trop long", frame.rip);
            take_over();
        }
        return true;
    }
    if IS_ASKED.load(Ordering::Acquire) && is_first {
        take_over_from(Some(frame));
    }
    false
}

/// What the kernel that leaves runs on: not the stack of whatever has stopped, nor that of an interrupt that may come again.
#[cfg(target_os = "none")]
#[repr(C, align(16))]
struct Stack([u8; 64 << 10]);
#[cfg(target_os = "none")]
static mut STACK: Stack = Stack([0; 64 << 10]);

/// Leaves what can be, then gives the place. Called again when a part of this was cut.
///
/// # Safety
/// The other processors are stopped for good, this is the first one, and its interrupts are off.
#[cfg(target_os = "none")]
unsafe fn leave_on_own_stack() -> ! {
    unsafe extern "C" fn leave(_top: *mut Stack) -> ! {
        // SAFETY: caller's contract. Nothing that was interrupted goes on, and this has its own stack.
        unsafe {
            change_over::let_nmis_come();
            heritage::write();
            give_the_place()
        }
    }
    // SAFETY: caller's contract: nobody else uses this stack, and what it had is given up.
    unsafe { crate::arch::x86_64::exceptions::landing::run_below((&raw mut STACK).add(1), leave) }
}

/// Gives the place to the spare kernel, or starts the machine again if there is none, if it is damaged, or if it has not been
/// able to go on for long. Returns only on a processor that has nothing to do but wait for the end, or if this kernel has not
/// finished to start: a machine that cannot start stops, and says why.
#[cfg(target_os = "none")]
pub fn take_over() {
    take_over_from(None);
}

/// Whether the spare kernel can be asked for what is the trouble of one program only: once, then not for a while. A program that
/// brings faults on purpose must not stop all the others again and again.
pub fn may_be_asked() -> bool {
    const A_WHILE_NS: u64 = 300_000_000_000;
    let note = note();
    let age = crate::scheduler::timer::monotonic_ns().saturating_sub(STARTED_AT.load(Ordering::Relaxed));
    is_sound() && (note.all.load(Ordering::Relaxed) == 0 || age > A_WHILE_NS)
}

/// `frame`: what this processor was doing, if an NMI has asked it.
#[cfg(target_os = "none")]
fn take_over_from(frame: Option<&ExceptionFrame>) {
    use crate::arch::x86_64::apic::ipi;
    use crate::arch::x86_64::smp::percpu;
    use crate::arch::x86_64::cpu::tsc::tsc_delay_ms;

    crate::arch::x86_64::disable_interrupts();
    if heritage::is_at_work() {
        // SAFETY: it has begun: only the first processor runs.
        unsafe { leave_on_own_stack() }
    }
    if !crate::scheduler::sync::held::tracking_enabled() && times() == 0 {
        return;
    }
    let me = percpu::current_cpu_id();
    if me != 0 {
        if !IS_ASKED.swap(true, Ordering::AcqRel) {
            // The first processor stops this one.
            for _ in 0..COMES_IN_MS {
                ipi::send_ipi_nmi(percpu::per_cpu(0).lapic_id as u32);
                tsc_delay_ms(1);
                if WHO.load(Ordering::Acquire) != 0 {
                    break;
                }
            }
            if WHO.load(Ordering::Acquire) == 0 {
                start_the_machine_again("le premier processeur ne répond pas");
            }
            tsc_delay_ms(IS_DONE_IN_MS);
            start_the_machine_again("le remplacement ne finit pas");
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
    let is_soon = crate::scheduler::timer::monotonic_ns().saturating_sub(STARTED_AT.load(Ordering::Relaxed)) < SOON_NS;
    let soon = if is_soon { note.soon.load(Ordering::Relaxed) + 1 } else { 1 };
    if soon > MOST {
        start_the_machine_again("le noyau de rechange ne tient pas non plus");
    }
    note.soon.store(soon, Ordering::Relaxed);
    note.all.fetch_add(1, Ordering::Relaxed);
    note.at.store(crate::arch::x86_64::cpu::tsc::read_tsc(), Ordering::Relaxed);
    note.time.store(crate::scheduler::timer::clock::monotonic_ns(), Ordering::Relaxed);
    if let Some(key) = crate::security::activity::key() {
        note.secret.iter().zip(key.as_chunks().0).for_each(|(word, part)| word.store(u64::from_le_bytes(*part), Ordering::Relaxed));
    }
    debug_write("\n[ExoPhoenix] noyau remplacé par sa copie intacte\n".as_bytes());

    // Nothing else may write in memory from here on. The others first say what their programs were doing.
    // SAFETY: this processor only leaves from here on.
    unsafe { heritage::stopped::write_down(frame) };
    heritage::stopped::ask_the_others(crate::arch::x86_64::smp::init::smp_cpu_count());
    ipi::stop_the_others();
    crate::drivers::stop_all_cards();
    // SAFETY: as it says.
    unsafe { leave_on_own_stack() }
}

/// The last steps of this kernel.
///
/// # Safety
/// As for [`leave_on_own_stack`].
#[cfg(target_os = "none")]
unsafe fn give_the_place() -> ! {
    use crate::arch::x86_64::{acpi::hpet, apic, boot::multiboot2_trampoline::uefi_entry};

    let note = note();
    hpet::stop_interrupts();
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
        copy(&raw const (*spare).info as *const u8, &raw mut (*spare).given as *mut u8, INFO);
        let last = change_over::Last {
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
        let code = &raw mut (*spare).code as *mut u8;
        change_over::begin(code, physical(code as u64), last)
    }
}

#[cfg(target_os = "none")]
fn start_the_machine_again(why: &str) -> ! {
    debug_write("\n[ExoPhoenix] la machine redémarre : ".as_bytes());
    debug_write(why.as_bytes());
    debug_write(b"\n");
    crate::arch::x86_64::power::arch_reboot()
}

#[cfg(not(target_os = "none"))]
pub fn take_over() {}

#[cfg(not(target_os = "none"))]
fn take_over_from(_frame: Option<&ExceptionFrame>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_of_programs_never_goes_back() {
        const SECOND: u64 = 1_000_000_000;
        assert_eq!(goes_on_from(5 * SECOND, 6_000, 2_000), 8 * SECOND);
        assert_eq!(goes_on_from(5 * SECOND, 0, 2_000), 5 * SECOND);
        // A processor that does not say how fast it is.
        assert_eq!(goes_on_from(5 * SECOND, 3, 0), 8 * SECOND);
        // What only a damaged kernel says: the clock starts as on a machine that was just switched on.
        assert_eq!(goes_on_from(u64::MAX, 6_000, 2_000), 0);
        assert_eq!(goes_on_from(5 * SECOND, u64::MAX, 2_000), 0);
    }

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
