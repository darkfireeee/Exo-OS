//! Answers to the questions of the kernel about the files of the sticks (`exo_wire::files`).

extern crate alloc;

use alloc::vec::Vec;
use core::str;
use exo_fat::{Disk, Entry, Error, Volume};
use exo_syscall_abi::*;

/// Without anything new for this long, everything is written: the stick can be pulled out.
const IDLE_MS: u64 = 1000;

pub struct Mounted<D: Disk> {
    pub number: u64,
    pub volume: Volume<D>,
    /// When something was last changed and not made safe yet.
    changed_at: Option<u64>,
}

pub struct Files<D: Disk> {
    pub volumes: Vec<Mounted<D>>,
}

fn errno(error: Error) -> i64 {
    match error {
        Error::Io | Error::Damaged => EIO,
        Error::Unknown => ENODEV,
        Error::NotFound => ENOENT,
        Error::Exists => EEXIST,
        Error::NotDirectory => ENOTDIR,
        Error::IsDirectory => EISDIR,
        Error::NotEmpty => ENOTEMPTY,
        Error::NoSpace => ENOSPC,
        Error::TooLarge => EFBIG,
        Error::BadName => EINVAL,
        Error::ReadOnly => EROFS,
        Error::NoMemory => ENOMEM,
    }
}

fn about(entry: &Entry) -> FilesReply {
    let flags = if entry.is_directory { FILES_IS_DIRECTORY } else { 0 } | if entry.is_read_only { FILES_IS_READ_ONLY } else { 0 };
    FilesReply { size: entry.size, modified: entry.modified, flags, id: entry.id, ..FilesReply::default() }
}

impl<D: Disk> Default for Files<D> {
    fn default() -> Self {
        Self { volumes: Vec::new() }
    }
}

impl<D: Disk> Files<D> {
    pub fn add(&mut self, number: u64, volume: Volume<D>) {
        self.volumes.push(Mounted { number, volume, changed_at: None });
    }

    /// `window`: [`FILES_WINDOW_SIZE`] bytes. Only the kernel asks: it writes its number in the messages
    /// of programs.
    pub fn answer(&mut self, request: &FilesRequest, window: &mut [u8], now_ms: u64) -> FilesReply {
        let refused = |status| FilesReply { status, ..FilesReply::default() };
        if request.sender_pid != 0 {
            return refused(EACCES);
        }
        let Some(mounted) = self.volumes.iter_mut().find(|mounted| mounted.number == request.volume) else {
            return refused(ENODEV);
        };
        let (paths, data) = window.split_at_mut(FILES_PATH_ROOM);
        let (path, other) = (usize::from(request.path), usize::from(request.other));
        let text = |from: usize, size: usize| paths.get(from..from + size).and_then(|bytes| str::from_utf8(bytes).ok());
        // These formats write names in Unicode: another one cannot be there.
        let (Some(path), Some(other)) = (text(0, path), text(path, other)) else { return refused(ENOENT) };
        let changes = matches!(request.operation, FILES_WRITE | FILES_SET_SIZE | FILES_CREATE | FILES_REMOVE | FILES_RENAME);
        let result = mounted.run(request, path, other, data);
        if changes {
            mounted.changed_at = Some(now_ms);
        }
        result.unwrap_or_else(|error| refused(errno(error)))
    }

    /// To be called now and then.
    pub fn rest(&mut self, now_ms: u64) {
        for mounted in &mut self.volumes {
            if mounted.changed_at.is_some_and(|at| now_ms.saturating_sub(at) >= IDLE_MS) {
                // Nobody asked: whoever writes or saves next gets the error.
                mounted.changed_at = mounted.volume.sync().is_err().then_some(now_ms);
            }
        }
    }
}

impl<D: Disk> Mounted<D> {
    fn run(&mut self, request: &FilesRequest, path: &str, other: &str, data: &mut [u8]) -> Result<FilesReply, Error> {
        let (volume, now, is_directory) = (&mut self.volume, request.now, request.offset == 1);
        let size = (request.size as usize).min(data.len());
        let done = FilesReply::default();
        match request.operation {
            FILES_STAT => volume.stat(path).map(|entry| about(&entry)),
            FILES_READ => volume.read(path, request.offset, &mut data[..size]).map(|got| FilesReply { size: got as u64, ..done }),
            FILES_WRITE => volume.write(path, request.offset, &data[..size], now).map(|()| done),
            FILES_SET_SIZE => volume.set_size(path, request.offset, now).map(|()| done),
            FILES_CREATE => volume.create(path, is_directory, now).map(|()| done),
            FILES_REMOVE => volume.remove(path, is_directory).map(|()| done),
            FILES_RENAME => volume.rename(path, other, now).map(|()| done),
            FILES_LIST => Ok(list(&volume.list(path)?, request.offset, data)),
            FILES_SYNC => {
                volume.sync()?;
                self.changed_at = None;
                Ok(done)
            }
            FILES_SPACE => volume.space().map(|space| FilesReply { size: space.total, modified: space.free as i64, ..done }),
            _ => Err(Error::BadName),
        }
    }
}

/// Writes as many names as there is room for, from the number `first`.
fn list(entries: &[Entry], first: u64, data: &mut [u8]) -> FilesReply {
    let (mut size, mut names) = (0, 0);
    for entry in entries.iter().skip(usize::try_from(first).unwrap_or(usize::MAX)) {
        let name = entry.name.as_bytes();
        let Some(room) = data.get_mut(size..size + 4 + name.len()) else { break };
        room[..2].copy_from_slice(&(about(entry).flags as u16).to_le_bytes());
        room[2..4].copy_from_slice(&(name.len() as u16).to_le_bytes());
        room[4..].copy_from_slice(name);
        (size, names) = (size + room.len(), names + 1);
    }
    FilesReply { size: size as u64, names, ..FilesReply::default() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_fat::Result as FatResult;

    struct Memory(Vec<u8>);

    impl Disk for Memory {
        fn block_size(&self) -> usize {
            512
        }
        fn blocks(&self) -> u64 {
            (self.0.len() / 512) as u64
        }
        fn read(&mut self, block: u64, out: &mut [u8]) -> FatResult<()> {
            let at = block as usize * 512;
            out.copy_from_slice(&self.0[at..at + out.len()]);
            Ok(())
        }
        fn write(&mut self, block: u64, data: &[u8]) -> FatResult<()> {
            let at = block as usize * 512;
            self.0[at..at + data.len()].copy_from_slice(data);
            Ok(())
        }
        fn flush(&mut self) -> FatResult<()> {
            Ok(())
        }
    }

    /// An empty FAT12 volume of 1 MiB.
    fn volume() -> Volume<Memory> {
        let mut disk = alloc::vec![0u8; 1 << 20];
        disk[0] = 0xEB;
        disk[11..13].copy_from_slice(&512u16.to_le_bytes());
        (disk[13], disk[14], disk[16]) = (2, 1, 2);
        disk[17..19].copy_from_slice(&224u16.to_le_bytes());
        disk[19..21].copy_from_slice(&2048u16.to_le_bytes());
        disk[22] = 4;
        disk[510..512].copy_from_slice(&[0x55, 0xAA]);
        disk[512..515].copy_from_slice(&[0xF0, 0xFF, 0xFF]);
        disk[512 * 5..512 * 5 + 3].copy_from_slice(&[0xF0, 0xFF, 0xFF]);
        Volume::mount(Memory(disk)).map_err(|(error, _)| error).unwrap()
    }

    fn ask(files: &mut Files<Memory>, window: &mut [u8], operation: u32, offset: u64, size: u32, path: &str, other: &str) -> FilesReply {
        window[..path.len()].copy_from_slice(path.as_bytes());
        window[path.len()..path.len() + other.len()].copy_from_slice(other.as_bytes());
        let request = FilesRequest { operation, volume: 7, offset, size, path: path.len() as u16, other: other.len() as u16, now: 1_798_113_600, sender_pid: 0 };
        files.answer(&request, window, 0)
    }

    #[test]
    fn the_life_of_a_file() {
        let (mut files, mut window) = (Files::default(), alloc::vec![0u8; FILES_WINDOW_SIZE]);
        files.add(7, volume());
        let w = &mut window[..];
        assert_eq!(ask(&mut files, w, FILES_STAT, 0, 0, "a/b", "").status, ENOENT);
        assert_eq!(ask(&mut files, w, FILES_CREATE, 1, 0, "a", "").status, 0);
        assert_eq!(ask(&mut files, w, FILES_CREATE, 0, 0, "a/b", "").status, 0);
        w[FILES_PATH_ROOM..FILES_PATH_ROOM + 5].copy_from_slice(b"hello");
        assert_eq!(ask(&mut files, w, FILES_WRITE, 3, 5, "a/b", "").status, 0);
        w[FILES_PATH_ROOM..FILES_PATH_ROOM + 8].fill(1);
        let read = ask(&mut files, w, FILES_READ, 0, 100, "a/b", "");
        assert_eq!((read.status, read.size, &w[FILES_PATH_ROOM..FILES_PATH_ROOM + 8]), (0, 8, &b"\0\0\0hello"[..]));
        assert_eq!(ask(&mut files, w, FILES_RENAME, 0, 0, "a/b", "a/a longer name").status, 0);
        let names = ask(&mut files, w, FILES_LIST, 0, 0, "a", "");
        assert_eq!((names.names, names.size), (1, 17));
        assert_eq!(&w[FILES_PATH_ROOM..FILES_PATH_ROOM + 17], b"\0\0\x0d\0a longer name");
        assert_eq!(ask(&mut files, w, FILES_LIST, 1, 0, "a", "").names, 0);
        assert_eq!(ask(&mut files, w, FILES_REMOVE, 1, 0, "a", "").status, ENOTEMPTY);
        assert_eq!(ask(&mut files, w, FILES_REMOVE, 0, 0, "a/a longer name", "").status, 0);
        assert_eq!(ask(&mut files, w, FILES_REMOVE, 1, 0, "a", "").status, 0);
        assert_eq!(files.volumes[0].changed_at, Some(0));
        files.rest(IDLE_MS);
        assert_eq!(files.volumes[0].changed_at, None);
    }

    #[test]
    fn only_the_kernel_asks_and_only_about_what_is_there() {
        let (mut files, mut window) = (Files::default(), alloc::vec![0xFFu8; FILES_WINDOW_SIZE]);
        files.add(7, volume());
        let good = FilesRequest { operation: FILES_STAT, volume: 7, ..FilesRequest::default() };
        assert_eq!(files.answer(&good, &mut window, 0).flags, FILES_IS_DIRECTORY);
        assert_eq!(files.answer(&FilesRequest { sender_pid: 12, ..good }, &mut window, 0).status, EACCES);
        assert_eq!(files.answer(&FilesRequest { volume: 8, ..good }, &mut window, 0).status, ENODEV);
        // Not Unicode, or longer than the room.
        assert_eq!(files.answer(&FilesRequest { path: 3, ..good }, &mut window, 0).status, ENOENT);
        assert_eq!(files.answer(&FilesRequest { path: u16::MAX, other: u16::MAX, ..good }, &mut window, 0).status, ENOENT);
        assert_eq!(files.answer(&FilesRequest { operation: 99, ..good }, &mut window, 0).status, EINVAL);
        for operation in 0..12 {
            files.answer(&FilesRequest { operation, offset: u64::MAX, size: u32::MAX, ..good }, &mut window, 0);
        }
    }
}
