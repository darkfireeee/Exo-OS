//! The identifier that a path has when there is no tree of names: the key of a program before the file system is ready.

use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

const EXOFS_PATH_MAX: usize = 4_096;
const EXOFS_NAME_MAX: usize = 255;

/// Components of a parsed path.
struct PathComponents<'a> {
    parts: [&'a [u8]; 64],
    count: usize,
    absolute: bool,
}

impl<'a> PathComponents<'a> {
    /// Splits `path` into `/`-separated components.
    /// RECUR-01: while only.
    fn parse(path: &'a [u8]) -> ExofsResult<Self> {
        if path.is_empty() {
            return Err(ExofsError::InvalidPathComponent);
        }
        let mut parts = [b"" as &[u8]; 64];
        let mut count = 0usize;
        let absolute = path[0] == b'/';

        let mut start = 0usize;
        let len = path.len();

        while start < len {
            // Skip consecutive slashes.
            while start < len && path[start] == b'/' {
                start = start.wrapping_add(1);
            }
            if start >= len {
                break;
            }

            let end_start = start;
            while start < len && path[start] != b'/' {
                start = start.wrapping_add(1);
            }
            let component = &path[end_start..start];
            if component.is_empty() {
                continue;
            }
            if component.len() > EXOFS_NAME_MAX {
                return Err(ExofsError::PathTooLong);
            }
            // Skip `.`
            if component == b"." {
                continue;
            }
            if count >= 64 {
                return Err(ExofsError::PathTooLong);
            }
            parts[count] = component;
            count = count.wrapping_add(1);
        }
        Ok(Self {
            parts,
            count,
            absolute,
        })
    }
}

/// Normalized path (without double slashes nor `.`), key of a blob when there is no tree
/// of names yet.
fn canonical_path(path_bytes: &[u8]) -> ExofsResult<Vec<u8>> {
    let comps = PathComponents::parse(path_bytes)?;
    if comps.count == 0 && !comps.absolute {
        return Err(ExofsError::InvalidPathComponent);
    }

    // Build the normalized canonical path (without double slashes).
    // RECUR-01: while. RULE 10: the path buffer stays on the heap; this
    // function is also called from execve(), so the kernel stack must not
    // carry PATH_MAX on every resolution.
    let mut canonical: Vec<u8> = Vec::new();
    canonical
        .try_reserve(EXOFS_PATH_MAX)
        .map_err(|_| ExofsError::NoMemory)?;

    if comps.absolute {
        canonical.push(b'/');
    }

    let mut ci = 0usize;
    while ci < comps.count {
        let part = comps.parts[ci];
        // Check: `..` component — do not traverse upward (security).
        if part == b".." {
            return Err(ExofsError::InvalidPathComponent);
        }
        let plen = part.len();
        if canonical.len().saturating_add(plen).saturating_add(1) >= EXOFS_PATH_MAX {
            return Err(ExofsError::PathTooLong);
        }
        // Copy the component (RECUR-01: while).
        let mut pi = 0usize;
        while pi < plen {
            canonical.push(part[pi]);
            pi = pi.wrapping_add(1);
        }
        if ci.wrapping_add(1) < comps.count {
            canonical.push(b'/');
        }
        ci = ci.wrapping_add(1);
    }

    Ok(canonical)
}

/// Blob derived from the path alone. Only for the programs of the system image, when the
/// tree of names cannot be read; a file that was moved has another blob.
pub(crate) fn blob_from_path_alone(path_bytes: &[u8]) -> ExofsResult<BlobId> {
    canonical_path(path_bytes).map(|path| BlobId::from_bytes_blake3(&path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_split_into_names() {
        for (path, is_absolute, names) in [
            (&b"/foo/bar/baz"[..], true, &[&b"foo"[..], b"bar", b"baz"][..]),
            (b"hello/world", false, &[b"hello", b"world"]),
            (b"//foo//bar", true, &[b"foo", b"bar"]),
            (b"/foo/./bar", true, &[b"foo", b"bar"]),
        ] {
            let found = PathComponents::parse(path).unwrap();
            assert_eq!((found.absolute, &found.parts[..found.count]), (is_absolute, names));
        }
        assert!(PathComponents::parse(b"").is_err());
    }

    /// One path, one key, however it is written.
    #[test]
    fn a_path_alone_gives_one_key() {
        let key = |path: &[u8]| blob_from_path_alone(path).unwrap();
        assert_eq!(key(b"/data/file"), key(b"//data/./file"));
        assert_ne!(key(b"/data/file"), key(b"/data/other"));
        assert_ne!(key(b"/data/file"), key(b"data/file"));
        assert_ne!(key(b"/data/file"), BlobId([0; 32]));
    }

    #[test]
    fn no_way_up_and_no_endless_name() {
        assert!(blob_from_path_alone(b"/foo/../bar").is_err());
        assert!(blob_from_path_alone(&[b"/", &[b'a'; EXOFS_NAME_MAX][..]].concat()).is_ok());
        assert!(blob_from_path_alone(&[b"/", &[b'a'; EXOFS_NAME_MAX + 1][..]].concat()).is_err());
        assert!(blob_from_path_alone(&b"/a".repeat(65)).is_err());
    }
}
