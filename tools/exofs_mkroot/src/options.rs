//! What the command line asks for.

use std::error::Error;
use std::fs;
use std::path::PathBuf;

pub(super) const MIN_DISK_SIZE: u64 = 16 * 1024 * 1024;
pub(super) const DEFAULT_VOLUME_NAME: &[u8] = b"ExoOS-root";

#[derive(Clone)]
pub(super) struct InputFile {
    pub(super) image_path: String,
    pub(super) host_path: PathBuf,
    pub(super) is_folder: bool,
}

pub(super) struct Args {
    pub(super) image: PathBuf,
    pub(super) root: PathBuf,
    pub(super) size: u64,
    /// The disk is encrypted, and this opens it.
    pub(super) password: Option<Vec<u8>>,
}

pub(super) fn parse_args() -> Result<Args, Box<dyn Error>> {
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
