//! The files of a folder of this computer, and the lists of names of their folders.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::Path;
use super::disk::blake3_hash;
use super::options::InputFile;

const PATH_INDEX_MAGIC: u32 = 0x5049_4458;
const PATH_INDEX_VERSION: u16 = 1;
const PATH_INDEX_HEADER_SIZE: usize = 148;
const PATH_INDEX_ENTRY_SIZE: usize = 44;
const PATH_INDEX_SPLIT_THRESHOLD: u32 = 192;
const PATH_INDEX_KIND_DIR: u8 = 0;
const PATH_INDEX_KIND_FILE: u8 = 1;

pub(super) struct PayloadBlob {
    pub(super) image_path: String,
    pub(super) data: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeKind {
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

pub(super) fn collect_files(root: &Path) -> Result<Vec<InputFile>, Box<dyn Error>> {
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

pub(super) fn build_payload_blobs(files: &[InputFile]) -> Result<Vec<PayloadBlob>, Box<dyn Error>> {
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

    out.extend_from_slice(&PATH_INDEX_MAGIC.to_le_bytes());
    out.extend_from_slice(&PATH_INDEX_VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&parent_oid_for_dir(dir_path));
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 32]);
    out.extend_from_slice(&[0u8; 32]);
    out.extend_from_slice(&PATH_INDEX_SPLIT_THRESHOLD.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&[0u8; 32]);

    for (name, kind) in entries {
        validate_component(name.as_bytes())?;
        out.extend_from_slice(&fnv1a_hash(name.as_bytes()).to_le_bytes());
        out.extend_from_slice(&blake3_hash(child_path(dir_path, name).as_bytes()));
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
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
