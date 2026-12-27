mod disk;
mod encryption;
mod options;
#[cfg(test)]
mod tests;
mod tree;

use std::error::Error;
use std::fs::{self, File};
use std::path::Path;
use disk::{DEVICE_BLOCK_SIZE, write_object_catalog, write_payload_blobs, write_superblocks};
use encryption::{encrypt_image, new_volume_key};
use options::{MIN_DISK_SIZE, parse_args};
use tree::{build_payload_blobs, collect_files};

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

fn create_image(path: &Path) -> std::io::Result<File> {
    File::options().read(true).write(true).create(true).truncate(true).open(path)
}
