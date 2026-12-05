// libs/exo-types/src/fixed_string.rs
//
// File    : libs/exo_types/src/fixed_string.rs
// Role    : FixedString<N>, ServiceName, PathBuf — GI-01 Step 6.
//
// INVARIANTS:
//   - IPC-02 : Fixed size, Sized, Copy — usable in Ring 1 protocol.rs.
//   - CORR-30: len stored as u32 (not usize) for stable cross-arch ABI.
//   - FixedString<N> replaces all &str / String in IPC messages.
//
// SOURCE OF TRUTH:
//   ExoOS_Arborescence_V3.md §2 (libs/exo-types/), GI-01_Types_TCB_SSR.md §6,
//   ExoOS_Corrections_01 CORR-30

/// Fixed-length UTF-8 string — `no_std` safe, `Copy`, `Sized`.
///
/// **N** = maximum capacity in bytes.
///
/// **CORR-30**: `len` is a `u32` (not `usize`) for stable ABI.
/// Total struct size is `N + 4` bytes rounded up to alignment.
///
/// # Usage in IPC protocols
/// ```ignore
/// pub struct OpenRequest {
///     pub path:  PathBuf,    // FixedString<512>
///     pub flags: u32,
/// }
/// ```
///
/// ❌ FORBIDDEN in Ring 1 `protocol.rs`:
///   `&str`, `String`, `Vec<u8>`, `Box<str>`
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FixedString<const N: usize> {
    /// UTF-8 data — only `bytes[0..len]` are valid.
    pub bytes: [u8; N],
    /// Length in bytes (u32 for stable ABI — CORR-30).
    pub len: u32,
}

impl<const N: usize> FixedString<N> {
    /// Empty string.
    pub const EMPTY: Self = Self {
        bytes: [0u8; N],
        len: 0,
    };

    /// Constructs from a UTF-8 byte slice.
    ///
    /// Silently truncates if `data.len() > N`.
    pub fn from_bytes(data: &[u8]) -> Self {
        let copy_len = data.len().min(N);
        let mut s = Self::EMPTY;
        s.bytes[..copy_len].copy_from_slice(&data[..copy_len]);
        s.len = copy_len as u32;
        s
    }

    /// Constructs from a `&str` literal (compile-time if possible).
    pub fn from_str(s: &str) -> Self {
        Self::from_bytes(s.as_bytes())
    }

    /// Returns the valid byte slice (bounded to N to resist forged IPC payloads).
    #[inline(always)]
    pub fn as_bytes(&self) -> &[u8] {
        let valid_len = (self.len as usize).min(N);
        &self.bytes[..valid_len]
    }

    /// Attempts to convert to a UTF-8 `&str`.
    pub fn as_str(&self) -> Result<&str, core::str::Utf8Error> {
        core::str::from_utf8(self.as_bytes())
    }

    /// Length in bytes (bounded to N).
    #[inline(always)]
    pub fn len(&self) -> usize {
        (self.len as usize).min(N)
    }

    /// True if the string is empty.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Maximum capacity.
    #[inline(always)]
    pub const fn capacity() -> usize {
        N
    }

    /// Equality with a byte slice.
    pub fn eq_bytes(&self, other: &[u8]) -> bool {
        self.as_bytes() == other
    }
}

impl<const N: usize> PartialEq for FixedString<N> {
    fn eq(&self, other: &Self) -> bool {
        let l1 = (self.len as usize).min(N);
        let l2 = (other.len as usize).min(N);
        l1 == l2 && self.bytes[..l1] == other.bytes[..l2]
    }
}

impl<const N: usize> Eq for FixedString<N> {}

impl<const N: usize> Default for FixedString<N> {
    fn default() -> Self {
        Self::EMPTY
    }
}

// ─── Canonical aliases ────────────────────────────────────────────────────────

/// IPC service name — 64 bytes + 4B len = 68B total.
///
/// Used in `Register { name: ServiceName, cap: CapToken }`.
pub type ServiceName = FixedString<{ crate::constants::SERVICE_NAME_LEN }>;

/// VFS file path — 512 bytes + 4B len = 516B total.
///
/// Used in `Open { path: PathBuf, flags: u32 }`.
pub type PathBuf = FixedString<{ crate::constants::PATH_BUF_LEN }>;

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let s: FixedString<64> = FixedString::from_str("hello");
        assert_eq!(s.as_str().unwrap(), "hello");
        assert_eq!(s.len(), 5);
    }

    #[test]
    fn truncation() {
        let s: FixedString<4> = FixedString::from_str("hello");
        assert_eq!(s.len(), 4);
        assert_eq!(s.as_bytes(), b"hell");
    }

    #[test]
    fn equality() {
        let a: FixedString<32> = FixedString::from_str("test");
        let b: FixedString<32> = FixedString::from_str("test");
        let c: FixedString<32> = FixedString::from_str("other");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn service_name_size() {
        // ServiceName must be Sized and allocation-free
        let name = ServiceName::from_str("vfs_server");
        assert_eq!(name.as_str().unwrap(), "vfs_server");
    }

    #[test]
    fn path_buf_size() {
        let path = PathBuf::from_str("/proc/self/status");
        assert!(path.as_str().is_ok());
    }
}
