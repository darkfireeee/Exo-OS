//! What a symbolic link may hold, and how many are followed in one path. The target of a link is its content.

/// Maximum depth of followed symlinks before loop detection.
pub const SYMLINK_MAX_DEPTH: usize = 40;
/// Maximum length of a symlink target.
pub const SYMLINK_TARGET_MAX: usize = 4096;

/// Checks whether `raw` is a valid symlink target.
pub fn is_valid_symlink_target(raw: &[u8]) -> bool {
    !raw.is_empty() && raw.len() <= SYMLINK_TARGET_MAX && !raw.contains(&0u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_is_a_name() {
        assert!(is_valid_symlink_target(b"../bin/sh"));
        assert!(!is_valid_symlink_target(b""));
        assert!(!is_valid_symlink_target(b"a\0b"));
        assert!(!is_valid_symlink_target(&[b'a'; SYMLINK_TARGET_MAX + 1]));
    }
}
