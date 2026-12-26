//! The password of the administrator: what `init` keeps of it, and how it is compared.
//!
//! Only the shell of the console may ask, and the session itself has no right on the system: a program that runs there
//! cannot do more than its user, whatever it says to `init`.

use argon2::{Algorithm, Argon2, Block, Params, Version};

/// Memory that one try takes: 19 MiB and two passes, as OWASP advises for Argon2id.
pub const BLOCKS: usize = 19 * 1024;
const PASSES: u32 = 2;
pub const SHORTEST: usize = 8;
pub const LONGEST: usize = 64;

/// What the file of the password holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Record {
    pub salt: [u8; 16],
    pub hash: [u8; 32],
}

pub const RECORD_SIZE: usize = 56;
const MAGIC: [u8; 8] = *b"EXOADM01";

impl Record {
    /// `None`: the password cannot be used.
    pub fn new(password: &[u8], salt: [u8; 16], memory: &mut [Block]) -> Option<Self> {
        if !(SHORTEST..=LONGEST).contains(&password.len()) {
            return None;
        }
        let params = Params::new(BLOCKS as u32, PASSES, 1, Some(32)).ok()?;
        let mut hash = [0; 32];
        let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
        argon.hash_password_into_with_memory(password, &salt, &mut hash, memory).ok()?;
        Some(Self { salt, hash })
    }

    pub fn accepts(&self, password: &[u8], memory: &mut [Block]) -> bool {
        let Some(given) = Self::new(password, self.salt, memory) else { return false };
        // All the bytes are looked at, wherever the first difference is.
        let different = given.hash.iter().zip(&self.hash).fold(0, |all, (a, b)| all | (a ^ b));
        core::hint::black_box(different) == 0
    }

    pub fn to_bytes(&self) -> [u8; RECORD_SIZE] {
        let mut bytes = [0; RECORD_SIZE];
        bytes[..8].copy_from_slice(&MAGIC);
        bytes[8..24].copy_from_slice(&self.salt);
        bytes[24..].copy_from_slice(&self.hash);
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (magic, rest) = bytes.split_first_chunk::<8>()?;
        let (salt, hash) = rest.split_first_chunk::<16>()?;
        (*magic == MAGIC).then_some(Self { salt: *salt, hash: hash.try_into().ok()? })
    }
}

/// After a few wrong passwords, each one has to wait longer than the one before.
#[derive(Default)]
pub struct Tries {
    wrong: u32,
    not_before_ms: u64,
}

impl Tries {
    const FREE: u32 = 3;
    const FIRST_WAIT_MS: u64 = 15_000;
    const LONGEST_WAIT_MS: u64 = 5 * 60_000;

    pub const fn new() -> Self {
        Self { wrong: 0, not_before_ms: 0 }
    }

    /// `Err`: how long to wait.
    pub fn may_try(&self, now_ms: u64) -> Result<(), u64> {
        match self.not_before_ms.saturating_sub(now_ms) {
            0 => Ok(()),
            wait => Err(wait),
        }
    }

    pub fn note(&mut self, is_right: bool, now_ms: u64) {
        if is_right {
            *self = Self::new();
            return;
        }
        self.wrong = self.wrong.saturating_add(1);
        if self.wrong >= Self::FREE {
            let wait = Self::FIRST_WAIT_MS << (self.wrong - Self::FREE).min(10);
            self.not_before_ms = now_ms.saturating_add(wait.min(Self::LONGEST_WAIT_MS));
        }
    }
}

/// What the shell sends: the size of the password, the password, then a command.
pub fn read_request(payload: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&size, rest) = payload.split_first()?;
    let (password, command) = rest.split_at_checked(size.into())?;
    Some((password, command.split(|&byte| byte == 0).next().unwrap_or_default()))
}
