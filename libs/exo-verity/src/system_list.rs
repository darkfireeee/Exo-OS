//! List of the programs of the system, and of the settings that say what programs may do: which
//! content is allowed under which path.
//!
//! Format: `EXOSYS01`, the number of entries (u32), then for each one the BLAKE3 of the file
//! (32 bytes), the length of its path (u16) and the path. Sorted by path, without duplicates.
//! The list is then signed like a kernel (see `version`).

pub const LIST_MARKER: [u8; 8] = *b"EXOSYS01";
/// Where the list is in the root filesystem.
pub const LIST_PATH: &str = "/etc/exo/system.signed";
/// Folders whose files are programs or libraries.
pub const PROGRAM_FOLDERS: [&str; 5] = ["/bin", "/lib", "/sbin", "/usr/bin", "/usr/lib"];

/// Folders whose files decide what programs may do: network, sandbox, certificates. The other files of
/// `/etc` are preferences, that belong to the user of the machine.
pub const SETTING_FOLDERS: [&str; 4] = ["/etc/exo", "/etc/exo-tls", "/etc/exonet", "/etc/exoshield"];

/// True for a setting that must be in the list. `path` is absolute, without `.` nor `..`.
pub fn is_setting(path: &[u8]) -> bool {
    path != LIST_PATH.as_bytes()
        && SETTING_FOLDERS.iter().any(|folder| {
            path.strip_prefix(folder.as_bytes()).is_some_and(|rest| rest.starts_with(b"/"))
        })
}

#[derive(Clone, Copy, Debug)]
pub struct SystemList<'a> {
    entries: &'a [u8],
}

fn next_entry(bytes: &[u8]) -> Option<(&[u8; 32], &[u8], &[u8])> {
    let (digest, rest) = bytes.split_first_chunk::<32>()?;
    let (length, rest) = rest.split_first_chunk::<2>()?;
    let length = usize::from(u16::from_le_bytes(*length));
    let (path, rest) = rest.split_at_checked(length)?;
    Some((digest, path, rest))
}

impl<'a> SystemList<'a> {
    /// Reads a list whose signature is already checked. `None` if it is not well formed.
    pub fn parse(body: &'a [u8]) -> Option<Self> {
        let rest = body.strip_prefix(&LIST_MARKER)?;
        let (count, entries) = rest.split_first_chunk::<4>()?;
        let mut left = entries;
        let mut previous: &[u8] = b"";
        for _ in 0..u32::from_le_bytes(*count) {
            let (_, path, rest) = next_entry(left)?;
            if path <= previous || !path.starts_with(b"/") {
                return None;
            }
            (previous, left) = (path, rest);
        }
        left.is_empty().then_some(Self { entries })
    }

    fn entries(self) -> impl Iterator<Item = (&'a [u8; 32], &'a [u8])> {
        let mut left = self.entries;
        core::iter::from_fn(move || {
            let (digest, path, rest) = next_entry(left)?;
            left = rest;
            Some((digest, path))
        })
    }

    /// The content that the file at `path` must have.
    pub fn digest_of(self, path: &[u8]) -> Option<&'a [u8; 32]> {
        self.entries().find(|entry| entry.1 == path).map(|entry| entry.0)
    }

    /// True if some program or library of the list has this content.
    pub fn knows(self, digest: &[u8; 32]) -> bool {
        self.entries().any(|entry| entry.0 == digest && !is_setting(entry.1))
    }

    pub fn len(self) -> usize {
        self.entries().count()
    }

    pub fn is_empty(self) -> bool {
        self.entries.is_empty()
    }
}

/// Writes a list, not signed yet. The files may come in any order.
#[cfg(feature = "std")]
pub fn write_list(files: &std::collections::BTreeMap<std::string::String, [u8; 32]>) -> std::vec::Vec<u8> {
    let mut out = LIST_MARKER.to_vec();
    out.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for (path, digest) in files {
        out.extend_from_slice(digest);
        out.extend_from_slice(&(path.len() as u16).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
    }
    out
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::version::{open_signed, with_version};
    use crate::{public_key_from_seed, sign_image, KernelVerdict};

    fn list() -> std::vec::Vec<u8> {
        let files = [("/sbin/init", [1; 32]), ("/bin/sh", [2; 32]), ("/lib/ld.so", [3; 32])];
        write_list(&files.iter().map(|(path, digest)| (std::string::String::from(*path), *digest)).collect())
    }

    #[test]
    fn a_program_is_only_allowed_where_it_belongs() {
        let body = list();
        let list = SystemList::parse(&body).unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list.digest_of(b"/sbin/init"), Some(&[1; 32]));
        assert_eq!(list.digest_of(b"/sbin/other"), None);
        assert!(list.knows(&[2; 32]) && !list.knows(&[4; 32]));
    }

    #[test]
    fn a_setting_is_never_a_program() {
        let files = [("/etc/exoshield/a.policy", [1; 32]), ("/sbin/init", [2; 32])];
        let body = write_list(&files.iter().map(|(path, digest)| (std::string::String::from(*path), *digest)).collect());
        let list = SystemList::parse(&body).unwrap();
        assert!(list.knows(&[2; 32]) && !list.knows(&[1; 32]));
        assert_eq!(list.digest_of(b"/etc/exoshield/a.policy"), Some(&[1; 32]));

        for path in ["/etc/exo/a", "/etc/exonet/pacts.signed", "/etc/exoshield/a/b", "/etc/exo-tls/roots.signed"] {
            assert!(is_setting(path.as_bytes()), "{path}");
        }
        for path in [LIST_PATH, "/etc/exo", "/etc/exonet2/a", "/etc/exo-desktop/a", "/etc/network.conf", "/bin/etc/exo/a", ""] {
            assert!(!is_setting(path.as_bytes()), "{path}");
        }
    }

    #[test]
    fn a_damaged_list_is_refused_and_never_read_out_of_bounds() {
        let body = list();
        for end in 0..body.len() {
            assert!(SystemList::parse(&body[..end]).is_none(), "cut at {end}");
        }
        let mut longer = body.clone();
        longer.push(0);
        assert!(SystemList::parse(&longer).is_none());
        // Any single byte changed: refused, or read without a panic.
        for at in 0..body.len() {
            let mut damaged = body.clone();
            damaged[at] ^= 0x81;
            if let Some(list) = SystemList::parse(&damaged) {
                let _ = (list.len(), list.knows(&[1; 32]), list.digest_of(b"/bin/sh"));
            }
        }
        // The same path twice: which one counts would be a matter of chance.
        let mut twice = LIST_MARKER.to_vec();
        twice.extend_from_slice(&2u32.to_le_bytes());
        for digest in [[1u8; 32], [2; 32]] {
            twice.extend_from_slice(&digest);
            twice.extend_from_slice(&2u16.to_le_bytes());
            twice.extend_from_slice(b"/a");
        }
        assert!(SystemList::parse(&twice).is_none());
    }

    #[test]
    fn the_version_is_covered_by_the_signature() {
        let seed = [0x42; 32];
        let key = public_key_from_seed(&seed);
        let signed = sign_image(&with_version(&list(), 7), &seed).unwrap();
        assert_eq!(open_signed(&signed, &key), Ok((&list()[..], 7)));
        let mut newer = signed.clone();
        let version = signed.len() - crate::SIG_FOOTER_SIZE - 8;
        newer[version] = 9;
        assert_eq!(open_signed(&newer, &key), Err(KernelVerdict::Tampered));
        // Signed again with another version: the old one does not pile up.
        assert_eq!(with_version(&with_version(&list(), 7), 8), with_version(&list(), 8));
        // An old file without a version is the oldest of all.
        assert_eq!(open_signed(&sign_image(&list(), &seed).unwrap(), &key), Ok((&list()[..], 0)));
    }
}
