//! The programs of a kernel that gives its place, as the next one needs them.
//!
//! Their memory stays where it is, tables included. The rest is told in plain words (`record.rs`). Only ordinary programs are kept:
//! `init` starts the servers again. One that depends on something that goes with this kernel is not kept either (a pipe, a
//! connection, memory shared with a server), and the journal says why: it would wait for ever, or find something wrong.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::letter::Writer;
use super::record::{pack, put_end, Area, File, Handler, Process, Program, Registers, Thread};
use super::{again, stopped};
use crate::arch::x86_64::exceptions::landing::Landing;
use crate::arch::x86_64::exceptions::ExceptionFrame;
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::arch::x86_64::terminal::debug_write;
use crate::exophoenix::recovery::{how_it_goes_on, GoesOn};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::memory::core::{phys_to_virt, AllocFlags, VirtAddr, PAGE_SIZE};
use crate::memory::physical::allocator::buddy::{alloc_page, free_page};
use crate::memory::virt::address_space::UserAddressSpace;
use crate::memory::virt::vma::{VmaBacking, VmaDescriptor, VmaFlags};
use crate::process::core::pcb::{limits, process_flags, ProcessControlBlock, ProcessState};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::core::tcb::ProcessThread;
use crate::process::signal::default::SigActionKind;
use crate::scheduler::core::task::{TaskState, ThreadControlBlock};
use crate::security::ipc_policy::{service_class_of, ServiceClass};
use crate::security::zero_trust;
use crate::fs::exofs::core::BlobId;
use crate::syscall::fs_bridge::{is_tty_handle_u64, KernelFdKind};

/// Why a program is not kept. `None`: there is nothing to say of it.
type Reason = Option<&'static str>;

/// The flags of a process that are still true for the next kernel.
const FLAGS_THAT_STAY: u32 = process_flags::EXEC_DONE | process_flags::SESSION_LEADER | process_flags::NO_DUMP | process_flags::NO_NEW_PRIVS;

/// The program that is being described, 0 for none.
static UNDER_WAY: AtomicU32 = AtomicU32::new(0);
/// Those whose description was cut: what the kernel has of them is damaged.
static DAMAGED: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

/// For a step that was cut: whether it is to be made again, without the program that it was about.
pub(super) fn is_to_be_made_again() -> bool {
    let pid = UNDER_WAY.swap(0, Ordering::Relaxed);
    pid != 0 && DAMAGED.iter().any(|place| place.compare_exchange(0, pid, Ordering::Relaxed, Ordering::Relaxed).is_ok())
}

/// Writes all the programs that can go on. `None` if there are none, or no memory to say it.
///
/// # Safety
/// The other processors are stopped for good, and nothing that this one has interrupted will run again.
#[inline(never)]
pub(super) unsafe fn write() -> Option<u64> {
    let mut text = Writer::new()?;
    let mut kept = 0u32;
    PROCESS_REGISTRY.for_each(|pcb| {
        super::goes_on();
        if DAMAGED.iter().any(|place| place.load(Ordering::Relaxed) == pcb.pid.0) {
            say_that_it_is_lost(pcb, "ce que le noyau savait de lui est abîmé");
            return;
        }
        UNDER_WAY.store(pcb.pid.0, Ordering::Relaxed);
        // SAFETY: caller's contract.
        let told = unsafe { describe(pcb) }.and_then(|program| {
            let mark = text.mark();
            program.put(&mut text).ok_or_else(|| {
                text.back_to(mark);
                Some("plus de mémoire")
            })
        });
        match told {
            Ok(()) => kept += 1,
            Err(Some(why)) => say_that_it_is_lost(pcb, why),
            Err(None) => {}
        }
        UNDER_WAY.store(0, Ordering::Relaxed);
    });
    if kept == 0 {
        return None;
    }
    put_end(&mut text)?;
    Some(text.finish())
}

fn say_that_it_is_lost(pcb: &ProcessControlBlock, why: &str) {
    debug_write(b"\n[ExoPhoenix] ");
    let name = pcb.name_snapshot();
    debug_write(name.split(|&byte| byte == 0).next().unwrap_or(b"?"));
    debug_write(" n'est pas gardé : ".as_bytes());
    debug_write(why.as_bytes());
    debug_write(b"\n");
}

/// # Safety
/// As for [`write`].
unsafe fn describe(pcb: &ProcessControlBlock) -> Result<Program, Reason> {
    let is_ordinary = pcb.pid.0 > 1 && service_class_of(pcb.pid) == ServiceClass::Unknown;
    let is_alive = matches!(pcb.state(), ProcessState::Running | ProcessState::Stopped) && !pcb.is_exiting();
    // SAFETY: the memory of a process that is alive.
    let memory = unsafe { pcb.address_space_ptr().cast::<UserAddressSpace>().as_ref() }.filter(|_| is_ordinary && is_alive).ok_or(None)?;
    if memory.is_half_changed() {
        return Err(Some("sa mémoire était en train de changer"));
    }
    if memory.has_several_owners() {
        return Err(Some("il partage toute sa mémoire avec un autre"));
    }
    if zero_trust::to_be_kept(pcb.pid.0).is_none() {
        return Err(Some("ExoShield le surveille"));
    }
    if crate::process::alarms::has_some(pcb.pid.0) {
        return Err(Some("il attend une minuterie"));
    }
    let mut program = Program { process: process_of(pcb, memory), ..Program::default() };
    let out_of_memory = Some("plus de mémoire");
    program.groups = pcb.creds.lock().groups.list().iter().map(|&group| u64::from(group)).collect();
    program.limits = (0..limits::COUNT as u32).filter_map(|resource| pcb.limits.get(resource)).flat_map(|limit| [limit.soft, limit.hard]).collect();
    program.handlers = handlers_of(pcb);
    program.folder = pack(pcb.working_directory.lock().as_deref().map_or(&b""[..], |folder| &folder[..]));
    // SAFETY: caller's contract.
    program.areas = unsafe { areas_of(memory) }?;
    program.files = files_of(pcb)?;
    program.given = crate::security::capability::files::to_be_kept(pcb).unwrap_or_default();
    // The main one first: the others may end before it.
    let main = pcb.main_thread_ptr();
    let mut others = Vec::new();
    pcb.for_each_thread_ptr(|thread| {
        if thread != main {
            others.push(thread);
        }
    });
    for thread in core::iter::once(main).chain(others) {
        // SAFETY: the threads of a process stay as long as it does.
        let thread = unsafe { thread.as_mut() }.filter(|thread| !thread.is_leaving()).ok_or(Some("il était en train de finir"))?;
        program.threads.try_reserve(1).map_err(|_| out_of_memory)?;
        // SAFETY: caller's contract.
        let told = unsafe { thread_of(thread, pcb) }?;
        if !leads_to_its_code(&told.0.registers, memory) {
            return Err(Some("ses registres sont abîmés"));
        }
        program.threads.push(told);
    }
    Ok(program)
}

/// The next kernel believes what this one says, that may be damaged: a program only goes on in its own code.
fn leads_to_its_code(registers: &Registers, memory: &UserAddressSpace) -> bool {
    const END: u64 = 1 << 47;
    let area = if registers.rip < END { memory.find_vma(VirtAddr::new(registers.rip)) } else { None };
    // SAFETY: an area of this memory, that nobody changes any more.
    registers.rsp < END && area.is_some_and(|area| unsafe { (*area).flags }.contains(VmaFlags::EXEC))
}

fn process_of(pcb: &ProcessControlBlock, memory: &UserAddressSpace) -> Process {
    let users = pcb.get_creds();
    let half = |bytes: &[u8]| u64::from_le_bytes(core::array::from_fn(|i| bytes[i]));
    let (name, image) = (pcb.name_snapshot(), pcb.image_id());
    Process {
        pid: pcb.pid.0.into(),
        ppid: pcb.ppid().0.into(),
        sid: pcb.session_id().into(),
        pgid: pcb.pgroup_id().into(),
        flags: (pcb.flags.load(Ordering::Acquire) & FLAGS_THAT_STAY).into(),
        umask: pcb.umask().into(),
        pdeathsig: pcb.pdeathsig().into(),
        heap: [
            pcb.brk_start.load(Ordering::Acquire),
            pcb.brk_current.load(Ordering::Acquire),
            memory.heap_start.load(Ordering::Acquire),
            memory.heap_end.load(Ordering::Acquire),
        ],
        signal_page: pcb.signal_tcb_vaddr.load(Ordering::Acquire),
        past_ns: pcb.time_used_ns(),
        children_ns: pcb.children_ns.load(Ordering::Acquire),
        name: [half(&name[..8]), half(&name[8..])],
        image: core::array::from_fn(|i| half(&image[8 * i..])),
        users: [users.uid, users.gid, users.euid, users.egid, users.suid, users.sgid].map(u64::from),
        restrictions: zero_trust::to_be_kept(pcb.pid.0).unwrap_or_default(),
        is_limited: pcb.given_files.lock().is_some().into(),
        root: memory.pml4_phys().as_u64(),
    }
}

fn handlers_of(pcb: &ProcessControlBlock) -> Vec<Handler> {
    let table = pcb.sig_handlers.lock();
    let told = (1..64).map(|signal| (signal, table.get(signal))).filter(|(_, action)| matches!(action.kind, SigActionKind::User | SigActionKind::Ignore));
    told.map(|(signal, action)| Handler {
        signal: signal.into(), kind: action.kind as u64, handler: action.handler, flags: action.flags.into(), mask: action.mask, restorer: action.restorer,
    })
    .collect()
}

/// The areas, once each page that would come from a file later is there: the file is only known by this kernel.
///
/// # Safety
/// As for [`write`].
unsafe fn areas_of(memory: &UserAddressSpace) -> Result<Vec<Area>, Reason> {
    let mut areas = Vec::new();
    let mut result = Ok(());
    memory.each_area(&mut |area| {
        if result.is_ok() {
            // SAFETY: caller's contract.
            result = unsafe { bring_pages(memory, area) }.map(|()| {
                areas.push(Area {
                    start: area.start.as_u64(),
                    end: area.end.as_u64(),
                    flags: area.flags.bits().into(),
                    page_flags: area.page_flags.bits(),
                });
            });
        }
    });
    result.map(|()| areas)
}

/// # Safety
/// As for [`write`].
unsafe fn bring_pages(memory: &UserAddressSpace, area: &VmaDescriptor) -> Result<(), Reason> {
    /// A program that maps more than that of files waits for the next version of this.
    const MOST: u64 = 64 << 20;
    if !matches!(area.backing, VmaBacking::Anonymous | VmaBacking::File) || area.flags.contains(VmaFlags::SHARED) || area.pages.is_some() {
        return Err(Some("il partage de la mémoire"));
    }
    let Some(file) = &area.file else { return Ok(()) };
    if !area.flags.contains(VmaFlags::READ) {
        // Pages that the program has closed are not looked for: one of them may be there already.
        return Err(Some("il a fermé une partie d'un fichier en mémoire"));
    }
    if area.end.as_u64() - area.start.as_u64() > MOST {
        return Err(Some("il a un trop grand fichier en mémoire"));
    }
    for at in (area.start.as_u64()..area.end.as_u64()).step_by(PAGE_SIZE) {
        if memory.has_a_page(VirtAddr::new(at)) {
            continue;
        }
        super::goes_on();
        let frame = alloc_page(AllocFlags::ZEROED).map_err(|_| Some("plus de mémoire"))?;
        // SAFETY: a page that nobody else has, seen through the map of the memory.
        file.fill(area.file_offset + (at - area.start.as_u64()), unsafe { &mut *(phys_to_virt(frame.phys_addr()).as_u64() as *mut [u8; PAGE_SIZE]) });
        // SAFETY: caller's contract: nobody else changes these tables, and no processor will run this program again.
        if unsafe { memory.map_page_unflushed(VirtAddr::new(at), frame, area.page_flags, &crate::fs::elf_loader_impl::registry::ElfWalkAllocator) }.is_err() {
            let _is_back = free_page(frame).is_ok();
            return Err(Some("plus de mémoire"));
        }
    }
    Ok(())
}

fn files_of(pcb: &ProcessControlBlock) -> Result<Vec<File>, Reason> {
    let mut files = Vec::new();
    let mut result = Ok(());
    pcb.files.lock().each(&mut |number, handle, number_flags| {
        let mut file = File { number: number as u64, number_flags: number_flags.into(), ..File::default() };
        if !is_tty_handle_u64(handle) {
            let Some(entry) = u32::try_from(handle).ok().and_then(|handle| OBJECT_TABLE.look_at(handle)) else {
                result = Err(Some("un de ses fichiers ouverts n'existe plus"));
                return;
            };
            if let Some(why) = what_goes_with_the_kernel(entry.blob_id) {
                result = Err(Some(why));
                return;
            }
            file = File {
                open: entry.description + 1,
                flags: entry.flags.into(),
                cursor: entry.cursor,
                is_folder: entry.is_folder.into(),
                blob: core::array::from_fn(|i| u64::from_le_bytes(core::array::from_fn(|j| entry.blob_id.0[8 * i + j]))),
                ..file
            };
        }
        files.push(file);
    });
    result.map(|()| files)
}

/// Why this open file means nothing for another kernel. `None`: it does.
fn what_goes_with_the_kernel(blob: BlobId) -> Reason {
    match KernelFdKind::classify(blob) {
        KernelFdKind::ExoFsObject(_) | KernelFdKind::Device(_) => None,
        KernelFdKind::Pipe(_) => Some("il a un tube"),
        KernelFdKind::UnixSocket(_) => Some("il parle à un autre programme"),
        KernelFdKind::NetSocket(_) => Some("il a une connexion au réseau"),
        KernelFdKind::MemFd(_) => Some("il a un fichier qui n'est qu'en mémoire"),
        KernelFdKind::Removable(_) => Some("il a un fichier d'une clé USB"),
        KernelFdKind::EventFd(_) | KernelFdKind::Epoll(_) | KernelFdKind::Event(_) => Some("il attend des événements"),
    }
}

/// # Safety
/// As for [`write`].
unsafe fn thread_of(thread: &mut ProcessThread, pcb: &ProcessControlBlock) -> Result<(Thread, Vec<u64>), Reason> {
    // SAFETY: caller's contract.
    let registers = unsafe { registers_of(thread, pcb) }?;
    let task = &*thread.sched_tcb;
    let addresses = &thread.addresses;
    let name = *thread.name.lock();
    let half = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| name[at + i]));
    // SAFETY: the area of this thread, that no processor changes any more.
    let floating = unsafe { crate::scheduler::fpu::save_restore::saved_words(task) };
    let told = Thread {
        tid: thread.tid.0.into(),
        policy: task.policy.as_posix().into(),
        priority: task.priority.0.into(),
        processors: task.cpu_affinity.load(Ordering::Acquire),
        signal_mask: task.signal_mask.load(Ordering::Acquire),
        clear_child_tid: thread.clear_child_tid.load(Ordering::Acquire),
        fs_base: task.fs_base,
        gs_base: task.user_gs_base,
        addresses: [
            addresses.entry_point, addresses.initial_rsp, addresses.tls_base, addresses.entry_arg0, addresses.sigaltstack_base, addresses.sigaltstack_size,
        ],
        name: [half(0), half(8)],
        registers,
    };
    Ok((told, floating))
}

/// Where the program goes on, and with what.
///
/// # Safety
/// As for [`write`].
unsafe fn registers_of(thread: &mut ProcessThread, pcb: &ProcessControlBlock) -> Result<Registers, Reason> {
    let task: *const ThreadControlBlock = &*thread.sched_tcb;
    // SAFETY: the record of this thread.
    let (state, landing, turns, cpu) = unsafe { ((*task).state(), (*task).landing, (*task).switch_count, (*task).current_cpu().0) };
    let runs = crate::scheduler::core::switch::runs_on(cpu, task);
    if runs {
        if !stopped::is_known(cpu) {
            return Err(Some("son processeur n'a pas répondu"));
        }
        if let Some(frame) = stopped::in_a_program(cpu) {
            return Ok(of_an_interrupt(&frame));
        }
    } else if turns == 0 {
        // SAFETY: caller's contract.
        return unsafe { again::before_its_start(&*task) }.ok_or(Some("il n'avait pas encore commencé"));
    }
    // SAFETY: those of its own stack, that nothing uses any more.
    if let Some(landing) = unsafe { Landing::in_a_program(Landing::from_address(landing)) } {
        return Ok(of_an_interrupt(&landing.frame));
    }
    let call = (thread.sched_tcb.kstack_top() - size_of::<SyscallFrame>() as u64) as *mut SyscallFrame;
    // SAFETY: the top of its stack.
    if !unsafe { (*call).is_whole() } {
        return Err(Some("il entrait dans le noyau, ou en sortait"));
    }
    // One that sleeps waits for something that has not come.
    let has_waited = !runs && state == TaskState::Sleeping;
    // SAFETY: a thread that is in the kernel, and not for an interrupt, is in a system call: its registers are there.
    let (number, goes_on) = unsafe { ((*call).rax, how_it_goes_on(call, thread, pcb, has_waited)) };
    // SAFETY: as above.
    let mut registers = of_a_call(unsafe { &*call });
    match goes_on {
        GoesOn::MakesItAgain => {
            // `syscall` has two bytes.
            registers.rip -= 2;
            registers.rax = number;
        }
        GoesOn::With(result) => registers.rax = result,
        GoesOn::Never => return Err(Some("il était au milieu d'un appel que rien ne peut finir")),
    }
    Ok(registers)
}

fn of_an_interrupt(frame: &ExceptionFrame) -> Registers {
    let &ExceptionFrame { r15, r14, r13, r12, r11, r10, r9, r8, rbp, rdi, rsi, rdx, rcx, rbx, rax, rip, rflags, rsp, .. } = frame;
    Registers { rax, rbx, rcx, rdx, rsi, rdi, rbp, rsp, r8, r9, r10, r11, r12, r13, r14, r15, rip, rflags }
}

pub(super) fn of_a_call(frame: &SyscallFrame) -> Registers {
    let &SyscallFrame { rax, r9, r8, r10, rdx, rdi, rsi, rsp, r15, r14, r13, r12, rbx, rbp, .. } = frame;
    let (rcx, r11) = frame.user_rcx_r11();
    Registers { rax, rbx, rcx, rdx, rsi, rdi, rbp, rsp, r8, r9, r10, r11, r12, r13, r14, r15, rip: frame.rcx, rflags: frame.r11 }
}
