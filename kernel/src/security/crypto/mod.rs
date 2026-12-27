//! What the kernel uses of cryptography: BLAKE3, and the only random generator (ChaCha20, from `exo-fscrypt`). Signatures are
//! checked by `exo-verity`, and the blocks of an encrypted disk by `exo-fscrypt`: both are shared with the boot program.

pub mod blake3;
pub mod rng;

pub use rng::{rng_fill, rng_hw_seeded, rng_mix, rng_try_fill, rng_u64};

/// Starts the random generator, once the features of the processor are known.
pub fn crypto_init() {
    if !rng_hw_seeded() {
        crate::arch::x86_64::terminal::debug_write(b"[SECURITY] no random generator in this processor: the clock and the kept seed serve\n");
    }
}
