//! kernel-signer — key generation + signing for the Exo-OS kernel ELF.
//!
//! Subcommands:
//!   keygen [--force] [--seed P] [--pubkey-rs P] [--pubkey-const NAME]
//!       Generates an Ed25519 keypair. Private → `.secrets/kernel_signing.seed`
//!       (0600, gitignored). Public → Rust file embedded by the bootloader.
//!       Refuses to overwrite an existing seed without `--force`.
//!   sign <kernel.elf> [--seed P] [--security-version N]
//!       Signs the ELF (EXOSIG01 footer = Ed25519 over SHA-512 of the body). Idempotent
//!       (strips any existing footer before re-signing). The security version, 0 by default, is
//!       covered by the signature: exo-boot refuses a kernel older than one it has started.
//!   seal-root <folder> [--seed P] [--security-version N]
//!       Writes the signed list of the programs and settings of a root filesystem in `/etc/exo/system.signed`.
//!       A kernel started by exo-boot runs nothing else.
//!   verify <kernel.elf> [--seed P | --pubkey-rs P]
//!       Verifies the ELF using the key derived from the seed, or the public key embedded in the
//!       bootloader (no private key needed). Exit code ≠ 0 if not `Verified` (useful in CI).
//!
//! Everything goes through the SHARED `exo-verity` crate → the signer and
//! verifier (bootloader) use the EXACT same format and logic: no divergence
//! possible.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::exit;

use exo_verity::system_list::{write_list, LIST_PATH, PROGRAM_FOLDERS, SETTING_FOLDERS};
use exo_verity::version::{split_version, with_version};
use exo_verity::{
    key_is_usable, public_key_from_seed, sign_image, verify_image, KernelVerdict, SIG_FOOTER_SIZE,
    SIG_MARKER,
};

const DEFAULT_SEED_PATH: &str = ".secrets/kernel_signing.seed";
const DEFAULT_PUBKEY_RS: &str = "exo-boot/src/kernel_loader/signing_key.rs";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("");
    let rest = &args[args.len().min(2)..];
    let code = match cmd {
        "keygen" => cmd_keygen(rest),
        "sign" => cmd_sign(rest),
        "seal-root" => cmd_seal_root(rest),
        "system-key" => cmd_system_key(rest),
        "verify" => cmd_verify(rest),
        _ => {
            usage();
            2
        }
    };
    exit(code);
}

fn usage() {
    eprintln!(
        "kernel-signer — signature de l'ELF kernel Exo-OS (Ed25519, exo-verity)\n\
         \n\
         Usage:\n\
         \x20 kernel-signer keygen [--force] [--seed P] [--pubkey-rs P] [--pubkey-const NAME]\n\
         \x20 kernel-signer sign   <kernel.elf> [--seed P] [--security-version N]\n\
         \x20 kernel-signer seal-root <dossier racine> [--seed P] [--security-version N]\n\
         \x20 kernel-signer system-key [--seed P] [--security-version N]\n\
         \x20 kernel-signer verify <kernel.elf> [--seed P | --pubkey-rs P]\n"
    );
}

/// Retrieves the value of a `--name value` option from `args`.
fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

/// First positional argument (neither starting with `--` nor an option value).
fn positional(args: &[String]) -> Option<&str> {
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a.starts_with("--") {
            // all options in this tool take a value (except --force)
            if a != "--force" {
                skip_next = true;
            }
            continue;
        }
        return Some(a);
    }
    None
}

// ─── keygen ───────────────────────────────────────────────────────────────────

fn cmd_keygen(args: &[String]) -> i32 {
    let seed_path = opt(args, "--seed").unwrap_or(DEFAULT_SEED_PATH);
    let pubkey_rs = opt(args, "--pubkey-rs").unwrap_or(DEFAULT_PUBKEY_RS);
    let force = has_flag(args, "--force");
    // `--pubkey-const` lets other signed artefacts (e.g. the TLS root store) reuse
    // this tool with their own constant; the default keeps the kernel layout.
    let pubkey_const = opt(args, "--pubkey-const").unwrap_or("KERNEL_SIGNING_PUBLIC_KEY");
    if pubkey_const.is_empty()
        || !pubkey_const
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        eprintln!("refus : --pubkey-const doit être un identifiant SCREAMING_CASE");
        return 2;
    }

    if Path::new(seed_path).exists() && !force {
        eprintln!(
            "refus : la graine '{}' existe déjà (utilisez --force pour la remplacer — \
             ATTENTION : invalide toutes les images déjà signées).",
            seed_path
        );
        return 1;
    }

    // Generate a usable seed (safety loop — collision with a test vector
    // is astronomically unlikely, yet we guarantee the invariant).
    let mut seed = [0u8; 32];
    loop {
        if let Err(e) = getrandom::getrandom(&mut seed) {
            eprintln!("échec getrandom : {e}");
            return 1;
        }
        if key_is_usable(&public_key_from_seed(&seed)) {
            break;
        }
    }
    let pubkey = public_key_from_seed(&seed);

    // Write the private seed (create parent directory, permissions 0600).
    if let Some(parent) = Path::new(seed_path).parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            eprintln!("création de '{}' impossible : {e}", parent.display());
            return 1;
        }
    }
    if let Err(e) = fs::write(seed_path, seed) {
        eprintln!("écriture de la graine '{}' impossible : {e}", seed_path);
        return 1;
    }
    restrict_permissions(seed_path);

    // Write the public key Rust file embedded by the bootloader.
    let rs = if pubkey_const == "KERNEL_SIGNING_PUBLIC_KEY" {
        render_pubkey_rs(&pubkey)
    } else {
        render_named_pubkey_rs(&pubkey, pubkey_const, seed_path)
    };
    if let Err(e) = fs::write(pubkey_rs, rs) {
        eprintln!("écriture de la clé publique '{}' impossible : {e}", pubkey_rs);
        return 1;
    }

    println!("clé générée :");
    println!("  privée  : {seed_path} (0600, gitignored — NE JAMAIS committer)");
    println!("  publique: {pubkey_rs}");
    println!("  pubkey  : {}", hex(&pubkey));
    0
}

fn render_pubkey_rs(pubkey: &[u8; 32]) -> String {
    let mut body = String::new();
    for (i, b) in pubkey.iter().enumerate() {
        if i % 8 == 0 {
            body.push_str("\n    ");
        } else {
            body.push(' ');
        }
        body.push_str(&format!("0x{:02x},", b));
    }
    format!(
        "//! signing_key.rs — GÉNÉRÉ par `tools/kernel_signer` (keygen). NE PAS ÉDITER.\n\
         //!\n\
         //! Clé PUBLIQUE Ed25519 de vérification du kernel, embarquée dans le\n\
         //! bootloader et consommée par `exo-verity::verify_image`. La clé PRIVÉE\n\
         //! correspondante est dans `.secrets/kernel_signing.seed` (gitignored).\n\
         //! Régénérer : `cargo run -p exo-kernel-signer -- keygen --force`.\n\
         \n\
         /// Clé publique de signature kernel (32 octets, Ed25519).\n\
         pub const KERNEL_SIGNING_PUBLIC_KEY: [u8; 32] = [{body}\n];\n"
    )
}

/// Public key file for a non-kernel artefact signed with this tool.
fn render_named_pubkey_rs(pubkey: &[u8; 32], name: &str, seed_path: &str) -> String {
    let mut body = String::new();
    for (i, b) in pubkey.iter().enumerate() {
        if i % 8 == 0 {
            body.push_str("\n    ");
        } else {
            body.push(' ');
        }
        body.push_str(&format!("0x{:02x},", b));
    }
    format!(
        "//! GÉNÉRÉ par `tools/kernel_signer` (keygen --pubkey-const {name}). NE PAS ÉDITER.\n\
         //!\n\
         //! Clé PUBLIQUE Ed25519 vérifiée avec `exo-verity::verify_image`. La clé PRIVÉE\n\
         //! correspondante est dans `{seed_path}` (gitignored, jamais committée).\n\
         \n\
         /// Clé publique Ed25519 (32 octets).\n\
         pub const {name}: [u8; 32] = [{body}\n];\n"
    )
}

// ─── sign ───────────────────────────────────────────────────────────────────

fn cmd_sign(args: &[String]) -> i32 {
    let Some(elf_path) = positional(args) else {
        eprintln!("sign : chemin de l'ELF kernel manquant");
        return 2;
    };
    let seed_path = opt(args, "--seed").unwrap_or(DEFAULT_SEED_PATH);

    let seed = match read_seed(seed_path) {
        Ok(s) => s,
        Err(c) => return c,
    };
    let elf = match fs::read(elf_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("lecture de '{}' impossible : {e}", elf_path);
            return 1;
        }
    };

    let version = match security_version(args) {
        Ok(version) => version,
        Err(code) => return code,
    };
    // Idempotency: strip any existing EXOSIG01 footer before re-signing. The files of the other
    // tools (network policy, certificates) have no version, and must stay as they are.
    let body = strip_existing_footer(&elf);
    let body = match version {
        Some(version) => with_version(body, version),
        None => split_version(body).0.to_vec(),
    };

    match sign_image(&body, &seed) {
        Ok(signed) => {
            if let Err(e) = fs::write(elf_path, &signed) {
                eprintln!("écriture de '{}' impossible : {e}", elf_path);
                return 1;
            }
            println!(
                "signé : {} ({} octets corps + {} footer)",
                elf_path,
                body.len(),
                SIG_FOOTER_SIZE
            );
            0
        }
        Err(e) => {
            eprintln!("signature impossible : {e:?}");
            1
        }
    }
}

/// Value of `--security-version`, if there is one.
fn security_version(args: &[String]) -> Result<Option<u64>, i32> {
    let Some(text) = opt(args, "--security-version") else { return Ok(None) };
    text.parse().map(Some).map_err(|_| {
        eprintln!("--security-version : un nombre est attendu, pas '{text}'");
        2
    })
}

// ─── seal-root ──────────────────────────────────────────────────────────────

fn cmd_seal_root(args: &[String]) -> i32 {
    let Some(root) = positional(args) else {
        eprintln!("seal-root : dossier racine manquant");
        return 2;
    };
    match seal_root(Path::new(root), args) {
        Ok(count) => {
            println!("signé : {root}{LIST_PATH} ({count} fichiers)");
            0
        }
        Err(code) => code,
    }
}

fn seal_root(root: &Path, args: &[String]) -> Result<usize, i32> {
    let failed = |what: &Path, e: std::io::Error| {
        eprintln!("'{}' : {e}", what.display());
        1
    };
    let seed = read_seed(opt(args, "--seed").unwrap_or(DEFAULT_SEED_PATH))?;
    let version = security_version(args)?.unwrap_or(0);
    let mut files = BTreeMap::new();
    for folder in PROGRAM_FOLDERS.into_iter().chain(SETTING_FOLDERS) {
        let mut left = vec![folder.to_string()];
        while let Some(path) = left.pop() {
            let host = root.join(&path[1..]);
            let entries = match fs::read_dir(&host) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(failed(&host, e)),
            };
            for entry in entries {
                let entry = entry.map_err(|e| failed(&host, e))?;
                let child = format!("{path}/{}", entry.file_name().to_string_lossy());
                if entry.file_type().map_err(|e| failed(&host, e))?.is_dir() {
                    left.push(child);
                } else if child != LIST_PATH {
                    let content = fs::read(entry.path()).map_err(|e| failed(&entry.path(), e))?;
                    files.insert(child, *blake3::hash(&content).as_bytes());
                }
            }
        }
    }
    if files.is_empty() {
        eprintln!("'{}' : aucun fichier à signer", root.display());
        return Err(1);
    }
    let signed = sign_image(&with_version(&write_list(&files), version), &seed).map_err(|e| {
        eprintln!("signature impossible : {e:?}");
        1
    })?;
    let out = root.join(&LIST_PATH[1..]);
    if let Some(folder) = out.parent() {
        fs::create_dir_all(folder).map_err(|e| failed(folder, e))?;
    }
    fs::write(&out, signed).map_err(|e| failed(&out, e))?;
    Ok(files.len())
}

/// What a kernel is built with to check the disk by itself (`EXO_SYSTEM_KEY`): public key, version.
fn cmd_system_key(args: &[String]) -> i32 {
    let seed = read_seed(opt(args, "--seed").unwrap_or(DEFAULT_SEED_PATH));
    match (seed, security_version(args)) {
        (Ok(seed), Ok(version)) => {
            println!("{}:{}", hex(&public_key_from_seed(&seed)), version.unwrap_or(0));
            0
        }
        (Err(code), _) | (_, Err(code)) => code,
    }
}

// ─── verify ─────────────────────────────────────────────────────────────────

fn cmd_verify(args: &[String]) -> i32 {
    let Some(elf_path) = positional(args) else {
        eprintln!("verify : chemin de l'ELF kernel manquant");
        return 2;
    };
    let pubkey = match opt(args, "--pubkey-rs") {
        Some(path) => read_pubkey_rs(path),
        None => read_seed(opt(args, "--seed").unwrap_or(DEFAULT_SEED_PATH))
            .map(|seed| public_key_from_seed(&seed)),
    };
    let pubkey = match pubkey {
        Ok(key) => key,
        Err(code) => return code,
    };
    let elf = match fs::read(elf_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("lecture de '{}' impossible : {e}", elf_path);
            return 1;
        }
    };
    let verdict = verify_image(&elf, &pubkey);
    println!("{} : {}", elf_path, verdict.as_str());
    if verdict == KernelVerdict::Verified {
        0
    } else {
        1
    }
}

// ─── helpers ──────────────────────────────────────────────────────────────────

fn read_seed(path: &str) -> Result<[u8; 32], i32> {
    let bytes = fs::read(path).map_err(|e| {
        eprintln!(
            "graine '{}' introuvable : {e}\n  → générez-la : cargo run -p exo-kernel-signer -- keygen",
            path
        );
        1
    })?;
    if bytes.len() != 32 {
        eprintln!("graine '{}' invalide : {} octets (32 attendus)", path, bytes.len());
        return Err(1);
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&bytes);
    Ok(seed)
}

/// Reads back the public key written by `render_pubkey_rs`.
fn read_pubkey_rs(path: &str) -> Result<[u8; 32], i32> {
    let source = fs::read_to_string(path).map_err(|e| {
        eprintln!("clé publique '{path}' illisible : {e}");
        1
    })?;
    parse_pubkey_rs(&source).ok_or_else(|| {
        eprintln!("clé publique '{path}' : 32 octets attendus");
        1
    })
}

fn parse_pubkey_rs(source: &str) -> Option<[u8; 32]> {
    let (_, value) = source.split_once("KERNEL_SIGNING_PUBLIC_KEY: [u8; 32] = [")?;
    let (value, _) = value.split_once(']')?;
    let bytes: Option<Vec<u8>> = value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| u8::from_str_radix(item.strip_prefix("0x")?, 16).ok())
        .collect();
    bytes?.try_into().ok()
}

fn strip_existing_footer(elf: &[u8]) -> &[u8] {
    if elf.len() >= SIG_FOOTER_SIZE {
        let start = elf.len() - SIG_FOOTER_SIZE;
        let mut marker = [0u8; 8];
        marker.copy_from_slice(&elf[start..start + 8]);
        if marker == SIG_MARKER {
            return &elf[..start];
        }
    }
    elf
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

#[cfg(unix)]
fn restrict_permissions(path: &str) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &str) {
    // Non-Unix host: no POSIX chmod. Protection relies on .gitignore.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_key_file_is_read_back() {
        let key: [u8; 32] = core::array::from_fn(|i| i as u8 * 7);
        assert_eq!(parse_pubkey_rs(&render_pubkey_rs(&key)), Some(key));
        assert!(parse_pubkey_rs(include_str!("../../../exo-boot/src/kernel_loader/signing_key.rs")).is_some());
    }

    #[test]
    fn incomplete_public_key_is_refused() {
        assert_eq!(parse_pubkey_rs("KERNEL_SIGNING_PUBLIC_KEY: [u8; 32] = [0x01, 0x02];"), None);
        assert_eq!(parse_pubkey_rs(""), None);
    }
}
