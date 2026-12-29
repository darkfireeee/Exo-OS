//! The programs that the kernel before has left, made again by this one.
//!
//! Their pages and their tables are where they were: `memory.rs` has kept them. Only the top table is new, since it leads to this
//! kernel as well. They get the numbers that they had, before anybody else can have them, and go on once the servers are there.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use super::letter::{each_page, Reader};
use super::place;
use super::record::{unpack, File, Program, Registers, Thread};
use super::tables;
use crate::arch::x86_64::exceptions::landing;
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::arch::x86_64::terminal::debug_write;
use crate::exophoenix::spare;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::memory::core::{PageFlags, PhysAddr, VirtAddr};
use crate::memory::virt::address_space::UserAddressSpace;
use crate::memory::virt::vma::{VmaBacking, VmaDescriptor, VmaFlags};
use crate::process::core::pcb::{Credentials, Groups, ProcessControlBlock, ProcessState};
use crate::process::core::pid::{Pid, Tid, PID_ALLOCATOR, TID_ALLOCATOR};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::core::tcb::{ProcessThread, ThreadAddress};
use crate::process::signal::default::{SigAction, SigActionKind};
use crate::scheduler::core::task::{CpuId, Priority, SchedPolicy, ThreadControlBlock, ThreadId};
use crate::scheduler::smp::{placement, CpuSet};
use crate::scheduler::sync::spinlock::SpinLock;
use crate::security::zero_trust;

struct Waiting(Vec<NonNull<ThreadControlBlock>>);

// SAFETY: threads that nobody runs yet, and that only this list knows.
unsafe impl Send for Waiting {}

/// Threads that go on once the servers are there.
static WAITING: SpinLock<Waiting> = SpinLock::new(Waiting(Vec::new()));

/// Makes the programs of the letter again. Called once `init` exists and before it runs: nobody else has a number yet.
pub fn make_programs() {
    let first = spare::left_programs();
    if first == 0 {
        return;
    }
    let programs = read(first);
    // Whatever becomes of them, they are only made once.
    spare::leave_programs(0);
    let numbers: Vec<u64> = programs.iter().map(|program| program.process.pid).collect();
    let mut count = 0;
    for program in &programs {
        // SAFETY: this kernel has not started any program: the letter says who has these pages.
        match unsafe { make(program, &numbers) } {
            Ok(threads) => {
                WAITING.lock().0.extend(threads);
                count += 1;
            }
            Err(why) => debug_write(alloc::format!("\n[ExoPhoenix] le programme {} est perdu : {why}\n", program.process.pid).as_bytes()),
        }
    }
    let _is_whole = each_page(first, &place::is_kept, &mut |page| {
        if place::is_somebodys(page) {
            place::give_back(page);
        }
    });
    debug_write(alloc::format!("\n[ExoPhoenix] {count} programmes repris du noyau précédent\n").as_bytes());
}

fn read(first: u64) -> Vec<Program> {
    let mut programs = Vec::new();
    let Some(mut text) = Reader::new(first, &place::is_kept) else { return programs };
    while let Some(Some(program)) = Program::read(&mut text) {
        programs.push(program);
    }
    programs
}

/// The servers are there: the programs go on.
pub fn go_on() {
    let threads = core::mem::take(&mut WAITING.lock().0);
    for thread in threads {
        // SAFETY: made by `make`, given to nobody yet, and no queue is locked.
        unsafe {
            let cpu = placement::for_new_thread(false, CpuId(0), &thread.as_ref().cpu_affinity_mask());
            crate::scheduler::core::switch::start_thread(cpu, thread);
        }
    }
}

/// # Safety
/// The pages that `program` names are its own, and nobody has used them since.
unsafe fn make(program: &Program, numbers: &[u64]) -> Result<Vec<NonNull<ThreadControlBlock>>, &'static str> {
    let process = &program.process;
    let pid = Pid(process.pid as u32);
    let (main, _) = program.threads.first().ok_or("il n'a rien à faire")?;
    // SAFETY: caller's contract.
    let memory = unsafe { memory_of(program) }?;
    let root = memory.pml4_phys();
    let users = Credentials {
        uid: process.users[0] as u32,
        gid: process.users[1] as u32,
        euid: process.users[2] as u32,
        egid: process.users[3] as u32,
        suid: process.users[4] as u32,
        sgid: process.users[5] as u32,
        groups: Groups::new(&program.groups.iter().map(|&group| group as u32).collect::<Vec<_>>()).ok_or("ses groupes")?,
    };
    if !PID_ALLOCATOR.take(pid.0) {
        return Err("son numéro est pris");
    }
    // A parent that was not kept: `init` collects the end of this one.
    let parent = if numbers.contains(&process.ppid) { process.ppid as u32 } else { Pid::INIT.0 };
    let most = program.files.iter().map(|file| file.number + 1).max().unwrap_or(0).max(1024) as usize;
    let pcb = ProcessControlBlock::try_new(pid, Pid(parent), ThreadId(main.tid), users, most, root.as_u64(), Box::into_raw(memory) as usize);
    let pcb = pcb.ok_or("plus de mémoire")?;
    tell(&pcb, program).ok_or("ses réglages")?;
    open_files(&pcb, &program.files)?;
    let mut threads = Vec::new();
    for (thread, floating) in &program.threads {
        threads.push(make_thread(&pcb, thread, floating).ok_or("un de ses fils")?);
    }
    PROCESS_REGISTRY.insert(pcb).map_err(|_| "la liste des programmes est pleine")?;
    if let Some(pcb) = PROCESS_REGISTRY.find_by_pid(pid) {
        zero_trust::take_back_restrictions(pid.0, process.restrictions);
        crate::security::activity::started_a_program(pcb);
    }
    Ok(threads)
}

/// # Safety
/// As for [`make`].
unsafe fn memory_of(program: &Program) -> Result<Box<UserAddressSpace>, &'static str> {
    let process = &program.process;
    // SAFETY: caller's contract.
    let root = unsafe { tables::new_top(process.root) }.ok_or("plus de mémoire")?;
    let memory = Box::new(UserAddressSpace::new(PhysAddr::new(root), process.pid));
    for area in &program.areas {
        let copy = VmaFlags::from_bits(area.flags as u32);
        // What came from a file is there as a whole: it is memory like any other from now on.
        let mut made = Box::new(VmaDescriptor::new(
            VirtAddr::new(area.start), VirtAddr::new(area.end), copy, PageFlags::from_bits(area.page_flags), VmaBacking::Anonymous,
        ));
        made.file = None;
        // SAFETY: a new area, that the tree has from now on.
        if !unsafe { memory.insert_vma(Box::into_raw(made)) } {
            return Err("sa mémoire");
        }
    }
    memory.heap_start.store(process.heap[2], Ordering::Release);
    memory.heap_end.store(process.heap[3], Ordering::Release);
    Ok(memory)
}

/// What a `fork` would copy from the parent.
fn tell(pcb: &ProcessControlBlock, program: &Program) -> Option<()> {
    let process = &program.process;
    let bytes = |words: &[u64]| -> Vec<u8> { words.iter().flat_map(|word| word.to_le_bytes()).collect() };
    pcb.set_name_bytes(&bytes(&process.name));
    pcb.set_image_id(bytes(&process.image).try_into().ok()?);
    pcb.set_pgroup_id(process.pgid as u32);
    pcb.set_session_id(process.sid as u32);
    pcb.flags.fetch_or(process.flags as u32, Ordering::Release);
    pcb.swap_umask(process.umask as u32);
    pcb.set_pdeathsig(process.pdeathsig as u32);
    pcb.brk_start.store(process.heap[0], Ordering::Release);
    pcb.brk_current.store(process.heap[1], Ordering::Release);
    pcb.signal_tcb_vaddr.store(process.signal_page, Ordering::Release);
    pcb.past_ns.store(process.past_ns, Ordering::Release);
    pcb.children_ns.store(process.children_ns, Ordering::Release);
    pcb.limits.set_all(&program.limits);
    let folder = unpack(&program.folder)?;
    *pcb.working_directory.lock() = (!folder.is_empty()).then(|| Arc::new(folder));
    let mut handlers = pcb.sig_handlers.lock();
    for told in &program.handlers {
        let kind = if told.kind == SigActionKind::User as u64 { SigActionKind::User } else { SigActionKind::Ignore };
        handlers.set(told.signal as u8, SigAction { kind, handler: told.handler, flags: told.flags as u32, mask: told.mask, restorer: told.restorer });
    }
    drop(handlers);
    if process.is_limited != 0 {
        crate::security::capability::files::take_back(pcb, &program.given);
    }
    pcb.set_state(ProcessState::Running);
    Some(())
}

fn size_of_file(blob: &BlobId) -> Option<u64> {
    if crate::syscall::fs_bridge::is_device(blob) {
        return Some(0);
    }
    if crate::fs::exofs::syscall::blob_load::is_there(blob) != Ok(true) {
        return None;
    }
    crate::fs::exofs::cache::BLOB_CACHE.len(blob).map(|size| size as u64)
}

fn open_files(pcb: &ProcessControlBlock, files: &[File]) -> Result<(), &'static str> {
    let owner = u64::from(pcb.pid.0);
    // Those that share a place in the file share it again.
    let mut opened: Vec<(u64, u32)> = Vec::new();
    for file in files {
        let handle = if file.open == 0 {
            crate::syscall::fs_bridge::tty_handle()
        } else if let Some(&(_, first)) = opened.iter().find(|&&(open, _)| open == file.open) {
            OBJECT_TABLE.dup_checked_for_owner(first, owner).map_err(|_| "ses fichiers ouverts")?
        } else {
            let mut blob = BlobId::ZERO;
            blob.0.as_chunks_mut().0.iter_mut().zip(file.blob).for_each(|(part, word)| *part = word.to_le_bytes());
            let size = size_of_file(&blob).ok_or("un de ses fichiers n'est plus là")?;
            let handle = OBJECT_TABLE.open(blob, file.flags as u32, size, owner).map_err(|_| "ses fichiers ouverts")?;
            let is_as_before = OBJECT_TABLE.set_cursor(handle, file.cursor).and_then(|()| if file.is_folder != 0 { OBJECT_TABLE.set_folder(handle) } else { Ok(()) });
            is_as_before.map_err(|_| "ses fichiers ouverts")?;
            opened.push((file.open, handle));
            handle
        };
        if !pcb.files.lock().install_at(file.number as i32, handle.into(), file.number_flags as u32) {
            return Err("ses fichiers ouverts");
        }
    }
    Ok(())
}

fn make_thread(pcb: &ProcessControlBlock, told: &Thread, floating: &[u64]) -> Option<NonNull<ThreadControlBlock>> {
    let tid = Tid(told.tid as u32);
    if !TID_ALLOCATOR.take(tid.0) {
        return None;
    }
    let policy = SchedPolicy::from_posix(told.policy as u32)?;
    let mut thread = ProcessThread::new(tid, pcb.pid, pcb.cr3.load(Ordering::Acquire), policy, Priority(told.priority as u8))?;
    let [entry_point, initial_rsp, tls_base, entry_arg0, sigaltstack_base, sigaltstack_size] = told.addresses;
    thread.addresses = ThreadAddress { entry_point, initial_rsp, tls_base, entry_arg0, sigaltstack_base, sigaltstack_size };
    thread.tls_gs_base.store(told.fs_base, Ordering::Release);
    thread.clear_child_tid.store(told.clear_child_tid, Ordering::Release);
    thread.name.lock().as_chunks_mut().0.iter_mut().zip(told.name).for_each(|(part, word)| *part = word.to_le_bytes());
    let task = thread.tcb_mut();
    (task.fs_base, task.user_gs_base) = (told.fs_base, told.gs_base);
    task.signal_mask.store(told.signal_mask, Ordering::Release);
    // The first ones, and all the others or none of them: programs do not count that far.
    let others = if told.processors == u64::MAX { CpuSet::ALL } else { CpuSet::EMPTY };
    task.set_cpu_affinity_mask(others);
    task.cpu_affinity.store(told.processors, Ordering::Release);
    // SAFETY: the area of this new thread.
    unsafe { crate::scheduler::fpu::save_restore::take_words(task, floating) };
    // SAFETY: a new stack, that nobody uses yet.
    unsafe { prepare_stack(task, &told.registers) };
    let thread = Box::into_raw(thread);
    if pcb.main_thread_ptr().is_null() {
        pcb.set_main_thread_ptr(thread);
    } else if pcb.register_thread_ptr(thread) {
        // The process counts the main one from the start. It ends with its last thread, and not before.
        pcb.inc_threads();
    } else {
        // SAFETY: given to nobody.
        drop(unsafe { Box::from_raw(thread) });
        return None;
    }
    // SAFETY: it stays there as long as the process does.
    NonNull::new(unsafe { (*thread).tcb_ptr() })
}

/// As if the thread had been in a system call, that was about to end, when the processor changed thread.
///
/// # Safety
/// Nobody uses the stack of `task`.
unsafe fn prepare_stack(task: &mut ThreadControlBlock, registers: &Registers) {
    /// Direction, traps and privileges are those of any program. As for the return from a signal.
    const FLAGS: u64 = 0x0024_0CD5;
    let &Registers { rax, rbx, rcx, rdx, rsi, rdi, rbp, rsp, r8, r9, r10, r11, r12, r13, r14, r15, rip, rflags } = registers;
    let top = task.kstack_top();
    let call = top - size_of::<SyscallFrame>() as u64;
    let rflags = rflags & FLAGS | 0x202;
    // What `context_switch_asm` takes back: six registers, then where to go. The stack is then as after a `call`.
    let start = (call & !15) - 8;
    // SAFETY: caller's contract: both are inside of the stack.
    unsafe {
        (call as *mut SyscallFrame).write(SyscallFrame {
            rax, r9, r8, r10, rdx, rdi, rsi, rsp, r15, r14, r13, r12, rbx, rbp, r11: rflags, rcx: rip, keeps_all: 1, kept_r11: r11, kept_rcx: rcx,
        });
        (start as *mut u64).write(0);
        (start as *mut u64).sub(1).write(goes_on as *const () as u64);
        (start as *mut u64).sub(7).cast::<[u64; 6]>().write([0; 6]);
    }
    task.kstack_ptr = start - 7 * 8;
}

/// Those of a thread that has never run, from the stack that [`prepare_stack`] or a `fork` has made for it: the kernel may be
/// replaced again before the programs go on. `None`: nothing of the kind is there.
///
/// # Safety
/// Nobody uses the stack of `task`.
pub(super) unsafe fn before_its_start(task: &ThreadControlBlock) -> Option<Registers> {
    extern "C" {
        fn fork_child_trampoline();
    }
    /// What a `fork` puts there: `init_fork_child_kstack_frame`.
    const FORK: u64 = 18 * 8;
    let (top, at) = (task.kstack_top(), task.kstack_ptr);
    let is_there = at.is_multiple_of(8) && at.checked_add(FORK).is_some_and(|end| end <= top && top - at <= 4096);
    if !is_there {
        return None;
    }
    // SAFETY: inside of its stack, that nobody uses.
    let words = unsafe { (at as *const [u64; 18]).read() };
    if words[6] == goes_on as *const () as u64 {
        // SAFETY: as above: [`prepare_stack`] has put it there.
        return Some(super::programs::of_a_call(unsafe { &*((top - size_of::<SyscallFrame>() as u64) as *const SyscallFrame) }));
    }
    let [rbx, rbp, r12, r13, r14, r15, start, rdi, rsi, rdx, r10, r8, r9, rip, _, rflags, rsp, _] = words;
    (start == fork_child_trampoline as *const () as u64).then(|| Registers {
        rax: 0, rbx, rcx: rip, rdx, rsi, rdi, rbp, rsp, r8, r9, r10, r11: rflags, r12, r13, r14, r15, rip, rflags,
    })
}

/// The first thing that such a thread does.
extern "C" fn goes_on() -> ! {
    // As any thread that starts: the one before it has entered the kernel, and this one leaves it. A program that only computes would
    // keep the others out.
    crate::arch::x86_64::smp::kernel_lock::kernel_lock_leave();
    // SAFETY: on its own stack, with interrupts off, as the end of a system call. Its registers are those of `prepare_stack`.
    unsafe { landing::go_back_to_program(landing::current_call()) }
}

