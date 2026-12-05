// drivers/fs/src/ext4/journal.rs — JBD2 journal state check  (exo-os-driver-fs)
//
// RULE FS-EXT4-03: NEVER replay the Linux journal from Exo-OS.
// Read the state only to determine whether it is readable (s_start == 0 → clean).

pub const JBD2_MAGIC: u32 = 0xC03B3998;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalState {
    /// Clean journal — read/write mount allowed.
    Clean,
    /// Journal contains unreplayed data — read-only only.
    NeedsRecovery,
    /// Read error or invalid magic.
    Error,
}

/// Parses the minimal JBD2 superblock to determine the journal state.
/// `raw`: journal sector (512 bytes minimum).
pub fn read_journal_state(raw: &[u8]) -> JournalState {
    if raw.len() < 12 {
        return JournalState::Error;
    }
    // Offset 0: h_magic (big-endian).
    let magic = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if magic != JBD2_MAGIC {
        return JournalState::Error;
    }
    // Offset in the JBD2 superblock:
    // offset 20 = s_first, offset 24 = s_start (0 = clean journal), offset 28 = s_errno.
    if raw.len() < 28 {
        return JournalState::Error;
    }
    let s_start = u32::from_be_bytes([raw[24], raw[25], raw[26], raw[27]]);
    if s_start == 0 {
        JournalState::Clean
    } else {
        JournalState::NeedsRecovery
    }
}
