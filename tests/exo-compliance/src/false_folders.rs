//! VAR-54: files. A file that pretends to be a folder, a call that spoils every save, locks of the dead, a name that a
//! link has taken first: what is protected stays protected, and two programs agree on who has what.

use crate::cores::{call, child, wait, Shared, SIGKILL};
use crate::lives::run_parts;
use crate::raw::*;
use exo_abi::numbers::*;
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

type Answer = Result<(), String>;
const PLACE: &str = "/tmp/var54";
const PERSON: u64 = 1000;
/// The first word of the list of a folder.
const FOLDER: u32 = 0x5049_4458;
const O_EXCL: u64 = 0o200;
const O_APPEND: u64 = 0o2000;

fn path(name: &str) -> CString {
    CString::new(name).unwrap_or_default()
}

fn open(name: &str, flags: u64, mode: u64) -> i64 {
    call(SYS_OPEN, path(name).as_ptr() as u64, flags, mode)
}

fn in_a_child(what: &str, work: impl FnOnce() -> i32) -> Answer {
    match wait(child(work)?) {
        0 => Ok(()),
        status => Err(format!("{what}: status {status:#x}")),
    }
}

fn as_a_person() -> bool {
    call(SYS_SETGID, PERSON, 0, 0) == 0 && call(SYS_SETUID, PERSON, 0, 0) == 0
}

fn clean() -> Answer {
    let _ = fs::remove_dir_all(PLACE);
    fs::create_dir_all(PLACE).map_err(|why| format!("{PLACE}: {why}"))?;
    fs::set_permissions(PLACE, fs::Permissions::from_mode(0o777)).map_err(|why| format!("{PLACE}: {why}"))
}

/// The number of a content, as the kernel makes it from the path: anybody can compute it.
fn number_of(path: &str) -> [u8; 32] {
    let mut answer = [0u8; 104];
    let name = CString::new(path).unwrap_or_default();
    // SAFETY: the kernel writes the number of the content.
    unsafe { syscall6(SYS_EXOFS_PATH_RESOLVE, name.as_ptr() as u64, path.len() as u64, 0, answer.as_mut_ptr() as u64, 0, 0) };
    let mut out = [0u8; 32];
    out.copy_from_slice(&answer[..32]);
    out
}

/// A list of names like those of the folders, with one name that leads to `target`.
fn false_list(target: [u8; 32]) -> Vec<Vec<u8>> {
    // The list of a true folder shows the form: the only entry is replaced.
    let _ = fs::create_dir(format!("{PLACE}/true"));
    let _ = fs::write(format!("{PLACE}/true/door"), b"x");
    let _ = call(SYS_SYNC, 0, 0, 0);
    let mut lists = Vec::new();
    let mut content = vec![0u8; 8192];
    let folder = open(&format!("{PLACE}/true"), O_RDONLY, 0);
    let got = call(SYS_READ, folder as u64, content.as_mut_ptr() as u64, content.len() as u64);
    if got > 0 {
        content.truncate(got as usize);
        lists.push(content);
    }
    let real = number_of(&format!("{PLACE}/true/door"));
    for list in &mut lists {
        if let Some(at) = list.windows(32).position(|window| window == real) {
            list[at..at + 32].copy_from_slice(&target);
        }
    }
    lists
}

/// A file with the content of a folder is still a file. Its names lead nowhere, and take no right from anybody.
fn a_file_that_says_it_is_a_folder() -> Answer {
    let closed = format!("{PLACE}/closed");
    let secret = format!("{closed}/secret");
    fs::create_dir(&closed).map_err(|why| why.to_string())?;
    fs::write(&secret, b"of the system").map_err(|why| why.to_string())?;
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).map_err(|why| why.to_string())?;
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).map_err(|why| why.to_string())?;
    call(SYS_SYNC, 0, 0, 0);
    let number = number_of(&secret);
    let shared = Shared::new()?;
    let answer = in_a_child("a false folder", || {
        // Those that a program can write by hand, and those that it copies from a true one.
        let lists: Vec<_> = exo_list_by_hand(b"door", number).into_iter().chain(false_list(number)).collect();
        if !as_a_person() {
            return 1;
        }
        for (i, list) in lists.iter().enumerate() {
            let fake = format!("{PLACE}/fake{i}");
            if fs::write(&fake, list).is_err() {
                return 2;
            }
            let _ = fs::set_permissions(&fake, fs::Permissions::from_mode(0o755));
            let door = format!("{fake}/door");
            shared.word(0).fetch_add(1, Ordering::Relaxed);
            if fs::metadata(&door).is_ok() || fs::read(&door).is_ok() {
                println!("VAR-54: {door} leads to the secret (list {i})");
                shared.word(1).store(1, Ordering::Relaxed);
            }
            if fs::remove_file(&door).is_ok() {
                println!("VAR-54: {door} was removed (list {i})");
                shared.word(1).store(1, Ordering::Relaxed);
            }
            if fs::write(format!("{fake}/new"), b"x").is_ok() || fs::create_dir(format!("{fake}/folder")).is_ok() || fs::read_dir(&fake).is_ok() {
                println!("VAR-54: {fake} takes names");
                shared.word(1).store(1, Ordering::Relaxed);
            }
        }
        call(SYS_SYNC, 0, 0, 0);
        shared.word(1).load(Ordering::Relaxed) as i32 * 4
    });
    let after = fs::metadata(&secret).map_err(|why| format!("the secret after a false folder: {why}"))?;
    if after.mode() & 0o777 != 0o600 || after.uid() != 0 || fs::read(&secret).ok().as_deref() != Some(b"of the system") {
        return Err(format!("a false folder has changed the secret: mode {:o}, owner {}", after.mode(), after.uid()));
    }
    answer?;
    if shared.word(0).load(Ordering::Relaxed) == 0 { Err("no false list was tried".into()) } else { Ok(()) }
}

/// The list of a folder with one name, as `kernel/src/fs/exofs/path/path_index.rs` writes it.
fn exo_list_by_hand(name: &[u8], target: [u8; 32]) -> Vec<Vec<u8>> {
    let hash = name.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3));
    [0u8, 1]
        .into_iter()
        .map(|kind| {
            let mut list = Vec::new();
            list.extend(FOLDER.to_le_bytes());
            list.extend(1u16.to_le_bytes());
            list.extend(0u16.to_le_bytes());
            list.extend([0u8; 32]);
            list.extend(1u32.to_le_bytes());
            list.extend([0u8; 64]);
            list.extend(8192u32.to_le_bytes());
            list.extend([0u8; 36]);
            list.extend(hash.to_le_bytes());
            list.extend(target);
            list.extend((name.len() as u16).to_le_bytes());
            list.extend([kind, 0]);
            list.extend(name);
            list
        })
        .collect()
}

/// One call that moves the count of the saves to its last number: no save after it.
fn the_last_of_all_saves() -> Answer {
    in_a_child("a program that commits the last epoch", || {
        if !as_a_person() {
            return 1;
        }
        for flags in [1u32, 2, 3, 4, 8, 0xffff] {
            #[repr(C)]
            struct Order {
                flags: u32,
                pad: u32,
                epoch: u64,
                hints: u64,
                more: [u64; 4],
            }
            for epoch in [u64::MAX - 1, u64::MAX, 7] {
                let order = Order { flags, pad: 0, epoch, hints: 0, more: [0; 4] };
                let mut result = [0u64; 16];
                // SAFETY: both are ours.
                unsafe { syscall6(SYS_EXOFS_EPOCH_COMMIT, &raw const order as u64, result.as_mut_ptr() as u64, 0, 0, 0, 0) };
            }
        }
        0
    })?;
    let file = fs::File::create(format!("{PLACE}/after")).map_err(|why| why.to_string())?;
    file.sync_all().map_err(|why| format!("no save any more after the call 518 of a program: {why}"))
}

/// Whoever ends gives its locks back.
fn locks_of_the_dead() -> Answer {
    let lock = format!("{PLACE}/lock");
    fs::write(&lock, vec![0u8; 200]).map_err(|why| why.to_string())?;
    let holder = child(|| {
        let file = open(&lock, O_RDWR, 0) as u64;
        call(SYS_FLOCK, file, LOCK_EX, 0);
        std::thread::sleep(Duration::from_secs(20));
        0
    })?;
    std::thread::sleep(Duration::from_millis(200));
    let file = open(&lock, O_RDWR, 0) as u64;
    if call(SYS_FLOCK, file, LOCK_EX | LOCK_NB, 0) == 0 {
        return Err("two programs have the same lock".into());
    }
    call(SYS_KILL, holder, SIGKILL, 0);
    wait(holder);
    let limit = Instant::now() + Duration::from_secs(3);
    while call(SYS_FLOCK, file, LOCK_EX | LOCK_NB, 0) != 0 {
        if Instant::now() > limit {
            return Err("the lock of a dead program stays".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    call(SYS_CLOSE, file, 0, 0);
    // Bytes: a part given back is only a part, and a lock that is asked again replaces the former one.
    const F_SETLK: u64 = 6;
    #[repr(C)]
    struct Lock {
        kind: i16,
        whence: i16,
        start: i64,
        length: i64,
        pid: i32,
    }
    let ask = |file: u64, kind: i16, start: i64, length: i64| {
        let lock = Lock { kind, whence: 0, start, length, pid: 0 };
        call(SYS_FCNTL, file, F_SETLK, &raw const lock as u64)
    };
    let mine = open(&lock, O_RDWR, 0) as u64;
    ask(mine, 1, 0, 100);
    ask(mine, 2, 50, 1);
    // A lock to read in the place of one to write.
    ask(mine, 1, 150, 10);
    ask(mine, 0, 150, 10);
    let answer = in_a_child("locks of bytes", || {
        let theirs = open(&lock, O_RDWR, 0) as u64;
        let first = ask(theirs, 1, 0, 10) != 0;
        let last = ask(theirs, 1, 60, 10) != 0;
        let middle = ask(theirs, 1, 50, 1) == 0;
        let readers = ask(theirs, 0, 150, 10) == 0;
        i32::from(!first) | i32::from(!last) << 1 | i32::from(!middle) << 2 | i32::from(!readers) << 3
    });
    call(SYS_CLOSE, mine, 0, 0);
    answer
}

/// `O_EXCL`: a new file, or none. A link that somebody has put there first is somebody.
fn a_name_taken_by_a_link() -> Answer {
    let (link, target) = (format!("{PLACE}/lockfile"), format!("{PLACE}/planted"));
    std::os::unix::fs::symlink(&target, &link).map_err(|why| why.to_string())?;
    let got = open(&link, O_RDWR | O_CREAT | O_EXCL, 0o600);
    let native = call(SYS_EXOFS_OPEN_BY_PATH, path(&link).as_ptr() as u64, O_RDWR | O_CREAT | O_EXCL, 0o600);
    if got >= 0 || native >= 0 || fs::metadata(&target).is_ok() {
        return Err(format!("O_EXCL follows a link to a file that is not there: {got}, {native}"));
    }
    // The first one has it, by any call.
    let name = format!("{PLACE}/once");
    let flags = O_RDWR | O_CREAT | O_EXCL;
    let first = open(&name, flags, 0o600);
    let again = [open(&name, flags, 0o600), call(SYS_EXOFS_OPEN_BY_PATH, path(&name).as_ptr() as u64, flags, 0o600), open(&format!("{PLACE}/closed/../once"), flags, 0o600), call(SYS_EXOFS_OPEN_BY_PATH, path(&format!("{PLACE}/closed/../once")).as_ptr() as u64, flags, 0o600)];
    if first < 0 || again.iter().any(|&file| file >= 0) {
        return Err(format!("O_EXCL: {first}, then {again:?}"));
    }
    let mode = fs::metadata(&name).map(|file| file.mode() & 0o777).unwrap_or(0);
    if mode == 0o600 { Ok(()) } else { Err(format!("a file asked with 600 has {mode:o}")) }
}

/// Lines that several programs add to one file: none is lost, none is cut.
fn lines_of_many() -> Answer {
    const WRITERS: u64 = 4;
    const LINES: u64 = 1500;
    let log = format!("{PLACE}/log");
    let writers: Vec<_> = (0..WRITERS)
        .map(|who| {
            child(|| {
                let file = open(&log, O_WRONLY | O_CREAT | O_APPEND, 0o644) as u64;
                for i in 0..LINES {
                    let line = format!("{who} {i:05} {}\n", "x".repeat((i % 40) as usize));
                    if call(SYS_WRITE, file, line.as_ptr() as u64, line.len() as u64) != line.len() as i64 {
                        return 1;
                    }
                }
                0
            })
        })
        .collect::<Result<_, _>>()?;
    if writers.into_iter().map(wait).any(|status| status != 0) {
        return Err("a writer has failed".into());
    }
    let text = fs::read_to_string(&log).map_err(|why| why.to_string())?;
    let mut next = [0u64; WRITERS as usize];
    for line in text.lines() {
        let mut words = line.split(' ');
        let who = words.next().and_then(|word| word.parse::<usize>().ok()).filter(|&who| who < next.len());
        let number = words.next().and_then(|word| word.parse::<u64>().ok());
        match (who, number) {
            (Some(who), Some(number)) if number == next[who] => next[who] += 1,
            _ => return Err(format!("a line is lost or cut: {line:?}, {next:?}")),
        }
    }
    if next == [LINES; WRITERS as usize] { Ok(()) } else { Err(format!("lines that are missing: {next:?} of {LINES}")) }
}

/// What the kernel keeps for everybody: files that are open, memory files, watches, locks, files without a name.
const TABLES: [(&str, usize, fn(&str) -> bool); 6] = [
    ("open files", 40, |_| open("/dev/null", O_RDONLY, 0) >= 0),
    ("memory files", 6, |_| call(SYS_MEMFD_CREATE, c"greedy".as_ptr() as u64, 0, 0) >= 0),
    ("watches", 20, |_| {
        // Its first number is the same in each program: the first call makes it.
        static WATCHER: std::sync::OnceLock<(i64, i64)> = std::sync::OnceLock::new();
        let &(watcher, bell) = WATCHER.get_or_init(|| (call(SYS_EPOLL_CREATE1, 0, 0, 0), call(SYS_EVENTFD2, 0, 0, 0)));
        let event = [1u32, 0, 0];
        let other = call(SYS_DUP, bell as u64, 0, 0);
        // SAFETY: `event` lives through the call.
        other >= 0 && unsafe { syscall6(SYS_EPOLL_CTL, watcher as u64, 1, other as u64, event.as_ptr() as u64, 0, 0) } == 0
    }),
    ("pairs of local sockets", 10, |_| {
        let mut ends = [0i32; 2];
        // SAFETY: the kernel writes two numbers.
        unsafe { syscall4(SYS_SOCKETPAIR, 1, 1, 0, ends.as_mut_ptr() as u64) == 0 }
    }),
    ("locks", 4, |name| {
        const LOCK_EX_NB: u64 = 2 | 4;
        let file = open(name, O_RDWR | O_CREAT, 0o600);
        file >= 0 && call(SYS_FLOCK, file as u64, LOCK_EX_NB, 0) == 0
    }),
    ("files without a name", 18, |name| open(name, O_RDWR | O_CREAT, 0o600) >= 0 && call(SYS_UNLINK, path(name).as_ptr() as u64, 0, 0) == 0),
];

/// One user takes all that it can get of a table, with as many programs as it needs: another user still works.
fn a_greedy_user_leaves_places() -> Answer {
    let [greedy, other] = [1003u64, 1004];
    let become_user = |user: u64| call(SYS_SETGID, user, 0, 0) == 0 && call(SYS_SETUID, user, 0, 0) == 0;
    let mut wrong = Vec::new();
    for (table, programs, take) in TABLES {
        let shared = Shared::new()?;
        let mut children = Vec::new();
        for program in 0..programs {
            let started = child(|| {
                if !become_user(greedy) {
                    return 1;
                }
                let taken = (0..1100).take_while(|i| take(&format!("{PLACE}/g{program}-{i}"))).count();
                shared.word(1).fetch_add(taken as u64, Ordering::AcqRel);
                shared.word(2).fetch_add(1, Ordering::AcqRel);
                while shared.word(3).load(Ordering::Acquire) == 0 {
                    std::thread::sleep(Duration::from_millis(50));
                }
                0
            });
            match started {
                Ok(pid) => children.push(pid),
                // The table that a `fork` needs is full.
                Err(_) => break,
            }
        }
        let limit = Instant::now() + Duration::from_secs(60);
        while shared.word(2).load(Ordering::Acquire) < children.len() as u64 && Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(20));
        }
        let taken = shared.word(1).load(Ordering::Acquire);
        let works = in_a_child("another user", || {
            if !become_user(other) {
                return 1;
            }
            if (0..20).any(|i| !take(&format!("{PLACE}/o{i}"))) {
                return 2;
            }
            if child(|| 0).map(wait) == Ok(0) { 0 } else { 3 }
        });
        shared.word(3).store(1, Ordering::Release);
        children.into_iter().for_each(|pid| { wait(pid); });
        println!("VAR-54: {taken} {table} for one user");
        if let Err(why) = works {
            wrong.push(format!("{table}: one user has {taken}, and {why}"));
        }
    }
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join("; ")) }
}

const PARTS: &[(&str, fn() -> Answer)] = &[
    ("folder", a_file_that_says_it_is_a_folder),
    ("saves", the_last_of_all_saves),
    ("locks", locks_of_the_dead),
    ("link", a_name_taken_by_a_link),
    ("lines", lines_of_many),
    ("places", a_greedy_user_leaves_places),
];

pub fn run() -> Answer {
    clean()?;
    let answer = run_parts(PARTS, "var54-parts");
    let _ = fs::remove_dir_all(PLACE);
    answer
}
