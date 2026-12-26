//! Against the tools of Linux: volumes made by `mkfs`, files copied by `mtools`, and the result judged by
//! `fsck`. Needs the packages dosfstools, exfatprogs and mtools.

use exo_fat::{Disk, Error, Result, Volume};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;

const NOW: i64 = 1_798_113_600;

#[derive(Default)]
struct Inner {
    bytes: Vec<u8>,
    /// Every write since the start: block and data.
    log: Vec<(u64, Vec<u8>)>,
    is_logging: bool,
    /// Writes left before the disk refuses everything.
    left: Option<u32>,
    reads: usize,
}

/// A disk in memory. Its copies are the same disk.
#[derive(Clone)]
struct Memory {
    inner: Rc<RefCell<Inner>>,
    block: usize,
}

impl Memory {
    fn new(bytes: Vec<u8>, block: usize) -> Self {
        Self { inner: Rc::new(RefCell::new(Inner { bytes, ..Default::default() })), block }
    }

    fn bytes(&self) -> Vec<u8> {
        self.inner.borrow().bytes.clone()
    }
}

impl Disk for Memory {
    fn block_size(&self) -> usize {
        self.block
    }

    fn blocks(&self) -> u64 {
        (self.inner.borrow().bytes.len() / self.block) as u64
    }

    fn read(&mut self, block: u64, out: &mut [u8]) -> Result<()> {
        assert_eq!(out.len() % self.block, 0);
        self.inner.borrow_mut().reads += 1;
        let at = block as usize * self.block;
        out.copy_from_slice(self.inner.borrow().bytes.get(at..at + out.len()).expect("a read past the end"));
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8]) -> Result<()> {
        assert_eq!(data.len() % self.block, 0);
        let mut inner = self.inner.borrow_mut();
        if let Some(left) = &mut inner.left {
            *left = left.checked_sub(1).ok_or(Error::Io)?;
        }
        let at = block as usize * self.block;
        inner.bytes.get_mut(at..at + data.len()).expect("a write past the end").copy_from_slice(data);
        if inner.is_logging {
            inner.log.push((block, data.to_vec()));
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    fn bytes(&mut self, size: usize) -> Vec<u8> {
        (0..size).map(|_| self.next() as u8).collect()
    }
}

fn file(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("exo-fat-{}-{name}", std::process::id()))
}

fn run(program: &str, arguments: &[&str]) -> (bool, String) {
    let path = format!("{}:/usr/sbin:/sbin", std::env::var("PATH").unwrap_or_default());
    let out = Command::new(program).args(arguments).env("PATH", path).env("LC_ALL", "C.UTF-8").output();
    let out = out.unwrap_or_else(|error| panic!("{program}: {error} (packages dosfstools, exfatprogs, mtools)"));
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

/// The volumes that are tried: name, size in KiB, tool and options.
const VOLUMES: [(&str, u64, &str, &[&str]); 8] = [
    ("fat12", 1440, "mkfs.fat", &["-F", "12"]),
    ("fat12-odd", 4000, "mkfs.fat", &["-F", "12", "-s", "2", "-f", "1"]),
    ("fat16", 32 * 1024, "mkfs.fat", &["-F", "16"]),
    ("fat32", 64 * 1024, "mkfs.fat", &["-F", "32", "-s", "1"]),
    ("fat32-large", 300 * 1024, "mkfs.fat", &["-F", "32", "-s", "8"]),
    ("fat32-4k", 300 * 1024, "mkfs.fat", &["-F", "32", "-S", "4096", "-s", "1"]),
    ("exfat", 32 * 1024, "mkfs.exfat", &[]),
    ("exfat-small", 8 * 1024, "mkfs.exfat", &["-c", "512"]),
];

fn make(name: &str) -> Memory {
    let (_, size, tool, options) = VOLUMES.iter().find(|volume| volume.0 == name).unwrap();
    let path = file(&format!("make-{name}-{:?}", std::thread::current().id()));
    std::fs::File::create(&path).unwrap().set_len(size * 1024).unwrap();
    let (ok, out) = run(tool, &[*options, &[path.to_str().unwrap()]].concat());
    assert!(ok, "{out}");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    Memory::new(bytes, if name.ends_with("4k") { 4096 } else { 512 })
}

/// What `fsck` says. Never repairs.
fn judge(name: &str, bytes: &[u8]) -> (bool, String) {
    let path = file(&format!("judge-{name}-{:?}", std::thread::current().id()));
    std::fs::write(&path, bytes).unwrap();
    let tool = if name.starts_with("exfat") { "fsck.exfat" } else { "fsck.fat" };
    let said = run(tool, &["-n", path.to_str().unwrap()]);
    std::fs::remove_file(&path).unwrap();
    said
}

fn mounted(disk: &Memory) -> Volume<Memory> {
    Volume::mount(disk.clone()).map_err(|(error, _)| error).expect("mount")
}

fn content(volume: &mut Volume<Memory>, path: &str) -> Result<Vec<u8>> {
    let size = volume.stat(path)?.size as usize;
    let mut out = vec![0; size + 10];
    // In parts, as a program does.
    let mut done = 0;
    loop {
        let part = (done + 7001).min(out.len());
        match volume.read(path, done as u64, &mut out[done..part])? {
            0 => break,
            got => done += got,
        }
    }
    out.truncate(done);
    Ok(out)
}

/// What the volume must hold: `None` for a directory.
type Model = BTreeMap<String, Option<Vec<u8>>>;

fn compare(volume: &mut Volume<Memory>, model: &Model, why: &str) {
    let mut todo = vec![String::new()];
    let mut seen = 0;
    let mut ids = vec![volume.stat("").unwrap().id];
    while let Some(directory) = todo.pop() {
        let entries = volume.list(&directory).unwrap_or_else(|error| panic!("{why}: {directory}: {error:?}"));
        for entry in entries {
            let path = format!("{directory}/{}", entry.name);
            let wanted = model.get(&path).unwrap_or_else(|| panic!("{why}: {path} should not be there"));
            let id = volume.stat(&path).unwrap().id;
            assert_eq!(volume.stat(&format!("/{}/", path.to_uppercase())).unwrap().id, id, "{why}: {path}");
            assert!(!ids.contains(&id), "{why}: two files are {id}");
            ids.push(id);
            assert_eq!(entry.is_directory, wanted.is_none(), "{why}: {path}");
            if let Some(wanted) = wanted {
                assert!(content(volume, &path).as_ref() == Ok(wanted), "{why}: content of {path}");
            } else {
                todo.push(path);
            }
            seen += 1;
        }
    }
    assert_eq!(seen, model.len(), "{why}: some names are missing");
}

const NAMES: [&str; 14] = [
    "A.TXT", "readme.md", "a name with spaces.tar.gz", "ÉTÉ à la plage.jpg", "日本語.txt", "x", "LONGNAME.TXT",
    "longname-1.txt", "longname-2.txt", "longname-3.txt", "a-very-long-name-that-takes-many-places-in-the-directory-because-it-never-ends-0123456789-0123456789-0123456789.bin",
    ".hidden", "MiXeD.CaSe", "🦀.rs",
];

fn random_path(random: &mut Random, model: &Model) -> String {
    let folders: Vec<&String> = model.iter().filter(|(path, content)| content.is_none() && path.matches('/').count() < 4).map(|(path, _)| path).collect();
    let folder = match random.below(folders.len() as u64 + 2) as usize {
        i if i < folders.len() => folders[i].clone(),
        _ => String::new(),
    };
    format!("{folder}/{}", NAMES[random.below(NAMES.len() as u64) as usize])
}

/// One random operation, done on both. The volume must answer as the model does.
fn step(random: &mut Random, volume: &mut Volume<Memory>, model: &mut Model) {
    let path = random_path(random, model);
    let known = model.get(&path).cloned();
    match random.below(26) {
        0..=2 => {
            match volume.create(&path, true, NOW) {
                Ok(()) => assert_eq!(model.insert(path, None), None),
                Err(Error::NoSpace) => assert!(known.is_none()),
                Err(error) => assert!(error == Error::Exists && known.is_some(), "mkdir {path}: {error:?}"),
            }
        }
        3..=11 => {
            if known.is_none() {
                match volume.create(&path, false, NOW) {
                    Ok(()) => model.insert(path.clone(), Some(Vec::new())),
                    Err(error) => return assert_eq!(error, Error::NoSpace, "create {path}"),
                };
            }
            let Some(Some(old)) = model.get_mut(&path) else {
                assert_eq!(volume.write(&path, 0, b"x", NOW), Err(Error::IsDirectory));
                return;
            };
            let most = if random.below(4) == 0 { 40_000 } else { 3000 };
            let size = random.below(most) as usize;
            // At the end, inside, or after a hole.
            let offset = match random.below(4) {
                0 => random.below(old.len() as u64 + 1) as usize,
                1 => old.len() + random.below(9000) as usize,
                _ => old.len(),
            };
            let data = random.bytes(size);
            match volume.write(&path, offset as u64, &data, NOW) {
                Ok(()) if size > 0 => {
                    old.resize(old.len().max(offset + size), 0);
                    old[offset..offset + size].copy_from_slice(&data);
                }
                Ok(()) => {}
                Err(Error::NoSpace) => {}
                Err(error) => panic!("write {path}: {error:?}"),
            }
        }
        12 | 13 => {
            if let Some(Some(old)) = model.get_mut(&path) {
                let size = random.below(old.len() as u64 * 5 / 4 + 1);
                match volume.set_size(&path, size, NOW) {
                    Ok(()) => old.resize(size as usize, 0),
                    Err(error) => assert_eq!(error, Error::NoSpace),
                }
            }
        }
        14 | 15 => {
            let is_full = model.keys().any(|other| other.starts_with(&format!("{path}/")));
            let wanted = match &known {
                None => Err(Error::NotFound),
                Some(None) if is_full => Err(Error::NotEmpty),
                Some(_) => Ok(()),
            };
            assert_eq!(volume.remove(&path, known == Some(None)), wanted, "remove {path}");
            if wanted.is_ok() {
                model.remove(&path);
            }
        }
        16 | 17 => {
            let to = random_path(random, model);
            let Some(moved) = known else {
                assert_eq!(volume.rename(&path, &to, NOW), Err(Error::NotFound));
                return;
            };
            let target = model.get(&to).cloned();
            let into_itself = moved.is_none() && to.starts_with(&format!("{path}/"));
            let is_full = model.keys().any(|other| other.starts_with(&format!("{to}/")));
            let wanted = match (&moved, &target) {
                _ if into_itself => Err(Error::BadName),
                _ if to == path => Ok(()),
                (None, Some(Some(_))) => Err(Error::NotDirectory),
                (Some(_), Some(None)) => Err(Error::IsDirectory),
                (None, Some(None)) if is_full => Err(Error::NotEmpty),
                _ => Ok(()),
            };
            let done = volume.rename(&path, &to, NOW);
            // The fixed root of FAT12 and FAT16 can be full.
            assert!(done == wanted || done == Err(Error::NoSpace) && target.is_none(), "rename {path} to {to}: {done:?}");
            if done.is_ok() && to != path {
                let below: Vec<String> = model.keys().filter(|other| other.starts_with(&format!("{path}/"))).cloned().collect();
                for old in below {
                    let moved = model.remove(&old).unwrap();
                    model.insert(format!("{to}{}", &old[path.len()..]), moved);
                }
                model.remove(&path);
                model.insert(to, moved);
            }
        }
        18 => volume.commit().unwrap(),
        // As programs read: in small parts that follow each other, sometimes with a write in between.
        20..=25 => {
            let Some(Some(old)) = model.get_mut(&path) else { return };
            let mut at = random.below(old.len() as u64 + 1) as usize;
            for _ in 0..random.below(40) {
                let mut part = vec![0; random.below(900) as usize + 1];
                let size = volume.read(&path, at as u64, &mut part).unwrap();
                assert!(old[at..].starts_with(&part[..size]) && size == part.len().min(old.len() - at), "{path} at {at}");
                at += size;
                if random.below(8) == 0 && at < old.len() {
                    let place = at + random.below((old.len() - at).min(3000) as u64) as usize;
                    volume.write(&path, place as u64, b"!", NOW).unwrap();
                    old[place] = b'!';
                }
            }
        }
        _ => volume.sync().unwrap(),
    }
}

#[test]
fn random_use_leaves_a_volume_that_fsck_finds_good() {
    for (n, (name, ..)) in VOLUMES.iter().enumerate() {
        let disk = make(name);
        let (mut volume, mut model) = (mounted(&disk), Model::new());
        let mut random = Random(n as u64 + 1);
        assert!(!volume.was_dirty(), "{name}");
        let empty = volume.space().unwrap();
        for turn in 0..6 {
            for _ in 0..150 {
                step(&mut random, &mut volume, &mut model);
            }
            compare(&mut volume, &model, name);
            volume.sync().unwrap();
            let (ok, said) = judge(name, &disk.bytes());
            assert!(ok, "{name}, turn {turn}: {said}");
            // As if it had been unplugged and plugged again.
            volume = mounted(&disk);
            assert!(!volume.was_dirty(), "{name}, turn {turn}");
            compare(&mut volume, &model, name);
        }
        // Everything goes away, and all the room comes back.
        for path in model.keys().rev() {
            volume.remove(path, model[path].is_none()).unwrap_or_else(|error| panic!("{name}: {path}: {error:?}"));
        }
        volume.sync().unwrap();
        let (ok, said) = judge(name, &disk.bytes());
        assert!(ok, "{name}, empty: {said}");
        let root_growth = 64 * 1024;
        assert!(volume.space().unwrap().free + root_growth >= empty.free, "{name}");
    }
}

/// Files that Linux writes, and files that it reads.
#[test]
fn mtools_and_this_library_understand_each_other() {
    for name in ["fat12", "fat16", "fat32", "fat32-large"] {
        let (image, one, two) = (file(&format!("m-{name}.img")), file("m-one"), file("m-two"));
        let disk = make(name);
        let mut random = Random(77);
        let data = random.bytes(200_123);
        std::fs::write(&image, disk.bytes()).unwrap();
        std::fs::write(&one, &data).unwrap();
        let (image_name, one_name, two_name) = (image.to_str().unwrap(), one.to_str().unwrap(), two.to_str().unwrap());
        let tools = |program: &str, arguments: &[&str]| {
            let (ok, out) = run(program, &[&["-i", image_name], arguments].concat());
            assert!(ok, "{name}: {program} {arguments:?}: {out}");
        };
        tools("mmd", &["::Some Folder"]);
        tools("mcopy", &[one_name, "::Some Folder/A long name.data"]);
        tools("mcopy", &[one_name, "::SHORT.BIN"]);
        let disk = Memory::new(std::fs::read(&image).unwrap(), 512);
        let mut volume = mounted(&disk);
        for path in ["/Some Folder/A long name.data", "/some folder/a LONG name.DATA", "/short.bin"] {
            assert!(content(&mut volume, path).as_ref() == Ok(&data), "{name}: {path}");
        }
        volume.create("/Some Folder/écrit ici.txt", false, NOW).unwrap();
        volume.write("/Some Folder/écrit ici.txt", 0, &data[..70_001], NOW).unwrap();
        volume.rename("/SHORT.BIN", "/Some Folder/moved.bin", NOW).unwrap();
        volume.sync().unwrap();
        std::fs::write(&image, disk.bytes()).unwrap();
        for (path, wanted) in [("::Some Folder/écrit ici.txt", &data[..70_001]), ("::Some Folder/moved.bin", &data[..])] {
            tools("mcopy", &["-n", "-o", path, two_name]);
            assert!(std::fs::read(&two).unwrap() == wanted, "{name}: {path}");
        }
        for path in [&image, &one, &two] {
            std::fs::remove_file(path).unwrap();
        }
    }
}

/// The disk is unplugged after each write, one after the other. What was there before stays, and what
/// was being written has its old content, its new one, or a part of the new one.
#[test]
fn unplugged_at_any_time_only_the_file_in_use_can_suffer() {
    for name in ["fat12", "fat16", "fat32", "exfat", "exfat-small"] {
        let disk = make(name);
        let mut volume = mounted(&disk);
        let mut random = Random(5);
        let mut kept = Model::new();
        volume.create("/kept", true, NOW).unwrap();
        kept.insert("/kept".into(), None);
        for i in 0..12 {
            let (path, data) = (format!("/kept/file number {i}.bin"), random.bytes(1 + 1700 * i));
            volume.create(&path, false, NOW).unwrap();
            volume.write(&path, 0, &data, NOW).unwrap();
            kept.insert(path, Some(data));
        }
        volume.sync().unwrap();
        let before = disk.bytes();
        disk.inner.borrow_mut().is_logging = true;
        let new = random.bytes(30_000);
        volume.create("/kept/new", false, NOW).unwrap();
        for part in new.chunks(9000) {
            let at = volume.stat("/kept/new").unwrap().size;
            volume.write("/kept/new", at, part, NOW).unwrap();
        }
        volume.rename("/kept/new", "/kept/renamed file with a long name", NOW).unwrap();
        volume.create("/kept/folder", true, NOW).unwrap();
        volume.rename("/kept/renamed file with a long name", "/kept/folder/there", NOW).unwrap();
        volume.set_size("/kept/folder/there", 10_000, NOW).unwrap();
        volume.remove("/kept/folder/there", false).unwrap();
        volume.remove("/kept/folder", true).unwrap();
        volume.sync().unwrap();
        let log = std::mem::take(&mut disk.inner.borrow_mut().log);
        assert!(log.len() > 20, "{name}: {}", log.len());
        let mut bytes = before;
        for cut in 0..=log.len() {
            if cut > 0 {
                let (block, data) = &log[cut - 1];
                let at = *block as usize * 512;
                bytes[at..at + data.len()].copy_from_slice(data);
            }
            let disk = Memory::new(bytes.clone(), 512);
            let mut volume = mounted(&disk);
            for (path, wanted) in &kept {
                match wanted {
                    Some(wanted) => {
                        let got = content(&mut volume, path);
                        assert!(got.as_ref() == Ok(wanted), "{name}, cut {cut} of {:?}: {path}: {:?}", log.iter().map(|(block, data)| (block, data.len())).collect::<Vec<_>>(), got.map(|got| got.len()));
                    }
                    None => assert!(volume.stat(path).is_ok_and(|entry| entry.is_directory)),
                }
            }
            for path in ["/kept/new", "/kept/renamed file with a long name", "/kept/folder/there"] {
                if volume.stat(path).is_ok() {
                    let got = content(&mut volume, path).unwrap_or_else(|error| panic!("{name}, cut {cut}: {path}: {error:?}"));
                    assert!(new.starts_with(&got), "{name}, cut {cut}: {path}: something else, {} bytes", got.len());
                }
            }
            // It still works: files can be written, and what is there stays.
            volume.create("/kept/after", false, NOW).unwrap();
            volume.write("/kept/after", 0, &new, NOW).unwrap();
            volume.sync().unwrap();
            let mut volume = mounted(&disk);
            for (path, wanted) in &kept {
                if let Some(wanted) = wanted {
                    assert!(content(&mut volume, path).as_ref() == Ok(wanted), "{name}, cut {cut}, then used: {path}");
                }
            }
        }
    }
}

/// Any byte of the tables and directories can lie: an error or another name, never a panic, never a loop
/// without end, and never anything outside of the disk (`Memory` checks it).
#[test]
fn a_hostile_disk_is_only_an_error() {
    for name in ["fat12", "fat16", "fat32", "exfat", "exfat-small"] {
        let disk = make(name);
        let mut volume = mounted(&disk);
        let mut random = Random(9);
        for i in 0..8 {
            let folder = format!("/folder {}", i % 3);
            let _ = volume.create(&folder, true, NOW);
            let path = format!("{folder}/some file {i}.data");
            volume.create(&path, false, NOW).unwrap();
            volume.write(&path, 0, &random.bytes(5000), NOW).unwrap();
        }
        volume.sync().unwrap();
        let good = disk.bytes();
        let used: Vec<usize> = (0..good.len()).filter(|&at| good[at] != 0).take(40_000).collect();
        for turn in 0..1500 {
            let mut bytes = good.clone();
            for _ in 0..1 + random.below(3) {
                // The first sectors, the tables, the names; now and then anywhere.
                let at = if random.below(8) == 0 { random.below(good.len() as u64) as usize } else { used[random.below(used.len() as u64) as usize] };
                bytes[at] = if random.below(2) == 0 { bytes[at] ^ 1 << random.below(8) } else { random.next() as u8 };
            }
            let Ok(mut volume) = Volume::mount(Memory::new(bytes, 512)) else { continue };
            let mut todo = vec![(String::new(), 0)];
            let mut looked = 0;
            while let Some((folder, depth)) = todo.pop() {
                looked += 1;
                if looked > 60 {
                    break;
                }
                for entry in volume.list(&folder).unwrap_or_default().into_iter().take(40) {
                    let path = format!("{folder}/{}", entry.name);
                    if entry.is_directory && depth < 4 {
                        todo.push((path, depth + 1));
                    } else {
                        let _ = volume.read(&path, 0, &mut [0; 9000]);
                    }
                }
            }
            let _ = volume.create("/new file.bin", false, NOW);
            let _ = volume.write("/new file.bin", 100, &[7; 9000], NOW);
            let _ = volume.write(&format!("/folder 1/some file {}.data", turn % 8), 4000, &[8; 9000], NOW);
            let _ = volume.set_size("/folder 1/some file 1.data", 10, NOW);
            let _ = volume.rename("/folder 1", "/folder 2/inside", NOW);
            let _ = volume.remove("/folder 0/some file 0.data", false);
            let _ = volume.space();
            let _ = volume.sync();
        }
    }
}

/// A chain that comes back on itself, and a directory that never ends: each was read until all the clusters that the
/// stick claims to have were in the memory of the server.
#[test]
fn chains_without_end_are_seen_at_once() {
    const ENTRY: usize = 4;
    let disk = make("fat32");
    let bytes = disk.bytes();
    let word = |at: usize, size: usize| bytes[at..at + size].iter().rev().fold(0, |all, &byte| all << 8 | usize::from(byte));
    let (sector, reserved, copies, table) = (word(11, 2), word(14, 2), word(16, 1), word(36, 4) * word(11, 2));
    let clusters = table / ENTRY - 2;
    assert!(clusters > 70_000, "{clusters}");
    // The root starts at the cluster 2: its chain is a loop of `length` clusters, or goes through the whole disk.
    let with_chain = |next: &dyn Fn(usize) -> usize| {
        let mut bytes = bytes.clone();
        for copy in 0..copies {
            for cluster in 2..clusters {
                let at = reserved * sector + copy * table + cluster * ENTRY;
                bytes[at..at + ENTRY].copy_from_slice(&(next(cluster) as u32).to_le_bytes());
            }
        }
        Memory::new(bytes, 512)
    };
    for length in [1, 2, 3, 100, clusters] {
        let disk = with_chain(&|cluster| if cluster == 1 + length { 2 } else { cluster + 1 });
        let answer = Volume::mount(disk.clone()).map_err(|error| error.0).and_then(|mut volume| volume.list("").map(|list| list.len()));
        let reads = disk.inner.borrow().reads;
        assert!(matches!(answer, Err(Error::Damaged)), "{length}: {answer:?}");
        assert!(reads < 1500, "{length}: {reads} reads");
    }
}

#[test]
fn a_full_volume_and_a_disk_that_refuses() {
    for name in ["fat12", "exfat-small"] {
        let disk = make(name);
        let mut volume = mounted(&disk);
        let free = volume.space().unwrap().free as usize;
        volume.create("/large", false, NOW).unwrap();
        let part = vec![0xA5; 64 * 1024];
        let mut size = 0;
        while volume.write("/large", size, &part, NOW).is_ok() {
            size += part.len() as u64;
        }
        assert!(size as usize + 2 * part.len() > free, "{name}: {size} of {free}");
        assert_eq!(volume.write("/large", size, &part, NOW), Err(Error::NoSpace));
        volume.sync().unwrap();
        let (ok, said) = judge(name, &disk.bytes());
        assert!(ok, "{name}: {said}");
        volume.remove("/large", false).unwrap();
        // It stops answering in the middle: an error each time, and the volume is still readable later.
        volume.create("/kept", false, NOW).unwrap();
        volume.write("/kept", 0, &part, NOW).unwrap();
        volume.sync().unwrap();
        for left in 0..12 {
            disk.inner.borrow_mut().left = Some(left);
            let mut volume = mounted(&disk);
            let done = volume.create("/other", false, NOW).and_then(|()| volume.write("/other", 0, &part, NOW)).and_then(|()| volume.sync());
            disk.inner.borrow_mut().left = None;
            let mut volume = mounted(&disk);
            assert!(content(&mut volume, "/kept").as_ref() == Ok(&part), "{name}, {left}");
            assert!(done == Err(Error::Io) || left > 3, "{name}, {left}: {done:?}");
            let _ = volume.remove("/other", false);
            volume.sync().unwrap();
        }
    }
}

/// In a partition, as most sticks are, with both kinds of tables.
#[test]
fn volumes_in_partitions() {
    let volume = make("fat32").bytes();
    const START: usize = 2048 * 512;
    let mut disk = vec![0u8; START + volume.len() + (1 << 20)];
    disk[START..START + volume.len()].copy_from_slice(&volume);
    disk[510..512].copy_from_slice(&[0x55, 0xAA]);
    let sectors = (volume.len() / 512) as u32;
    let mut mbr = disk.clone();
    mbr[446 + 16 + 4] = 0x0C;
    mbr[446 + 16 + 8..446 + 16 + 12].copy_from_slice(&2048u32.to_le_bytes());
    mbr[446 + 16 + 12..446 + 16 + 16].copy_from_slice(&sectors.to_le_bytes());
    let mut gpt = disk;
    gpt[446 + 4] = 0xEE;
    gpt[512..520].copy_from_slice(b"EFI PART");
    gpt[512 + 72..512 + 80].copy_from_slice(&2u64.to_le_bytes());
    gpt[512 + 80..512 + 84].copy_from_slice(&128u32.to_le_bytes());
    gpt[512 + 84..512 + 88].copy_from_slice(&128u32.to_le_bytes());
    gpt[1024 + 128] = 1;
    gpt[1024 + 128 + 32..1024 + 128 + 40].copy_from_slice(&2048u64.to_le_bytes());
    gpt[1024 + 128 + 40..1024 + 128 + 48].copy_from_slice(&(2047 + u64::from(sectors)).to_le_bytes());
    for bytes in [mbr, gpt] {
        let disk = Memory::new(bytes, 512);
        let mut volume = mounted(&disk);
        volume.create("/here", false, NOW).unwrap();
        volume.write("/here", 0, b"content", NOW).unwrap();
        volume.sync().unwrap();
        assert_eq!(content(&mut mounted(&disk), "/here").unwrap(), b"content");
        let bytes = disk.bytes();
        let (ok, said) = judge("fat32", &bytes[START..START + volume_size(sectors)]);
        assert!(ok, "{said}");
    }
    for nothing in [vec![0u8; 1 << 20], vec![0xFF; 1 << 20], vec![0u8; 512]] {
        assert!(matches!(Volume::mount(Memory::new(nothing, 512)), Err((Error::Unknown, _))));
    }
}

fn volume_size(sectors: u32) -> usize {
    sectors as usize * 512
}

#[test]
fn names_that_the_format_cannot_hold() {
    let disk = make("fat16");
    let mut volume = mounted(&disk);
    for name in ["a:b", "a*", "a?", "\"", "<", ">", "|", "a\\b", "end.", "end ", "a\nb", &"x".repeat(256)] {
        assert_eq!(volume.create(&format!("/{name}"), false, NOW), Err(Error::BadName), "{name:?}");
    }
    for name in [&"y".repeat(255), "a+b,c;d=e[f]", "..a", " a"] {
        volume.create(&format!("/{name}"), false, NOW).unwrap();
        assert!(volume.stat(&format!("/{name}")).is_ok(), "{name}");
    }
    // Many names that start the same way: each has its own short name.
    volume.create("/many", true, NOW).unwrap();
    for i in 0..300 {
        volume.create(&format!("/many/the same start {i}.text"), false, NOW).unwrap();
    }
    volume.sync().unwrap();
    let (ok, said) = judge("fat16", &disk.bytes());
    assert!(ok, "{said}");
}
