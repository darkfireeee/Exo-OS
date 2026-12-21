//! Pure `PHX-03` BLAKE3 ELF64 binary integrity sealing & verification manifest.
//!
//! Seals the BLAKE3 digest of each Stratum 1 binary at boot time (before first spawn)
//! and enforces an exact digest match on every subsequent respawn or ExoPhoenix cold
//! recovery. Rejects non-ELF, non-ELF64-LE, truncated (`< 64` bytes), or tampered binaries.

pub const PHX03_SLOTS: usize = 8;
pub const ELF64_HEADER_MIN_SIZE: usize = 64;

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;

struct Phx03Entry {
    name: &'static str,
    sealed: bool,
    digest: [u8; 32],
}

/// Streaming ELF64 + BLAKE3 verifier (zero heap allocation).
pub struct Phx03Stream {
    hasher: blake3::Hasher,
    header: [u8; 6],
    header_len: usize,
    total_bytes: usize,
}

impl Phx03Stream {
    pub fn new() -> Self {
        Self {
            hasher: blake3::Hasher::new(),
            header: [0u8; 6],
            header_len: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if self.header_len < self.header.len() {
            let need = self.header.len() - self.header_len;
            let take = chunk.len().min(need);
            self.header[self.header_len..self.header_len + take].copy_from_slice(&chunk[..take]);
            self.header_len += take;
        }
        self.hasher.update(chunk);
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
    }

    /// Finalizes the stream, returning `Some(blake3_digest)` only if the bytes form a
    /// valid little-endian ELF64 binary of at least 64 bytes.
    pub fn finalize_elf64(self) -> Option<[u8; 32]> {
        if self.total_bytes < ELF64_HEADER_MIN_SIZE || self.header_len < self.header.len() {
            return None;
        }
        if &self.header[0..4] != ELF_MAGIC
            || self.header[4] != ELFCLASS64
            || self.header[5] != ELFDATA2LSB
        {
            return None;
        }
        Some(*self.hasher.finalize().as_bytes())
    }
}

impl Default for Phx03Stream {
    fn default() -> Self {
        Self::new()
    }
}

/// Sealed boot-time BLAKE3 digest table for Stratum 1 & security-critical binaries.
pub struct Phx03Manifest {
    entries: [Phx03Entry; PHX03_SLOTS],
}

impl Phx03Manifest {
    pub const fn empty() -> Self {
        Self {
            entries: [
                Phx03Entry {
                    name: "ipc_router",
                    sealed: false,
                    digest: [0; 32],
                },
                Phx03Entry {
                    name: "memory_server",
                    sealed: false,
                    digest: [0; 32],
                },
                Phx03Entry {
                    name: "vfs_server",
                    sealed: false,
                    digest: [0; 32],
                },
                Phx03Entry {
                    name: "crypto_server",
                    sealed: false,
                    digest: [0; 32],
                },
                Phx03Entry {
                    name: "device_server",
                    sealed: false,
                    digest: [0; 32],
                },
                Phx03Entry {
                    name: "fb_server",
                    sealed: false,
                    digest: [0; 32],
                },
                Phx03Entry {
                    name: "init_server",
                    sealed: false,
                    digest: [0; 32],
                },
                Phx03Entry {
                    name: "exo_shield",
                    sealed: false,
                    digest: [0; 32],
                },
            ],
        }
    }

    pub fn is_tracked(service_name: &str) -> bool {
        matches!(
            service_name,
            "ipc_router"
                | "memory_server"
                | "vfs_server"
                | "crypto_server"
                | "device_server"
                | "fb_server"
                | "init_server"
                | "exo_shield"
        )
    }

    pub fn is_sealed(&self, service_name: &str) -> bool {
        self.entries
            .iter()
            .find(|e| e.name == service_name)
            .map(|e| e.sealed)
            .unwrap_or(false)
    }

    pub fn sealed_count(&self) -> usize {
        self.entries.iter().filter(|e| e.sealed).count()
    }

    /// Seals `digest` on first observation for a tracked service, or verifies an exact
    /// match if already sealed. Untracked services return `true`.
    pub fn verify_or_seal_digest(&mut self, service_name: &str, digest: [u8; 32]) -> bool {
        let mut idx = 0usize;
        while idx < self.entries.len() {
            if self.entries[idx].name == service_name {
                if self.entries[idx].sealed {
                    return self.entries[idx].digest == digest;
                }
                self.entries[idx].digest = digest;
                self.entries[idx].sealed = true;
                return true;
            }
            idx += 1;
        }
        true
    }

    /// Convenience helper validating an in-memory ELF64 image and verifying/sealing its digest.
    pub fn verify_and_seal_bytes(&mut self, service_name: &str, elf_bytes: &[u8]) -> bool {
        let mut stream = Phx03Stream::new();
        stream.update(elf_bytes);
        let Some(digest) = stream.finalize_elf64() else {
            return false;
        };
        self.verify_or_seal_digest(service_name, digest)
    }
}

impl Default for Phx03Manifest {
    fn default() -> Self {
        Self::empty()
    }
}
