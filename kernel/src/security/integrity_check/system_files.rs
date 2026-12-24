// kernel/src/security/integrity_check/system_files.rs
//
// The last link of the chain: firmware -> exo-boot -> kernel -> programs of the root filesystem.
//
// exo-boot hands over the key that verified this kernel. The same key must have signed the list
// of the programs of the system (`exo_verity::system_list`), and a program only runs if its
// content is the one that the list gives for its path. Without a key (GRUB, or
// `secure_boot_required=false`), nothing is checked: the chain is already broken before.

use alloc::vec::Vec;

use exo_verity::system_list::SystemList;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::crypto::ed25519::{ed25519_keypair_from_seed, ed25519_sign};
    use alloc::vec;

    /// Signs like `kernel-signer seal-root`.
    fn signed(body: &[u8], version: u64, seed: u8) -> (Vec<u8>, [u8; 32]) {
        let key = ed25519_keypair_from_seed(&[seed; 32]).expect("key");
        let mut file = body.to_vec();
        file.extend_from_slice(&exo_verity::version::VERSION_MARKER);
        file.extend_from_slice(&version.to_le_bytes());
        let hash = exo_verity::sha512_of(&file);
        let signature = ed25519_sign(&key, &hash).expect("signature");
        let mut footer = vec![0u8; exo_verity::SIG_FOOTER_SIZE];
        footer[..8].copy_from_slice(&exo_verity::SIG_MARKER);
        footer[8..72].copy_from_slice(&signature);
        footer[72..136].copy_from_slice(&hash);
        file.extend_from_slice(&footer);
        (file, key.public_key)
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
        // A signed kernel is not a list of programs.
        let (kernel, key) = signed(b"\x7fELF and the rest of a kernel", 3, 0x31);
        assert_eq!(verify(&kernel, &key, 0), Err(SystemFilesError::Altered));
    }
}
