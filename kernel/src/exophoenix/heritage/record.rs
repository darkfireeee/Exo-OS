//! All that makes a program, in plain words: neither an address of the kernel that has written it, nor the shape of its tables.

use alloc::vec::Vec;

use super::letter::{Reader, Writer};

/// A record that is only made of words.
///
/// # Safety
/// `repr(C)`, and all of its fields are `u64`, or arrays of them: any words are one.
pub(super) unsafe trait Words: Copy {
    fn put(&self, text: &mut Writer) -> Option<()> {
        // SAFETY: contract of the trait.
        let words = unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast::<u64>(), size_of::<Self>() / 8) };
        words.iter().try_for_each(|&word| text.put(word))
    }

    fn read(text: &mut Reader) -> Option<Self> {
        let mut record = core::mem::MaybeUninit::<Self>::uninit();
        for i in 0..size_of::<Self>() / 8 {
            // SAFETY: inside of the record, that is made of words.
            unsafe { record.as_mut_ptr().cast::<u64>().add(i).write(text.next()?) };
        }
        // SAFETY: each of its words was written, and any words are one.
        Some(unsafe { record.assume_init() })
    }
}

/// What there is once in each program.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Process {
    pub pid: u64,
    pub ppid: u64,
    pub sid: u64,
    pub pgid: u64,
    /// `process_flags` that stay.
    pub flags: u64,
    pub umask: u64,
    pub pdeathsig: u64,
    /// `brk`: where it starts, and where it is, for the process and for its memory.
    pub heap: [u64; 4],
    pub signal_page: u64,
    pub past_ns: u64,
    pub children_ns: u64,
    pub name: [u64; 2],
    pub image: [u64; 4],
    /// uid, gid, euid, egid, suid, sgid.
    pub users: [u64; 6],
    /// What the program has promised, and what it was forbidden.
    pub restrictions: [u64; 2],
    /// It only has the files that it was given: [`Program::given`].
    pub is_limited: u64,
    /// The top table of its memory. What programs have in it stays where it is.
    pub root: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Thread {
    pub tid: u64,
    pub policy: u64,
    pub priority: u64,
    pub processors: u64,
    pub signal_mask: u64,
    pub clear_child_tid: u64,
    pub fs_base: u64,
    pub gs_base: u64,
    /// `ThreadAddress`.
    pub addresses: [u64; 6],
    pub name: [u64; 2],
    pub registers: Registers,
}

/// Those that a program sees.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Registers {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub rsp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Area {
    pub start: u64,
    pub end: u64,
    pub flags: u64,
    pub page_flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct File {
    pub number: u64,
    pub number_flags: u64,
    /// The same for all those that share a place in the file (`dup`, `fork`), 0 for the terminal.
    pub open: u64,
    pub flags: u64,
    pub cursor: u64,
    pub is_folder: u64,
    pub blob: [u64; 4],
}

/// What to do for a signal.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Handler {
    pub signal: u64,
    pub kind: u64,
    pub handler: u64,
    pub flags: u64,
    pub mask: u64,
    pub restorer: u64,
}

// SAFETY: as the trait wants them.
unsafe impl Words for Process {}
// SAFETY: as above.
unsafe impl Words for Thread {}
// SAFETY: as above.
unsafe impl Words for Area {}
// SAFETY: as above.
unsafe impl Words for File {}
// SAFETY: as above.
unsafe impl Words for Handler {}
// SAFETY: as above.
unsafe impl Words for u64 {}

/// A program as a whole.
#[derive(Default)]
pub(super) struct Program {
    pub process: Process,
    pub groups: Vec<u64>,
    /// Soft and hard, one after the other.
    pub limits: Vec<u64>,
    pub handlers: Vec<Handler>,
    /// Its folder: how many bytes, then the bytes, eight at a time.
    pub folder: Vec<u64>,
    /// The first one is the main one. With its floating point registers, as the processor stores them.
    pub threads: Vec<(Thread, Vec<u64>)>,
    pub areas: Vec<Area>,
    pub files: Vec<File>,
    /// `capability::files::to_be_kept`.
    pub given: Vec<u64>,
}

const PROGRAM: u64 = 0x5052_4F47;
const END: u64 = 0x454E_4450;
/// More than that is no list of this kernel.
const MOST: u64 = 1 << 20;

fn put_list<T: Words>(text: &mut Writer, list: &[T]) -> Option<()> {
    text.put(list.len() as u64)?;
    list.iter().try_for_each(|item| item.put(text))
}

fn read_list<T: Words>(text: &mut Reader) -> Option<Vec<T>> {
    let count = text.next().filter(|&count| count <= MOST)?;
    let mut list = Vec::new();
    for _ in 0..count {
        let item = T::read(text)?;
        list.try_reserve(1).ok()?;
        list.push(item);
    }
    Some(list)
}

impl Program {
    pub fn put(&self, text: &mut Writer) -> Option<()> {
        text.put(PROGRAM)?;
        self.process.put(text)?;
        put_list(text, &self.groups)?;
        put_list(text, &self.limits)?;
        put_list(text, &self.handlers)?;
        put_list(text, &self.folder)?;
        text.put(self.threads.len() as u64)?;
        for (thread, floating) in &self.threads {
            thread.put(text)?;
            put_list(text, floating)?;
        }
        put_list(text, &self.areas)?;
        put_list(text, &self.files)?;
        put_list(text, &self.given)
    }

    /// `Some(None)` at the end of the letter, `None` if it cannot be believed.
    pub fn read(text: &mut Reader) -> Option<Option<Self>> {
        match text.next()? {
            PROGRAM => {}
            END => return Some(None),
            _ => return None,
        }
        let process = Process::read(text)?;
        let (groups, limits, handlers, folder) = (read_list(text)?, read_list(text)?, read_list(text)?, read_list(text)?);
        let mut threads = Vec::new();
        for _ in 0..text.next().filter(|&count| count <= MOST)? {
            let thread = (Thread::read(text)?, read_list(text)?);
            threads.try_reserve(1).ok()?;
            threads.push(thread);
        }
        let (areas, files, given) = (read_list(text)?, read_list(text)?, read_list(text)?);
        Some(Some(Self { process, groups, limits, handlers, folder, threads, areas, files, given }))
    }
}

pub(super) fn put_end(text: &mut Writer) -> Option<()> {
    text.put(END)
}

/// Only the top tables of the programs, for a kernel that has no memory to give yet. `false` if the letter cannot be believed.
pub(super) fn each_root(first: u64, may_be: &dyn Fn(u64) -> bool, see: &mut dyn FnMut(u64) -> bool) -> bool {
    fn skip(text: &mut Reader, words: usize) -> Option<()> {
        (0..words).try_for_each(|_| text.next().map(drop))
    }
    fn skip_list(text: &mut Reader, words: usize) -> Option<()> {
        let count = text.next().filter(|&count| count <= MOST)?;
        skip(text, count as usize * words)
    }
    const fn words<T>() -> usize {
        size_of::<T>() / 8
    }
    let Some(mut text) = Reader::new(first, may_be) else { return false };
    let mut read = || loop {
        match text.next()? {
            PROGRAM => {}
            END => return Some(true),
            _ => return None,
        }
        let process = Process::read(&mut text)?;
        for size in [1, 1, words::<Handler>(), 1] {
            skip_list(&mut text, size)?;
        }
        for _ in 0..text.next().filter(|&count| count <= MOST)? {
            skip(&mut text, words::<Thread>())?;
            skip_list(&mut text, 1)?;
        }
        skip_list(&mut text, words::<Area>())?;
        skip_list(&mut text, words::<File>())?;
        skip_list(&mut text, 1)?;
        if !see(process.root) {
            return Some(false);
        }
    };
    read() == Some(true)
}

/// Bytes in words, with how many there are.
pub fn pack(bytes: &[u8]) -> Vec<u64> {
    let mut out = Vec::with_capacity(1 + bytes.len().div_ceil(8));
    out.push(bytes.len() as u64);
    out.extend(bytes.chunks(8).map(|part| {
        let mut word = [0; 8];
        word[..part.len()].copy_from_slice(part);
        u64::from_le_bytes(word)
    }));
    out
}

pub fn unpack(words: &[u64]) -> Option<Vec<u8>> {
    let (&size, words) = words.split_first()?;
    let mut bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    bytes.truncate(usize::try_from(size).ok().filter(|&size| size <= bytes.len())?);
    Some(bytes)
}
