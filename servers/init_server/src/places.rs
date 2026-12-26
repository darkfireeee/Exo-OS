//! The directories that do not belong to `root`: made and given away before the first service starts, on a new disk as
//! on one of an older version. A service only writes in its own.

use super::syscall;

/// The user of the desktop and of the shell.
pub const FIRST_USER: u32 = 1000;
const NETWORK: u32 = 20;
const SHIELD: u32 = 40;

struct Place {
    path: &'static [u8],
    owner: u32,
    mode: u32,
}

const PLACES: [Place; 11] = [
    Place { path: b"/run\0", owner: 0, mode: 0o755 },
    Place { path: b"/run/network\0", owner: NETWORK, mode: 0o755 },
    Place { path: b"/run/user\0", owner: FIRST_USER, mode: 0o700 },
    Place { path: b"/var\0", owner: 0, mode: 0o755 },
    Place { path: b"/var/lib\0", owner: 0, mode: 0o755 },
    Place { path: b"/var/lib/network\0", owner: NETWORK, mode: 0o700 },
    // What people have answered to the questions of `exo_shield`.
    Place { path: b"/var/lib/shield\0", owner: SHIELD, mode: 0o700 },
    Place { path: b"/tmp\0", owner: 0, mode: 0o1777 },
    Place { path: b"/root\0", owner: 0, mode: 0o700 },
    Place { path: b"/home\0", owner: 0, mode: 0o755 },
    Place { path: b"/home/user\0", owner: FIRST_USER, mode: 0o700 },
];

/// The name servers, that the network server writes: a program finds them where it has always looked.
const RESOLVER: (&[u8], &[u8]) = (b"/run/network/resolv.conf\0", b"/etc/resolv.conf\0");

const DEEPEST: usize = 12;
const LONGEST: usize = 512;

fn call(nr: u64, a: u64, b: u64, c: u64) -> i64 {
    // SAFETY: the callers give paths that end with 0, and buffers with their size.
    unsafe { syscall::syscall3(nr, a, b, c) }
}

/// Type and rights, and owner, of a file. A link is looked at itself.
fn about(path: &[u8]) -> Option<(u32, u32)> {
    // Words of `struct stat`, and more than it has.
    let mut stat = [0u64; 32];
    if call(syscall::SYS_LSTAT, path.as_ptr() as u64, stat.as_mut_ptr() as u64, 0) != 0 {
        return None;
    }
    // `st_mode`, then `st_uid`.
    Some((stat[3] as u32, (stat[3] >> 32) as u32))
}

/// Gives `path` (that ends with 0) to `owner`, and all that is below.
fn give(path: &mut [u8; LONGEST], length: usize, owner: u32, depth: usize) {
    const DIRECTORY: u8 = 4;
    const O_DIRECTORY: u64 = 0x1_0000;
    call(syscall::SYS_LCHOWN, path.as_ptr() as u64, owner.into(), owner.into());
    let list = call(syscall::SYS_OPEN, path.as_ptr() as u64, O_DIRECTORY, 0);
    if list < 0 {
        return;
    }
    let mut entries = [0u8; 1024];
    loop {
        let size = call(syscall::SYS_GETDENTS64, list as u64, entries.as_mut_ptr() as u64, entries.len() as u64);
        let Some(mut rest) = usize::try_from(size).ok().and_then(|size| entries.get(..size)).filter(|rest| !rest.is_empty()) else {
            break;
        };
        // Number, place of the next one, size of this one, kind, and name.
        while let Some(size) = rest.get(16..18).map(|size| usize::from(u16::from_ne_bytes([size[0], size[1]]))) {
            let Some(entry) = rest.get(..size).filter(|entry| entry.len() > 19) else { break };
            rest = &rest[size..];
            let name = entry[19..].split(|&byte| byte == 0).next().unwrap_or_default();
            let end = length + 1 + name.len();
            if matches!(name, b"" | b"." | b"..") || end + 1 > LONGEST {
                continue;
            }
            path[length] = b'/';
            path[length + 1..end].copy_from_slice(name);
            path[end] = 0;
            if entry[18] == DIRECTORY && depth < DEEPEST {
                give(path, end, owner, depth + 1);
            } else {
                call(syscall::SYS_LCHOWN, path.as_ptr() as u64, owner.into(), owner.into());
            }
        }
        path[length] = 0;
    }
    call(syscall::SYS_CLOSE, list as u64, 0, 0);
}

/// Gives the kernel the random numbers that were kept at the last start, and keeps new ones for the next: a machine whose
/// processor has no generator does not start with the same numbers each time.
fn renew_random_seed() {
    const FILE: &[u8] = b"/var/lib/random-seed\0";
    const O_CREAT: u64 = 0o100;
    const O_NOFOLLOW: u64 = 0o400_000;
    let mut kept = [0u8; 64];
    let mut next = [0u8; 64];
    let file = call(syscall::SYS_OPEN, FILE.as_ptr() as u64, 2 | O_CREAT | O_NOFOLLOW, 0o600);
    if file < 0 {
        super::log::line(b"init_server: no random seed can be kept");
        return;
    }
    let size = call(syscall::SYS_READ, file as u64, kept.as_mut_ptr() as u64, kept.len() as u64);
    let kernel = call(syscall::SYS_OPEN, b"/dev/urandom\0".as_ptr() as u64, 1, 0);
    if let Some(kept) = usize::try_from(size).ok().and_then(|size| kept.get(..size)).filter(|_| kernel >= 0) {
        call(syscall::SYS_WRITE, kernel as u64, kept.as_ptr() as u64, kept.len() as u64);
    }
    call(syscall::SYS_CLOSE, kernel as u64, 0, 0);
    // The new one comes from the generator once the old one is in it.
    if call(syscall::SYS_GETRANDOM, next.as_mut_ptr() as u64, next.len() as u64, 0) == next.len() as i64 {
        call(syscall::SYS_LSEEK, file as u64, 0, 0);
        call(syscall::SYS_WRITE, file as u64, next.as_ptr() as u64, next.len() as u64);
    }
    call(syscall::SYS_CLOSE, file as u64, 0, 0);
}

/// Called once, before the services.
pub fn prepare() {
    for place in &PLACES {
        let at = place.path.as_ptr() as u64;
        call(syscall::SYS_MKDIR, at, place.mode.into(), 0);
        let Some((mode, owner)) = about(place.path) else {
            super::log::line(b"init_server: a directory of the system is missing");
            continue;
        };
        if owner != place.owner {
            let mut path = [0u8; LONGEST];
            path[..place.path.len()].copy_from_slice(place.path);
            give(&mut path, place.path.len() - 1, place.owner, 0);
        }
        if mode & 0o7777 != place.mode {
            call(syscall::SYS_CHMOD, at, place.mode.into(), 0);
        }
    }
    renew_random_seed();
    const LINK: u32 = 0o120_000;
    const KIND: u32 = 0o170_000;
    let (real, known) = RESOLVER;
    if about(known).is_none_or(|(mode, _)| mode & KIND != LINK) {
        call(syscall::SYS_UNLINK, known.as_ptr() as u64, 0, 0);
        call(syscall::SYS_SYMLINK, real.as_ptr() as u64, known.as_ptr() as u64, 0);
    }
}
