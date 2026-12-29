//! The programs of a kernel that gives its place, as the next one needs them.
//!
//! Their memory stays where it is, tables included. The rest is told in plain words (`record.rs`). Only ordinary programs are kept:
//! `init` starts the servers again. One that depends on something that goes with this kernel is not kept either (a connection to the
//! network, memory shared with a server), and the journal says why: it would wait for ever, or find something wrong. The others
//! see that it has ended, as if it had been killed: its parent, and those at the other end of its pipes.

use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::letter::Writer;
use super::record::{pack, put_end, shows, words_of, Area, Channel, Ended, Ends, File, Handler, Object, Process, Program, Registers, Thread, ThreadAsAWhole};
use super::{start, stopped};
use crate::arch::x86_64::exceptions::landing::Landing;
use crate::arch::x86_64::exceptions::ExceptionFrame;
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::arch::x86_64::terminal::debug_write;
use crate::exophoenix::calls::{how_it_goes_on, GoesOn};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::memory::core::{phys_to_virt, AllocFlags, VirtAddr, PAGE_SIZE};
use crate::memory::physical::allocator::buddy::{alloc_page, free_page};
use crate::memory::virt::address_space::UserAddressSpace;
use crate::memory::virt::vma::{SharedPages, VmaBacking, VmaDescriptor, VmaFlags};
use crate::process::core::pcb::{limits, process_flags, ProcessControlBlock, ProcessState};
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::core::tcb::ProcessThread;
use crate::process::signal::default::{SigActionKind, Signal};
use crate::scheduler::core::task::{TaskState, ThreadControlBlock};
use crate::security::ipc_policy::{service_class_of, ServiceClass};
use crate::security::zero_trust;
use crate::fs::exofs::core::BlobId;
use crate::syscall::fs_bridge::{byte_queue, is_tty_handle_u64, unix_socket, KernelFdKind};

/// Why a program is not kept. `None`: there is nothing to say of it.
type Reason = Option<&'static str>;

/// The flags of a process that are still true for the next kernel.
const FLAGS_THAT_STAY: u32 =
    process_flags::EXEC_DONE | process_flags::SESSION_LEADER | process_flags::HAS_MADE_CHILDREN | process_flags::NO_DUMP | process_flags::NO_NEW_PRIVS;

/// The program that is being described, 0 for none.
static UNDER_WAY: AtomicU32 = AtomicU32::new(0);
/// Those whose description was cut: what the kernel has of them is damaged.
static DAMAGED: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

/// For a step that was cut: whether it is to be made again, without the program that it was about.
pub(super) fn is_to_be_made_again() -> bool {
    let pid = UNDER_WAY.swap(0, Ordering::Relaxed);
    pid != 0 && DAMAGED.iter().any(|place| place.compare_exchange(0, pid, Ordering::Relaxed, Ordering::Relaxed).is_ok())
}

/// A program, and what it has with others.
#[derive(Default)]
struct Described {
    program: Program,
    objects: Vec<Arc<SharedPages>>,
    channels: Vec<BlobId>,
}

/// What several programs may have, and that the letter has already.
#[derive(Default)]
struct Told {
    /// Memories, by their top tables: a second program that has the same one is not kept.
    memories: BTreeSet<u64>,
    objects: BTreeSet<u64>,
    channels: BTreeSet<BlobId>,
}

/// The number of an object: where this kernel has it. Nobody will look there.
fn number_of(object: &Arc<SharedPages>) -> u64 {
    Arc::as_ptr(object) as u64
}

impl Told {
    /// Writes a program, after what it has with others. If it fails, nothing of it is told.
    fn put(&mut self, text: &mut Writer, described: &Described) -> Result<(), Reason> {
        let root = described.program.process.root;
        if self.memories.contains(&root) {
            return Err(Some("il partage toute sa mémoire avec un autre"));
        }
        let mark = text.mark();
        if self.put_all(text, described).is_none() {
            text.back_to(mark);
            return Err(Some("plus de mémoire"));
        }
        self.memories.insert(root);
        self.objects.extend(described.objects.iter().map(number_of));
        self.channels.extend(&described.channels);
        Ok(())
    }

    fn put_all(&self, text: &mut Writer, Described { program, objects, channels }: &Described) -> Option<()> {
        for object in objects.iter().filter(|object| !self.objects.contains(&number_of(object))) {
            super::goes_on();
            let mut pages = Vec::new();
            object.each(&mut |index, frame| pages.push([index, frame.phys_addr().as_u64()]));
            Object { number: number_of(object), pages }.put(text)?;
        }
        for blob in channels.iter().filter(|blob| !self.channels.contains(blob)) {
            super::goes_on();
            channel_of(blob, program.process.users[2])?.put(text)?;
        }
        program.put(text)
    }
}

/// `user`: who has it.
fn channel_of(blob: &BlobId, user: u64) -> Option<Channel> {
    let (peer, room, bytes) = byte_queue::to_be_kept(blob)?;
    let socket = unix_socket::kept::to_be_kept(blob).unwrap_or_default();
    Some(Channel { ends: Ends { blob: words_of(blob), peer: words_of(&peer), room: room as u64, user }, bytes: pack(&bytes), socket })
}

/// Writes all the programs that can go on. `None` if there are none, or no memory to say it.
///
/// # Safety
/// The other processors are stopped for good, and nothing that this one has interrupted will run again.
#[inline(never)]
pub(super) unsafe fn write() -> Option<u64> {
    let mut text = Writer::new()?;
    let (mut kept, mut already_told) = (0u32, Told::default());
    PROCESS_REGISTRY.for_each(|pcb| {
        super::goes_on();
        if !is_ordinary(pcb) {
            return;
        }
        let result = if DAMAGED.iter().any(|place| place.load(Ordering::Relaxed) == pcb.pid.0) {
            Err(Some("ce que le noyau savait de lui est abîmé"))
        } else {
            UNDER_WAY.store(pcb.pid.0, Ordering::Relaxed);
            // SAFETY: caller's contract.
            unsafe { describe(pcb) }.and_then(|described| already_told.put(&mut text, &described))
        };
        UNDER_WAY.store(0, Ordering::Relaxed);
        let Err(why) = result else {
            kept += 1;
            return;
        };
        if let Some(why) = why {
            say_that_it_is_lost(pcb, why);
        }
        let mark = text.mark();
        if end_of(pcb).put(&mut text).is_none() {
            // Its parent will only find that it has no such child.
            text.back_to(mark);
        }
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

fn is_ordinary(pcb: &ProcessControlBlock) -> bool {
    pcb.pid.0 > 1 && service_class_of(pcb.pid) == ServiceClass::Unknown
}

/// What its parent will know of a program that does not go on. Only numbers: the rest may be what is damaged.
fn end_of(pcb: &ProcessControlBlock) -> Ended {
    let has_ended = pcb.is_exiting() || pcb.state() == ProcessState::Zombie;
    let code = if has_ended { pcb.exit_code.load(Ordering::Acquire) } else { 0x8000_0000 | u32::from(Signal::SIGKILL.number()) };
    Ended {
        pid: pcb.pid.0.into(),
        ppid: pcb.ppid().0.into(),
        sid: pcb.session_id().into(),
        pgid: pcb.pgroup_id().into(),
        code: code.into(),
        user: pcb.euid_atomic.load(Ordering::Acquire).into(),
        time_ns: pcb.past_ns.load(Ordering::Acquire),
        children_ns: pcb.children_ns.load(Ordering::Acquire),
        is_told: (pcb.state() == ProcessState::Zombie).into(),
    }
}

/// Whether this program was given the memory of its parent, as `posix_spawn` does until the new program starts. The parent keeps it.
fn has_that_of_its_parent(pcb: &ProcessControlBlock) -> bool {
    PROCESS_REGISTRY.find_by_pid(pcb.ppid()).is_some_and(|parent| parent.address_space_ptr() == pcb.address_space_ptr())
}

/// # Safety
/// As for [`write`].
unsafe fn describe(pcb: &ProcessControlBlock) -> Result<Described, Reason> {
    let is_alive = matches!(pcb.state(), ProcessState::Running | ProcessState::Stopped) && !pcb.is_exiting();
    // SAFETY: the memory of a process that is alive.
    let memory = unsafe { pcb.address_space_ptr().cast::<UserAddressSpace>().as_ref() }.filter(|_| is_alive).ok_or(None)?;
    if memory.is_half_changed() {
        return Err(Some("sa mémoire était en train de changer"));
    }
    if let Some((start, end, _)) = memory.is_leaving() {
        // SAFETY: caller's contract. `munmap` was taking them away: they are those of nobody for the next kernel.
        unsafe { memory.forget_pages(start, end) };
    }
    if memory.has_several_owners() && has_that_of_its_parent(pcb) {
        return Err(Some("il a encore la mémoire de son parent"));
    }
    if zero_trust::to_be_kept(pcb.pid.0).is_none() {
        return Err(Some("ExoShield le surveille"));
    }
    let mut described = Described { program: Program { process: process_of(pcb, memory), ..Program::default() }, ..Described::default() };
    let program = &mut described.program;
    let out_of_memory = Some("plus de mémoire");
    program.groups = pcb.creds.lock().groups.list().iter().map(|&group| u64::from(group)).collect();
    program.limits = (0..limits::COUNT as u32).filter_map(|resource| pcb.limits.get(resource)).flat_map(|limit| [limit.soft, limit.hard]).collect();
    program.handlers = handlers_of(pcb);
    program.folder = pack(pcb.working_directory.lock().as_deref().map_or(&b""[..], |folder| &folder[..]));
    // SAFETY: caller's contract.
    program.areas = unsafe { areas_of(memory, &mut described.objects) }?;
    program.files = files_of(pcb, &mut described.channels)?;
    program.alarms = crate::process::alarms::to_be_kept(pcb.pid.0);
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
        if !leads_to_its_code(&told.thread.registers, memory) {
            return Err(Some("ses registres sont abîmés"));
        }
        program.threads.push(told);
    }
    Ok(described)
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
        is_stopped: (pcb.state() == ProcessState::Stopped).into(),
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

/// The areas. What they show with others goes to `objects`.
///
/// # Safety
/// As for [`write`].
unsafe fn areas_of(memory: &UserAddressSpace, objects: &mut Vec<Arc<SharedPages>>) -> Result<Vec<Area>, Reason> {
    let mut areas = Vec::new();
    let mut result = Ok(());
    memory.each_area(&mut |area| {
        if result.is_err() {
            return;
        }
        let place = Area {
            start: area.start.as_u64(),
            end: area.end.as_u64(),
            flags: area.flags.bits().into(),
            page_flags: area.page_flags.bits(),
            ..Area::default()
        };
        // SAFETY: caller's contract.
        result = unsafe { if area.is_shared() { share(memory, area, place, objects) } else { bring_pages(memory, area).map(|()| place) } }.map(|area| areas.push(area));
    });
    result.map(|()| areas)
}

/// What an area shows with others. Its pages leave the tables of the program: they are those of the object, or of the file, that has
/// them all already.
///
/// # Safety
/// As for [`write`].
unsafe fn share(memory: &UserAddressSpace, area: &VmaDescriptor, place: Area, objects: &mut Vec<Arc<SharedPages>>) -> Result<Area, Reason> {
    const BY_SERVERS: u32 = VmaFlags::BY_MEMORY_SERVER.bits() | VmaFlags::BY_DISPLAY_SERVER.bits();
    if area.backing != VmaBacking::Shared || area.flags.bits() & BY_SERVERS != 0 {
        return Err(Some("il partage de la mémoire avec un serveur"));
    }
    let shown = if let Some(pages) = &area.pages {
        if !objects.iter().any(|known| Arc::ptr_eq(known, pages)) {
            objects.push(pages.clone());
        }
        Area { shows: shows::OBJECT, from: area.file_offset, what: [number_of(pages), 0, 0, 0], ..place }
    } else {
        let (blob, is_written) = area.file.as_ref().and_then(|file| file.shared_content()).ok_or(Some("il partage de la mémoire"))?;
        let blob = BlobId(blob);
        if let Some(why) = what_goes_with_the_kernel(&blob) {
            return Err(Some(why));
        }
        if is_written && !super::is_done(super::MAPPED) {
            return Err(Some("ce qu'il a écrit dans un fichier en mémoire est perdu"));
        }
        let shows = if is_written { shows::FILE_TO_WRITE } else { shows::FILE };
        Area { shows, from: area.file_offset, what: words_of(&blob), ..place }
    };
    // SAFETY: caller's contract.
    unsafe { memory.forget_pages(area.start, area.end) };
    Ok(shown)
}

/// Brings each page that would come from a file later: the file is only known by this kernel.
///
/// # Safety
/// As for [`write`].
unsafe fn bring_pages(memory: &UserAddressSpace, area: &VmaDescriptor) -> Result<(), Reason> {
    /// A program that maps more than that of files waits for the next version of this.
    const MOST: u64 = 64 << 20;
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

/// Its open files. Those of them that lead to other programs go to `channels` as well.
fn files_of(pcb: &ProcessControlBlock, channels: &mut Vec<BlobId>) -> Result<Vec<File>, Reason> {
    let mut files = Vec::new();
    let mut result = Ok(());
    pcb.files.lock().each(&mut |number, handle, number_flags| {
        let mut file = File { number: number as u64, number_flags: number_flags.into(), ..File::default() };
        if !is_tty_handle_u64(handle) {
            let Some(entry) = u32::try_from(handle).ok().and_then(|handle| OBJECT_TABLE.look_at(handle)) else {
                result = Err(Some("un de ses fichiers ouverts n'existe plus"));
                return;
            };
            if let Some(why) = what_goes_with_the_kernel(&entry.blob_id) {
                result = Err(Some(why));
                return;
            }
            if matches!(KernelFdKind::classify(entry.blob_id), KernelFdKind::Pipe(_) | KernelFdKind::UnixSocket(_)) && !channels.contains(&entry.blob_id) {
                channels.push(entry.blob_id);
            }
            file = File {
                open: entry.description + 1,
                flags: entry.flags.into(),
                cursor: entry.cursor,
                is_folder: entry.is_folder.into(),
                blob: words_of(&entry.blob_id),
                ..file
            };
        }
        files.push(file);
    });
    result.map(|()| files)
}

/// Why this open file means nothing for another kernel. `None`: it does.
fn what_goes_with_the_kernel(blob: &BlobId) -> Reason {
    match KernelFdKind::classify(*blob) {
        KernelFdKind::ExoFsObject(_) | KernelFdKind::Device(_) | KernelFdKind::Pipe(_) => None,
        KernelFdKind::UnixSocket(_) => unix_socket::kept::what_holds_it_back(blob),
        KernelFdKind::NetSocket(_) => Some("il a une connexion au réseau"),
        KernelFdKind::MemFd(_) => Some("il a un fichier qui n'est qu'en mémoire"),
        KernelFdKind::Removable(_) => Some("il a un fichier d'une clé USB"),
        KernelFdKind::EventFd(_) | KernelFdKind::Epoll(_) | KernelFdKind::Event(_) => Some("il attend des événements"),
    }
}

/// # Safety
/// As for [`write`].
unsafe fn thread_of(thread: &mut ProcessThread, pcb: &ProcessControlBlock) -> Result<ThreadAsAWhole, Reason> {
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
        new_file: words_of(&thread.new_file.lock()),
        registers,
    };
    Ok(ThreadAsAWhole { thread: told, floating, signals: thread.sig_queue.to_be_kept() })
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
        return unsafe { start::before_its_start(&*task) }.ok_or(Some("il n'avait pas encore commencé"));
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
