use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DEVICE_BLOCK_SIZE: u64 = 4096;
const EXOFS_BLOCK_SIZE: u64 = DEVICE_BLOCK_SIZE;
const MIN_DISK_SIZE: u64 = 16 * 1024 * 1024;
const HEAP_START_OFFSET: u64 = 1024 * 1024;
const DATA_LBA_START: u64 = 2048;
const RESERVED_LBA_END: u64 = 0x0301;
const OBJECT_INDEX_LBA: u64 = 64;
const OBJECT_INDEX_COPY_B_LBA: u64 = 192;
const OBJECT_INDEX_BLOCKS: u64 = 128;
const OBJECT_INDEX_MAGIC: u32 = 0x4558_4F49;
const OBJECT_INDEX_VERSION_V2: u16 = 2;
const OBJECT_INDEX_HEADER_SIZE_V2: usize = 72;
const OBJECT_INDEX_ENTRY_SIZE: usize = 64;
const EXOFS_MAGIC: u32 = 0x4558_4F46;
const PATH_INDEX_MAGIC: u32 = 0x5049_4458;
const PATH_INDEX_VERSION: u16 = 1;
const PATH_INDEX_HEADER_SIZE: usize = 148;
const PATH_INDEX_ENTRY_SIZE: usize = 44;
const PATH_INDEX_SPLIT_THRESHOLD: u32 = 192;
const PATH_INDEX_KIND_DIR: u8 = 0;
const PATH_INDEX_KIND_FILE: u8 = 1;
const INCOMPAT_REQUIRED: u64 = (1 << 3) | (1 << 4) | (1 << 5);
const SUPERBLOCK_SIZE: usize = 512;
const DEFAULT_VOLUME_NAME: &[u8] = b"ExoOS-root";

#[derive(Clone)]
struct InputFile {
    image_path: String,
    host_path: PathBuf,
    is_folder: bool,
}

struct Mapping {
    blob_id: [u8; 32],
    base_lba: u64,
    allocated_blocks: u64,
    size_bytes: u64,
    /// CRC32C of the content, never 0 (`object_store.rs`).
    checksum: u32,
}

struct PayloadBlob {
    image_path: String,
    data: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Directory,
    File,
}

impl NodeKind {
    fn path_index_kind(self) -> u8 {
        match self {
            Self::Directory => PATH_INDEX_KIND_DIR,
            Self::File => PATH_INDEX_KIND_FILE,
        }
    }
}

struct Args {
    image: PathBuf,
    root: PathBuf,
    size: u64,
    /// The disk is encrypted, and this opens it.
    password: Option<Vec<u8>>,
}

/// Incompat flag ENCRYPTION (must match kernel `incompat_flags::ENCRYPTION`).
const INCOMPAT_ENCRYPTION: u64 = 1 << 2;

fn main() {
    if let Err(err) = run() {
        eprintln!("exofs-mkroot: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;
    if args.size < MIN_DISK_SIZE {
        return Err(format!("image size must be at least {MIN_DISK_SIZE} bytes").into());
    }
    if args.size % DEVICE_BLOCK_SIZE != 0 {
        return Err("image size must be aligned to the ExoFS logical block size".into());
    }

    let files = collect_files(&args.root)?;
    if files.iter().all(|file| file.is_folder) {
        return Err(format!("no regular files found under {}", args.root.display()).into());
    }
    let payloads = build_payload_blobs(&files)?;

    if let Some(parent) = args.image.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut image = create_image(&args.image)?;
    image.set_len(args.size)?;

    let volume_key = args.password.as_deref().map(|password| new_volume_key(password)).transpose()?;
    let mappings = write_payload_blobs(&mut image, args.size, &payloads)?;
    write_object_catalog(&mut image, &mappings, args.size)?;
    write_superblocks(&mut image, args.size, mappings.len() as u64, volume_key.as_ref().map(|(_, closed)| closed))?;
    if let Some((key, _)) = &volume_key {
        encrypt_image(&mut image, args.size, key)?;
    }
    image.sync_all()?;

    println!(
        "ExoFS root image {}: {} blobs, {} bytes{}",
        args.image.display(),
        payloads.len(),
        payloads
            .iter()
            .map(|payload| payload.data.len() as u64)
            .sum::<u64>(),
        if volume_key.is_some() { ", encrypted" } else { "" }
    );
    Ok(())
}

type ClosedKey = [u8; exo_fscrypt::WRAPPED_VK_LEN];

/// A random key, and the same closed by the password.
fn new_volume_key(password: &[u8]) -> Result<([u8; 32], ClosedKey), Box<dyn Error>> {
    let (key, salt, nonce) = (random_bytes()?, random_bytes()?, random_bytes()?);
    let closed = exo_fscrypt::wrap_volume_key(&key, password, &salt, &nonce).map_err(|error| format!("password: {error:?}"))?;
    Ok((key, closed))
}

fn random_bytes<const N: usize>() -> Result<[u8; N], Box<dyn Error>> {
    use std::io::Read;
    let mut bytes = [0u8; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn create_image(path: &Path) -> std::io::Result<File> {
    File::options().read(true).write(true).create(true).truncate(true).open(path)
}

/// Encrypts the whole disk, free blocks included: nobody can tell how much of it is used.
fn encrypt_image(image: &mut File, size: u64, key: &[u8; 32]) -> Result<(), Box<dyn Error>> {
    use std::io::Read;
    use std::os::unix::fs::FileExt;
    const BLOCK: usize = DEVICE_BLOCK_SIZE as usize;
    const AT_ONCE: usize = 256;
    let cipher = exo_fscrypt::DiskCipher::new(key);
    let mut blocks = vec![0u8; BLOCK * AT_ONCE];
    image.seek(SeekFrom::Start(0))?;
    for first in (0..size / DEVICE_BLOCK_SIZE).step_by(AT_ONCE) {
        let count = (size / DEVICE_BLOCK_SIZE - first).min(AT_ONCE as u64) as usize;
        let blocks = &mut blocks[..count * BLOCK];
        image.read_exact(blocks)?;
        for (place, block) in (first..).zip(blocks.chunks_exact_mut(BLOCK)) {
            if !exo_fscrypt::DiskCipher::is_clear(place * DEVICE_BLOCK_SIZE, size, block) {
                cipher.encrypt(place, block);
            }
        }
        image.write_all_at(blocks, first * DEVICE_BLOCK_SIZE)?;
    }
    Ok(())
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    let mut args = pico_args::Arguments::from_env();
    if args.contains(["-h", "--help"]) {
        println!(
            "usage: exofs-mkroot --image PATH --size 512M --root DIR \
             [--password-file FILE]"
        );
        std::process::exit(0);
    }

    // Not on the command line, that every program of the machine can read.
    let password = args
        .opt_value_from_os_str("--password-file", |path| fs::read(path))?
        .map(|content| content.split(|&byte| byte == b'\n').next().unwrap_or_default().to_vec());

    let image = args
        .opt_value_from_os_str("--image", |value| {
            Ok::<_, &'static str>(PathBuf::from(value))
        })?
        .ok_or("--image is required")?;
    let root = args
        .opt_value_from_os_str("--root", |value| {
            Ok::<_, &'static str>(PathBuf::from(value))
        })?
        .ok_or("--root is required")?;
    let raw_size = args
        .opt_value_from_str::<_, String>("--size")?
        .ok_or("--size is required")?;

    let remaining = args.finish();
    if !remaining.is_empty() {
        return Err(format!("unknown argument: {}", remaining[0].to_string_lossy()).into());
    }


    Ok(Args {
        image,
        root,
        size: parse_size(&raw_size)?,
        password,
    })
}

fn parse_size(raw: &str) -> Result<u64, Box<dyn Error>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty size".into());
    }
    let (digits, multiplier) = match trimmed.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&trimmed[..trimmed.len() - 1], 1024u64),
        Some(b'm' | b'M') => (&trimmed[..trimmed.len() - 1], 1024u64 * 1024),
        Some(b'g' | b'G') => (&trimmed[..trimmed.len() - 1], 1024u64 * 1024 * 1024),
        _ => (trimmed, 1u64),
    };
    let base: u64 = digits.parse()?;
    base.checked_mul(multiplier)
        .ok_or_else(|| "size overflow".into())
}

fn collect_files(root: &Path) -> Result<Vec<InputFile>, Box<dyn Error>> {
    let mut out = Vec::new();
    collect_files_inner(root, root, &mut out)?;
    out.sort_by(|a, b| a.image_path.cmp(&b.image_path));
    Ok(out)
}

fn collect_files_inner(
    root: &Path,
    current: &Path,
    out: &mut Vec<InputFile>,
) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let ty = entry.file_type()?;
        if !ty.is_dir() && !ty.is_file() {
            continue;
        }
        // Folders too: `/tmp` is empty, and programs expect it.
        out.push(InputFile {
            image_path: image_path_for(path.strip_prefix(root)?)?,
            host_path: path.clone(),
            is_folder: ty.is_dir(),
        });
        if ty.is_dir() {
            collect_files_inner(root, &path, out)?;
        }
    }
    Ok(())
}

fn image_path_for(rel: &Path) -> Result<String, Box<dyn Error>> {
    let mut out = String::from("/");
    let mut first = true;
    for component in rel.components() {
        let text = component
            .as_os_str()
            .to_str()
            .ok_or("rootfs path must be valid UTF-8")?;
        if text.is_empty()
            || text == "."
            || text == ".."
            || text.contains('/')
            || text.contains('\\')
        {
            return Err(format!("invalid rootfs component: {text:?}").into());
        }
        if !first {
            out.push('/');
        }
        out.push_str(text);
        first = false;
    }
    if out == "/" {
        return Err("rootfs file path resolved to /".into());
    }
    Ok(out)
}

fn build_payload_blobs(files: &[InputFile]) -> Result<Vec<PayloadBlob>, Box<dyn Error>> {
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let mut entries: BTreeMap<String, BTreeMap<String, NodeKind>> = BTreeMap::new();
    dirs.insert("/".to_string());
    entries.entry("/".to_string()).or_default();

    for file in files {
        let components = path_components(&file.image_path)?;
        if components.is_empty() {
            return Err("rootfs file path resolved to /".into());
        }

        let mut parent = "/".to_string();
        for (idx, component) in components.iter().enumerate() {
            let is_last = idx + 1 == components.len() && !file.is_folder;
            let kind = if is_last {
                NodeKind::File
            } else {
                NodeKind::Directory
            };
            insert_dir_entry(&mut entries, &parent, component, kind)?;
            if !is_last {
                let child_dir = child_path(&parent, component);
                dirs.insert(child_dir.clone());
                entries.entry(child_dir.clone()).or_default();
                parent = child_dir;
            }
        }
    }

    for dir in &dirs {
        entries.entry(dir.clone()).or_default();
    }

    let mut payloads = Vec::new();
    payloads.try_reserve(entries.len() + files.len())?;
    for (dir, children) in &entries {
        payloads.push(PayloadBlob {
            image_path: dir.clone(),
            data: serialize_path_index(dir, children)?,
        });
    }
    for file in files.iter().filter(|file| !file.is_folder) {
        payloads.push(PayloadBlob {
            image_path: file.image_path.clone(),
            data: fs::read(&file.host_path)?,
        });
    }
    payloads.sort_by(|a, b| a.image_path.cmp(&b.image_path));
    Ok(payloads)
}

fn path_components(path: &str) -> Result<Vec<String>, Box<dyn Error>> {
    if !path.starts_with('/') {
        return Err(format!("rootfs path must be absolute: {path}").into());
    }
    let mut out = Vec::new();
    for raw in path.split('/').filter(|part| !part.is_empty()) {
        validate_component(raw.as_bytes())?;
        out.push(raw.to_string());
    }
    Ok(out)
}

fn child_path(parent: &str, child: &str) -> String {
    if parent == "/" {
        format!("/{child}")
    } else {
        format!("{parent}/{child}")
    }
}

fn insert_dir_entry(
    entries: &mut BTreeMap<String, BTreeMap<String, NodeKind>>,
    parent: &str,
    name: &str,
    kind: NodeKind,
) -> Result<(), Box<dyn Error>> {
    validate_component(name.as_bytes())?;
    let siblings = entries.entry(parent.to_string()).or_default();
    match siblings.get(name).copied() {
        Some(existing) if existing != kind => {
            Err(format!("rootfs path kind conflict at {parent}/{name}").into())
        }
        Some(_) => Ok(()),
        None => {
            siblings.insert(name.to_string(), kind);
            Ok(())
        }
    }
}

fn serialize_path_index(
    dir_path: &str,
    entries: &BTreeMap<String, NodeKind>,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut out = Vec::new();
    let names_len = entries.keys().map(|name| name.len()).sum::<usize>();
    let total = PATH_INDEX_HEADER_SIZE
        .checked_add(
            entries
                .len()
                .checked_mul(PATH_INDEX_ENTRY_SIZE)
                .ok_or("path index size overflow")?,
        )
        .and_then(|value| value.checked_add(names_len))
        .ok_or("path index size overflow")?;
    out.try_reserve(total)?;

    push_u32(&mut out, PATH_INDEX_MAGIC);
    push_u16(&mut out, PATH_INDEX_VERSION);
    push_u16(&mut out, 0);
    out.extend_from_slice(&parent_oid_for_dir(dir_path));
    push_u32(&mut out, entries.len() as u32);
    out.extend_from_slice(&[0u8; 32]);
    out.extend_from_slice(&[0u8; 32]);
    push_u32(&mut out, PATH_INDEX_SPLIT_THRESHOLD);
    push_u32(&mut out, 0);
    out.extend_from_slice(&[0u8; 32]);

    for (name, kind) in entries {
        validate_component(name.as_bytes())?;
        push_u64(&mut out, fnv1a_hash(name.as_bytes()));
        out.extend_from_slice(&blake3_hash(child_path(dir_path, name).as_bytes()));
        push_u16(&mut out, name.len() as u16);
        out.push(kind.path_index_kind());
        out.push(0);
        out.extend_from_slice(name.as_bytes());
    }

    debug_assert_eq!(out.len(), total);
    Ok(out)
}

fn parent_oid_for_dir(dir_path: &str) -> [u8; 32] {
    if dir_path == "/" {
        [0u8; 32]
    } else {
        blake3_hash(parent_path(dir_path).as_bytes())
    }
}

fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

fn validate_component(bytes: &[u8]) -> Result<(), Box<dyn Error>> {
    if bytes.is_empty() || bytes.len() > 255 {
        return Err("invalid rootfs path component length".into());
    }
    if bytes.iter().any(|&byte| byte == b'/' || byte == 0) {
        return Err("invalid rootfs path component byte".into());
    }
    std::str::from_utf8(bytes)?;
    Ok(())
}

fn fnv1a_hash(data: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in data {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Returns the first LBA beyond the heap (start of epoch slot C).
/// Both `write_payload_blobs` and `build_superblock` derive their upper bound
/// from this single function.
fn heap_end_lba(image_size: u64) -> Result<u64, Box<dyn Error>> {
    let slot_c_offset = image_size
        .checked_sub(2 * EXOFS_BLOCK_SIZE)
        .ok_or("image too small for reserved zones")?;
    Ok(slot_c_offset / DEVICE_BLOCK_SIZE)
}

fn write_payload_blobs(
    image: &mut File,
    image_size: u64,
    payloads: &[PayloadBlob],
) -> Result<Vec<Mapping>, Box<dyn Error>> {
    let heap_end = heap_end_lba(image_size)?;
    let mut next_lba = data_lba_start(heap_end);
    let mut mappings = Vec::with_capacity(payloads.len());

    for payload in payloads {
        let blocks = blocks_for(payload.data.len() as u64);
        let end_lba = next_lba
            .checked_add(blocks)
            .ok_or("LBA overflow while writing rootfs")?;
        if end_lba > heap_end {
            return Err(format!("rootfs image is too small for {}", payload.image_path).into());
        }

        let offset = next_lba
            .checked_mul(DEVICE_BLOCK_SIZE)
            .ok_or("byte offset overflow while writing rootfs")?;
        // BlobId = blake3(path) — identical to the kernel convention.
        let blob_id = blake3_hash(payload.image_path.as_bytes());

        write_padded(image, offset, &payload.data, blocks * DEVICE_BLOCK_SIZE)?;

        mappings.push(Mapping {
            blob_id,
            base_lba: next_lba,
            allocated_blocks: blocks,
            size_bytes: payload.data.len() as u64,
            checksum: if blocks == 0 { 0 } else { content_checksum(&payload.data) },
        });
        next_lba = end_lba;
    }

    Ok(mappings)
}

/// CRC32C, where 0 would mean "unknown".
fn content_checksum(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82F6_3B78 & (crc & 1).wrapping_neg());
        }
    }
    if crc == u32::MAX { u32::MAX } else { !crc }
}

fn data_lba_start(heap_end_lba: u64) -> u64 {
    if heap_end_lba > DATA_LBA_START {
        DATA_LBA_START
    } else if heap_end_lba > RESERVED_LBA_END {
        RESERVED_LBA_END
    } else if heap_end_lba > OBJECT_INDEX_LBA + OBJECT_INDEX_BLOCKS {
        OBJECT_INDEX_LBA + OBJECT_INDEX_BLOCKS
    } else {
        1
    }
}

fn blocks_for(size: u64) -> u64 {
    if size == 0 {
        0
    } else {
        (size + DEVICE_BLOCK_SIZE - 1) / DEVICE_BLOCK_SIZE
    }
}

fn write_padded(
    image: &mut File,
    offset: u64,
    data: &[u8],
    padded_len: u64,
) -> Result<(), Box<dyn Error>> {
    image.seek(SeekFrom::Start(offset))?;
    image.write_all(data)?;
    let padding = padded_len
        .checked_sub(data.len() as u64)
        .ok_or("padding underflow")?;
    write_zeroes(image, padding)?;
    Ok(())
}

fn write_zeroes(image: &mut File, mut len: u64) -> Result<(), Box<dyn Error>> {
    const ZEROES: [u8; 4096] = [0u8; 4096];
    while len > 0 {
        let chunk = len.min(ZEROES.len() as u64) as usize;
        image.write_all(&ZEROES[..chunk])?;
        len -= chunk as u64;
    }
    Ok(())
}

fn serialize_object_catalog_v2(
    mappings: &[Mapping],
    next_lba: u64,
    generation: u64,
) -> Result<Vec<u8>, Box<dyn Error>> {
    if generation == 0 {
        return Err("catalog v2 generation must be non-zero".into());
    }
    let total = (OBJECT_INDEX_BLOCKS * DEVICE_BLOCK_SIZE) as usize;
    let entries_len = mappings
        .len()
        .checked_mul(OBJECT_INDEX_ENTRY_SIZE)
        .ok_or("object catalog size overflow")?;
    let payload_len = OBJECT_INDEX_HEADER_SIZE_V2
        .checked_add(entries_len)
        .ok_or("object catalog size overflow")?;
    if payload_len > total {
        return Err("object catalog does not fit in reserved index area".into());
    }
    let mapping_count = u32::try_from(mappings.len())
        .map_err(|_| "object catalog mapping count exceeds u32")?;

    let mut buf = Vec::with_capacity(total);
    push_u32(&mut buf, OBJECT_INDEX_MAGIC);
    push_u16(&mut buf, OBJECT_INDEX_VERSION_V2);
    push_u16(&mut buf, 0);
    push_u64(&mut buf, generation);
    push_u32(&mut buf, mapping_count);
    push_u32(&mut buf, 0);
    push_u64(&mut buf, next_lba);
    push_u64(&mut buf, payload_len as u64);
    buf.extend_from_slice(&[0u8; 32]);

    for mapping in mappings {
        buf.extend_from_slice(&mapping.blob_id);
        push_u64(&mut buf, mapping.base_lba);
        push_u64(&mut buf, mapping.allocated_blocks);
        push_u64(&mut buf, mapping.size_bytes);
        push_u32(&mut buf, DEVICE_BLOCK_SIZE as u32);
        push_u32(&mut buf, mapping.checksum);
    }
    debug_assert_eq!(buf.len(), payload_len);

    let mut hasher = blake3::Hasher::new();
    hasher.update(&buf[0..40]);
    hasher.update(&buf[OBJECT_INDEX_HEADER_SIZE_V2..payload_len]);
    buf[40..72].copy_from_slice(hasher.finalize().as_bytes());

    buf.resize(total, 0);
    Ok(buf)
}

fn write_object_catalog(
    image: &mut File,
    mappings: &[Mapping],
    image_size: u64,
) -> Result<(), Box<dyn Error>> {
    let heap_end = heap_end_lba(image_size)?;
    let next_lba = mappings
        .iter()
        .map(|mapping| mapping.base_lba + mapping.allocated_blocks)
        .max()
        .unwrap_or_else(|| data_lba_start(heap_end));

    // Write Copy B (generation 1) then Copy A (generation 2) with full 128-block
    // buffers so stale bytes on a non-zero backing image can never survive.
    let copy_b = serialize_object_catalog_v2(mappings, next_lba, 1)?;
    image.seek(SeekFrom::Start(OBJECT_INDEX_COPY_B_LBA * DEVICE_BLOCK_SIZE))?;
    image.write_all(&copy_b)?;

    let copy_a = serialize_object_catalog_v2(mappings, next_lba, 2)?;
    image.seek(SeekFrom::Start(OBJECT_INDEX_LBA * DEVICE_BLOCK_SIZE))?;
    image.write_all(&copy_a)?;
    Ok(())
}

fn write_superblocks(
    image: &mut File,
    image_size: u64,
    object_count: u64,
    wrapped_vk: Option<&[u8; exo_fscrypt::WRAPPED_VK_LEN]>,
) -> Result<(), Box<dyn Error>> {
    let sb = build_superblock(image_size, object_count, wrapped_vk)?;
    for offset in [0, 3 * EXOFS_BLOCK_SIZE, image_size - EXOFS_BLOCK_SIZE] {
        image.seek(SeekFrom::Start(offset))?;
        image.write_all(&sb)?;
    }
    Ok(())
}

fn build_superblock(
    image_size: u64,
    object_count: u64,
    wrapped_vk: Option<&[u8; exo_fscrypt::WRAPPED_VK_LEN]>,
) -> Result<[u8; SUPERBLOCK_SIZE], Box<dyn Error>> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let heap_end = heap_end_lba(image_size)?
        .checked_mul(DEVICE_BLOCK_SIZE)
        .ok_or("heap_end byte offset overflow")?;
    let uuid_hash = blake3::hash(
        &[
            DEFAULT_VOLUME_NAME,
            &image_size.to_le_bytes(),
            &object_count.to_le_bytes(),
        ]
        .concat(),
    );
    let mut name = [0u8; 64];
    name[..DEFAULT_VOLUME_NAME.len()].copy_from_slice(DEFAULT_VOLUME_NAME);

    let mut out = [0u8; SUPERBLOCK_SIZE];
    let mut off = 0usize;
    let incompat = if wrapped_vk.is_some() {
        INCOMPAT_REQUIRED | INCOMPAT_ENCRYPTION
    } else {
        INCOMPAT_REQUIRED
    };
    put_u32(&mut out, &mut off, EXOFS_MAGIC);
    put_u16(&mut out, &mut off, 1);
    put_u16(&mut out, &mut off, 0);
    put_u64(&mut out, &mut off, incompat);
    put_u64(&mut out, &mut off, 0);
    put_u64(&mut out, &mut off, image_size);
    put_u64(&mut out, &mut off, HEAP_START_OFFSET);
    put_u64(&mut out, &mut off, heap_end);
    put_u64(&mut out, &mut off, 3 * EXOFS_BLOCK_SIZE);
    put_u64(&mut out, &mut off, image_size - EXOFS_BLOCK_SIZE);
    put_u64(&mut out, &mut off, now);
    put_bytes(&mut out, &mut off, &uuid_hash.as_bytes()[..16]);
    put_bytes(&mut out, &mut off, &name);
    put_u32(&mut out, &mut off, EXOFS_BLOCK_SIZE as u32);
    put_u8(&mut out, &mut off, 0);
    put_bytes(&mut out, &mut off, &[0; 3]);
    put_u64(&mut out, &mut off, object_count);
    put_u64(&mut out, &mut off, object_count);
    put_u64(
        &mut out,
        &mut off,
        heap_end.saturating_sub(HEAP_START_OFFSET),
    );
    put_u64(&mut out, &mut off, 1);
    put_u64(&mut out, &mut off, 0);
    put_u64(&mut out, &mut off, now);
    // The closed key of the disk, if it is encrypted. The rest is reserved.
    let mut pad1 = [0u8; 272];
    if let Some(w) = wrapped_vk {
        pad1[..w.len()].copy_from_slice(w);
    }
    put_bytes(&mut out, &mut off, &pad1);
    debug_assert_eq!(off, SUPERBLOCK_SIZE - 32);
    let checksum = blake3_hash(&out[..SUPERBLOCK_SIZE - 32]);
    out[SUPERBLOCK_SIZE - 32..].copy_from_slice(&checksum);
    Ok(out)
}

fn blake3_hash(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

fn push_u16(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn put_u8(buf: &mut [u8], off: &mut usize, value: u8) {
    buf[*off] = value;
    *off += 1;
}

fn put_u16(buf: &mut [u8], off: &mut usize, value: u16) {
    put_bytes(buf, off, &value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: &mut usize, value: u32) {
    put_bytes(buf, off, &value.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: &mut usize, value: u64) {
    put_bytes(buf, off, &value.to_le_bytes());
}

fn put_bytes(buf: &mut [u8], off: &mut usize, bytes: &[u8]) {
    let end = *off + bytes.len();
    buf[*off..end].copy_from_slice(bytes);
    *off = end;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempImageFile {
        path: PathBuf,
    }

    impl TempImageFile {
        fn create(test_name: &str, size: u64) -> (Self, File) {
            let path = std::env::temp_dir().join(format!(
                "exofs_mkroot_{}_{}.img",
                std::process::id(),
                test_name
            ));
            let file = create_image(&path).expect("failed to create temp image file");
            file.set_len(size).expect("failed to size temp image file");
            (Self { path }, file)
        }
    }

    impl Drop for TempImageFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    #[test]
    fn test_mkroot_heap_end_lba_exact() {
        let image_size = 16 * 1024 * 1024u64;
        let expected_end = heap_end_lba(image_size).expect("heap_end_lba for 16 MiB");
        assert_eq!(expected_end, 4094);

        let (_guard, mut image) = TempImageFile::create("exact", image_size);
        let payloads = [PayloadBlob {
            image_path: "/exact.bin".to_string(),
            data: vec![0x5Au8; (2046 * DEVICE_BLOCK_SIZE) as usize],
        }];

        let mappings = write_payload_blobs(&mut image, image_size, &payloads)
            .expect("payload ending exactly at heap_end_lba must succeed");
        assert_eq!(mappings.len(), 1);
        assert_eq!(
            mappings[0].base_lba + mappings[0].allocated_blocks,
            expected_end
        );
    }

    #[test]
    fn test_mkroot_heap_end_lba_overflow() {
        let image_size = 16 * 1024 * 1024u64;
        let (_guard, mut image) = TempImageFile::create("overflow", image_size);
        let payloads = [PayloadBlob {
            image_path: "/overflow.bin".to_string(),
            data: vec![0xA5u8; (2047 * DEVICE_BLOCK_SIZE) as usize],
        }];

        let err = match write_payload_blobs(&mut image, image_size, &payloads) {
            Ok(_) => panic!("payload exceeding heap_end_lba must fail"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("rootfs image is too small for"),
            "unexpected error message: {err}"
        );
    }

    #[test]
    fn test_mkroot_catalog_v2_reference_bytes() {
        use std::io::Read;

        let mappings = [
            Mapping {
                blob_id: [0x11; 32],
                base_lba: 2048,
                allocated_blocks: 1,
                size_bytes: 123,
                checksum: 0,
            },
            Mapping {
                blob_id: [0x22; 32],
                base_lba: 2049,
                allocated_blocks: 2,
                size_bytes: 5000,
                checksum: 0,
            },
            Mapping {
                blob_id: [0x33; 32],
                base_lba: 2051,
                allocated_blocks: 3,
                size_bytes: 12288,
                checksum: 0,
            },
        ];
        let next_lba = 2054u64;
        let generation = 7u64;
        let payload_len = OBJECT_INDEX_HEADER_SIZE_V2 + 3 * OBJECT_INDEX_ENTRY_SIZE;
        assert_eq!(payload_len, 264);

        let buf = serialize_object_catalog_v2(&mappings, next_lba, generation)
            .expect("serialize_object_catalog_v2 failed");

        // Header fields (offsets 0..40) must match the kernel v2 layout byte-for-byte.
        let mut expected_header_prefix = [0u8; 40];
        expected_header_prefix[0..4].copy_from_slice(&0x4558_4F49u32.to_le_bytes());
        expected_header_prefix[4..6].copy_from_slice(&2u16.to_le_bytes());
        expected_header_prefix[6..8].copy_from_slice(&0u16.to_le_bytes());
        expected_header_prefix[8..16].copy_from_slice(&generation.to_le_bytes());
        expected_header_prefix[16..20].copy_from_slice(&3u32.to_le_bytes());
        expected_header_prefix[20..24].copy_from_slice(&0u32.to_le_bytes());
        expected_header_prefix[24..32].copy_from_slice(&next_lba.to_le_bytes());
        expected_header_prefix[32..40].copy_from_slice(&(payload_len as u64).to_le_bytes());
        assert_eq!(&buf[0..40], &expected_header_prefix);

        // Verify BLAKE3 checksum covers [0..40) || [72..payload_len) and matches
        // the exact reference vector mirrored in kernel `test_v2_reference_bytes`.
        let mut hasher = blake3::Hasher::new();
        hasher.update(&buf[0..40]);
        hasher.update(&buf[72..payload_len]);
        const EXPECTED_CHECKSUM: [u8; 32] = [
            0xdd, 0xdb, 0x9f, 0xf6, 0x43, 0x92, 0x2c, 0x34, 0x7a, 0xe1, 0x06, 0x11, 0xea, 0x3b,
            0xb8, 0xec, 0x85, 0xc2, 0x87, 0x19, 0xae, 0x15, 0xc9, 0x6c, 0x02, 0xc0, 0xca, 0x73,
            0x48, 0x2a, 0xa8, 0x6e,
        ];
        let expected_checksum = *hasher.finalize().as_bytes();
        assert_eq!(expected_checksum, EXPECTED_CHECKSUM);
        assert_eq!(&buf[40..72], &EXPECTED_CHECKSUM);

        // Verify entry bytes at offsets 72..264.
        for (idx, m) in mappings.iter().enumerate() {
            let off = 72 + idx * 64;
            assert_eq!(&buf[off..off + 32], &m.blob_id);
            assert_eq!(&buf[off + 32..off + 40], &m.base_lba.to_le_bytes());
            assert_eq!(&buf[off + 40..off + 48], &m.allocated_blocks.to_le_bytes());
            assert_eq!(&buf[off + 48..off + 56], &m.size_bytes.to_le_bytes());
            assert_eq!(&buf[off + 56..off + 60], &4096u32.to_le_bytes());
            assert_eq!(&buf[off + 60..off + 64], &0u32.to_le_bytes());
        }
        assert!(buf[payload_len..].iter().all(|&b| b == 0));

        // Verify write_object_catalog writes both copies (Copy B gen 1, Copy A gen 2)
        // even onto non-zero pre-filled backing storage.
        let image_size = 16 * 1024 * 1024u64;
        let (guard, mut image) = TempImageFile::create("v2_ref", image_size);
        let garbage = vec![0xA5u8; (OBJECT_INDEX_BLOCKS * DEVICE_BLOCK_SIZE) as usize];
        image
            .seek(SeekFrom::Start(OBJECT_INDEX_LBA * DEVICE_BLOCK_SIZE))
            .unwrap();
        image.write_all(&garbage).unwrap();
        image
            .seek(SeekFrom::Start(OBJECT_INDEX_COPY_B_LBA * DEVICE_BLOCK_SIZE))
            .unwrap();
        image.write_all(&garbage).unwrap();

        write_object_catalog(&mut image, &mappings, image_size)
            .expect("write_object_catalog failed");
        drop(image);

        let mut reader = File::open(&guard.path).expect("reopen temp image for read");
        let mut read_b = vec![0u8; (OBJECT_INDEX_BLOCKS * DEVICE_BLOCK_SIZE) as usize];
        reader
            .seek(SeekFrom::Start(OBJECT_INDEX_COPY_B_LBA * DEVICE_BLOCK_SIZE))
            .unwrap();
        reader.read_exact(&mut read_b).unwrap();
        let expected_b = serialize_object_catalog_v2(&mappings, next_lba, 1).unwrap();
        assert_eq!(read_b, expected_b);

        let mut read_a = vec![0u8; (OBJECT_INDEX_BLOCKS * DEVICE_BLOCK_SIZE) as usize];
        reader
            .seek(SeekFrom::Start(OBJECT_INDEX_LBA * DEVICE_BLOCK_SIZE))
            .unwrap();
        reader.read_exact(&mut read_a).unwrap();
        let expected_a = serialize_object_catalog_v2(&mappings, next_lba, 2).unwrap();
        assert_eq!(read_a, expected_a);
    }

    /// Whoever has the disk without the password learns nothing from it, not even how much of it is used.
    #[test]
    fn an_encrypted_disk_says_nothing() {
        const SIZE: u64 = 4 * 1024 * 1024;
        const TEXT: &[u8] = b"a letter that nobody else reads";
        let (guard, mut image) = TempImageFile::create("encrypted", SIZE);
        let payloads = [PayloadBlob { image_path: "/home/user/letter.txt".into(), data: TEXT.repeat(300) }];
        let mappings = write_payload_blobs(&mut image, SIZE, &payloads).unwrap();
        write_object_catalog(&mut image, &mappings, SIZE).unwrap();
        let (key, closed) = new_volume_key(b"open sesame").unwrap();
        write_superblocks(&mut image, SIZE, 1, Some(&closed)).unwrap();
        let clear = fs::read(&guard.path).unwrap();
        encrypt_image(&mut image, SIZE, &key).unwrap();
        let disk = fs::read(&guard.path).unwrap();

        assert_eq!(disk.len() as u64, SIZE);
        assert!(clear.windows(TEXT.len()).any(|part| part == TEXT));
        assert!(!disk.windows(TEXT.len()).any(|part| part == TEXT));
        let last = SIZE / DEVICE_BLOCK_SIZE - 1;
        let cipher = exo_fscrypt::DiskCipher::new(&key);
        for (place, (block, clear)) in disk.chunks(4096).zip(clear.chunks(4096)).enumerate() {
            if [0, 3, last].contains(&(place as u64)) {
                assert_eq!(block, clear);
                assert_eq!(exo_fscrypt::closed_key(block), Some(&closed));
                assert_eq!(exo_fscrypt::unwrap_volume_key(&closed, b"open sesame"), Ok(key));
                assert!(exo_fscrypt::unwrap_volume_key(&closed, b"open sesam").is_err());
                continue;
            }
            // A free block looks like any other one: about half of its bits are set.
            let bits: u32 = block.iter().map(|byte| byte.count_ones()).sum();
            assert!((15_500..17_300).contains(&bits), "block {place}: {bits} bits");
            let mut opened = block.to_vec();
            cipher.decrypt(place as u64, &mut opened);
            assert_eq!(opened, clear);
        }
        // The same disk, made again, has nothing in common with this one.
        assert_ne!(new_volume_key(b"open sesame").unwrap().0, key);
    }

    #[test]
    fn empty_folders_are_kept() {
        let root = std::env::temp_dir().join(format!("exofs-mkroot-empty-{}", std::process::id()));
        fs::create_dir_all(root.join("tmp/deep")).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/ls"), "x").unwrap();
        let files = collect_files(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();
        // The file can no longer be read: only the folders are looked at.
        let folders: Vec<InputFile> = files.into_iter().filter(|file| file.is_folder).collect();
        let payloads = build_payload_blobs(&folders).unwrap();
        let paths: Vec<&str> = payloads.iter().map(|payload| payload.image_path.as_str()).collect();
        assert_eq!(paths, ["/", "/bin", "/tmp", "/tmp/deep"]);
        let has = |folder: usize, name: &[u8]| payloads[folder].data.windows(name.len()).any(|bytes| bytes == name);
        assert!(has(0, b"tmp") && has(0, b"bin") && has(2, b"deep"));
    }

    #[test]
    fn checksums_are_those_of_the_kernel() {
        // Test vector of RFC 3720, and the value kept for "unknown".
        assert_eq!(content_checksum(b"123456789"), 0xE306_9283);
        assert_ne!(content_checksum(b""), 0);
    }
}
