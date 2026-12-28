// kernel/src/security/integrity_check/system_files.rs
//
// The last link of the chain: firmware -> exo-boot -> kernel -> programs of the root filesystem.
//
// exo-boot hands over the key that verified this kernel. The same key must have signed the list
// of the programs of the system (`exo_verity::system_list`), and a program only runs if its
// content is the one that the list gives for its path. The settings that say what programs may do
// are in the list too: another content is not read.
//
// GRUB checks nothing and gives no key. The kernel then uses the one that it was built with, if the
// builder has the private key: the disk is checked, but not the kernel itself. Without any key
// (`secure_boot_required=false`, or a build without the private key), nothing is checked.

use alloc::vec::Vec;

use exo_verity::system_list::{is_setting, SystemList};
use exo_verity::version::open_signed;
use spin::Once;

/// Key and security version handed over by exo-boot.
static BOOT_KEY: Once<([u8; 32], u64)> = Once::new();
/// The list, once verified. Never changes.
static LIST: Once<Vec<u8>> = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemFilesError {
    /// No list on the disk, or without a signature.
    NotSigned,
    /// Damaged, or signed with another key.
    Altered,
    /// Signed before the oldest version that this kernel accepts.
    TooOld,
    NoMemory,
}

/// Records what exo-boot says. Called once, while reading BootInfo.
pub fn record_boot_key(key: [u8; 32], security_version: u64) {
    if key != [0; 32] {
        BOOT_KEY.call_once(|| (key, security_version));
    }
}

/// What this kernel was built with: `kernel-signer system-key`, or nothing.
const BUILT_WITH: Option<&str> = option_env!("EXO_SYSTEM_KEY");

/// Reads 64 hexadecimal digits, a colon, and the oldest security version accepted.
fn built_in_key(text: &str) -> Option<([u8; 32], u64)> {
    let (digits, version) = text.split_once(':')?;
    let mut key = [0; 32];
    if digits.len() != 64 {
        return None;
    }
    for (byte, digits) in key.iter_mut().zip(digits.as_bytes().chunks_exact(2)) {
        *byte = u8::from_str_radix(core::str::from_utf8(digits).ok()?, 16).ok()?;
    }
    Some((key, version.parse().ok()?))
}

/// To be called before the first program. Does nothing if exo-boot has given its key.
pub fn use_built_in_key() {
    if let Some((key, version)) = BUILT_WITH.and_then(built_in_key) {
        record_boot_key(key, version);
    }
}

/// True if only the programs of the signed list may run.
pub fn are_checked() -> bool {
    BOOT_KEY.get().is_some()
}

/// The entries of a signed list, if it is good for this kernel.
fn verify<'a>(file: &'a [u8], key: &[u8; 32], minimum: u64) -> Result<&'a [u8], SystemFilesError> {
    let (body, version) = open_signed(file, key).map_err(|verdict| {
        if verdict.is_tampered() { SystemFilesError::Altered } else { SystemFilesError::NotSigned }
    })?;
    if version < minimum {
        return Err(SystemFilesError::TooOld);
    }
    SystemList::parse(body).map(|_| body).ok_or(SystemFilesError::Altered)
}

/// Reads and verifies the list, before the first program starts. Returns the number of
/// programs, or `None` if nothing has to be checked.
pub fn load(read: impl FnOnce() -> Option<Vec<u8>>) -> Result<Option<usize>, SystemFilesError> {
    let Some((key, minimum)) = BOOT_KEY.get() else { return Ok(None) };
    let file = read().ok_or(SystemFilesError::NotSigned)?;
    let entries = verify(&file, key, *minimum)?;
    let mut kept = Vec::new();
    kept.try_reserve_exact(entries.len()).map_err(|_| SystemFilesError::NoMemory)?;
    kept.extend_from_slice(entries);
    let kept = LIST.call_once(|| kept);
    Ok(SystemList::parse(kept).map(SystemList::len))
}

fn list() -> Option<SystemList<'static>> {
    LIST.get().and_then(|bytes| SystemList::parse(bytes))
}

/// True if a program with this content may run under this path.
pub fn may_run(path: &[u8], digest: &[u8; 32]) -> bool {
    !are_checked() || list().and_then(|list| list.digest_of(path)) == Some(digest)
}

/// True if this content is one of the programs or libraries of the system.
pub fn is_known(digest: &[u8; 32]) -> bool {
    !are_checked() || list().is_some_and(|list| list.knows(digest))
}

/// True if [`may_read`] looks at the content of what is at `path`.
pub fn is_checked(path: &[u8]) -> bool {
    are_checked() && is_setting(path)
}

/// True if the setting at `path` may be read with this content. `path` is absolute and normalized.
pub fn may_read(path: &[u8], content: impl FnOnce() -> Option<Vec<u8>>) -> bool {
    if !is_checked(path) {
        return true;
    }
    let Some(expected) = list().and_then(|list| list.digest_of(path)) else { return false };
    content().is_some_and(|content| crate::fs::exofs::core::blob_id::blake3_hash(&content) == *expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use ed25519_dalek::{Signer, SigningKey};

    /// Signs like `kernel-signer seal-root`.
    fn signed(body: &[u8], version: u64, seed: u8) -> (Vec<u8>, [u8; 32]) {
        let key = SigningKey::from_bytes(&[seed; 32]);
        let mut file = body.to_vec();
        file.extend_from_slice(&exo_verity::version::VERSION_MARKER);
        file.extend_from_slice(&version.to_le_bytes());
        let hash = exo_verity::sha512_of(&file);
        let signature = key.sign(&hash).to_bytes();
        let mut footer = vec![0u8; exo_verity::SIG_FOOTER_SIZE];
        footer[..8].copy_from_slice(&exo_verity::SIG_MARKER);
        footer[8..72].copy_from_slice(&signature);
        footer[72..136].copy_from_slice(&hash);
        file.extend_from_slice(&footer);
        (file, key.verifying_key().to_bytes())
    }

    fn body() -> Vec<u8> {
        let mut body = b"EXOSYS01\x01\0\0\0".to_vec();
        body.extend_from_slice(&[7; 32]);
        body.extend_from_slice(b"\x0a\0/sbin/init");
        body
    }

    #[test]
    fn only_a_recent_list_signed_with_the_right_key_is_accepted() {
        let (file, key) = signed(&body(), 3, 0x31);
        assert_eq!(verify(&file, &key, 3), Ok(&body()[..]));
        assert_eq!(verify(&file, &key, 4), Err(SystemFilesError::TooOld));
        let (_, other) = signed(&body(), 3, 0x32);
        assert_eq!(verify(&file, &other, 0), Err(SystemFilesError::Altered));
        for at in 0..file.len() - exo_verity::SIG_FOOTER_SIZE {
            let mut altered = file.clone();
            altered[at] ^= 1;
            assert_eq!(verify(&altered, &key, 0), Err(SystemFilesError::Altered), "byte {at}");
        }
        assert_eq!(verify(&file[..file.len() - 1], &key, 0), Err(SystemFilesError::NotSigned));
        assert_eq!(verify(b"", &key, 0), Err(SystemFilesError::NotSigned));
        let hex = alloc::format!("{}:7", key.iter().map(|byte| alloc::format!("{byte:02x}")).collect::<alloc::string::String>());
        assert_eq!(built_in_key(&hex), Some((key, 7)));
        for bad in ["", ":7", &hex[1..], &hex[..64], &hex[..65], &hex.replace(':', "g")] {
            assert_eq!(built_in_key(bad), None, "{bad}");
        }
        // A signed kernel is not a list of programs.
        let (kernel, key) = signed(b"\x7fELF and the rest of a kernel", 3, 0x31);
        assert_eq!(verify(&kernel, &key, 0), Err(SystemFilesError::Altered));
    }
}
