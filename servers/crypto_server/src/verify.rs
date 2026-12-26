//! verify.rs — Streaming strict Ed25519 verification (`verify_strict`) with
//! generation-tagged handles, per-owner quotas, timeout eviction, and wiping.

use ed25519_dalek::{Signature, VerifyingKey};

use crate::wire::wipe_bytes;

pub const VERIFY_CONTEXTS: usize = 8;
pub const MAX_VERIFY_PER_OWNER: usize = 4;
pub const VERIFY_MAX_MESSAGE: usize = 4096;

/// Abandonment timeout for incomplete `BEGIN` -> `UPDATE` -> `FINAL` contexts (~30s at 3 GHz).
const VERIFY_CONTEXT_TIMEOUT_TSC: u64 = 90_000_000_000;

const HANDLE_SLOT_MASK: u32 = 0xFF;
const HANDLE_GEN_MASK: u32 = 0x00FF_FFFF;

pub const VERIFY_OP_BEGIN: u8 = 0;
pub const VERIFY_OP_UPDATE: u8 = 1;
pub const VERIFY_OP_FINAL: u8 = 2;
pub const VERIFY_OP_ABORT: u8 = 3;

#[inline(always)]
fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: `rdtsc` is a read-only unprivileged x86_64 instruction with no memory side effects.
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nostack, nomem),
        );
    }
    ((hi as u64) << 32) | lo as u64
}

#[inline]
fn next_generation(current: u32) -> u32 {
    let next = current.wrapping_add(1) & HANDLE_GEN_MASK;
    if next == 0 {
        1
    } else {
        next
    }
}

#[inline]
fn encode_handle(idx: usize, gen: u32) -> u32 {
    (gen << 8) | ((idx + 1) as u32)
}

#[inline]
fn decode_handle(handle: u32) -> Option<(usize, u32)> {
    let slot_num = (handle & HANDLE_SLOT_MASK) as usize;
    let gen = (handle >> 8) & HANDLE_GEN_MASK;
    if slot_num == 0 || slot_num > VERIFY_CONTEXTS || gen == 0 {
        return None;
    }
    Some((slot_num - 1, gen))
}

#[derive(Clone, Copy)]
pub struct VerifyContext {
    pub in_use: bool,
    pub generation: u32,
    pub created_tsc: u64,
    pub owner_principal: u64,
    pub public_key: [u8; 32],
    pub signature: [u8; 64],
    pub total_len: u16,
    pub received_len: u16,
    pub message: [u8; VERIFY_MAX_MESSAGE],
}

impl VerifyContext {
    pub const fn empty() -> Self {
        Self {
            in_use: false,
            generation: 0,
            created_tsc: 0,
            owner_principal: 0,
            public_key: [0u8; 32],
            signature: [0u8; 64],
            total_len: 0,
            received_len: 0,
            message: [0u8; VERIFY_MAX_MESSAGE],
        }
    }
}

static VERIFY_TABLE: spin::Mutex<[VerifyContext; VERIFY_CONTEXTS]> =
    spin::Mutex::new([const { VerifyContext::empty() }; VERIFY_CONTEXTS]);

pub fn reset_verify_context(ctx: &mut VerifyContext) {
    let used = (ctx.received_len as usize).min(VERIFY_MAX_MESSAGE);
    if used > 0 {
        wipe_bytes(&mut ctx.message[..used]);
    }
    wipe_bytes(&mut ctx.public_key);
    wipe_bytes(&mut ctx.signature);
    ctx.in_use = false;
    ctx.created_tsc = 0;
    ctx.owner_principal = 0;
    ctx.total_len = 0;
    ctx.received_len = 0;
    ctx.generation = next_generation(ctx.generation);
}

fn reap_expired_locked(table: &mut [VerifyContext; VERIFY_CONTEXTS], now: u64) -> u32 {
    let mut reaped = 0u32;
    for ctx in table.iter_mut() {
        if ctx.in_use && now.wrapping_sub(ctx.created_tsc) > VERIFY_CONTEXT_TIMEOUT_TSC {
            reset_verify_context(ctx);
            reaped += 1;
        }
    }
    reaped
}

/// Reaps abandoned `BEGIN` contexts older than `VERIFY_CONTEXT_TIMEOUT_TSC`.
pub fn expire_verify_contexts() -> u32 {
    let now = read_tsc();
    let mut table = VERIFY_TABLE.lock();
    reap_expired_locked(&mut table, now)
}

/// Wipes and releases all active verification contexts (startup & `PHOENIX_WAKE_ENTROPY`).
pub fn clear_all_verify_contexts() -> u32 {
    let mut cleared = 0u32;
    let mut table = VERIFY_TABLE.lock();
    for ctx in table.iter_mut() {
        if ctx.in_use {
            cleared += 1;
        }
        reset_verify_context(ctx);
    }
    cleared
}

/// Wipes the verification contexts of these owners.
pub fn drop_owners(is_theirs: &dyn Fn(u64) -> bool) -> u32 {
    let mut table = VERIFY_TABLE.lock();
    let mut dropped = 0;
    for ctx in table.iter_mut().filter(|ctx| ctx.in_use && is_theirs(ctx.owner_principal)) {
        reset_verify_context(ctx);
        dropped += 1;
    }
    dropped
}

/// Allocates a generation-tagged streaming Ed25519 verification context.
/// Returns `0` on invalid length, per-owner quota exhaustion, or table saturation.
pub fn alloc_verify_context(
    owner_principal: u64,
    public_key: [u8; 32],
    signature: [u8; 64],
    total_len: usize,
) -> u32 {
    if total_len == 0 || total_len > VERIFY_MAX_MESSAGE {
        return 0;
    }

    let now = read_tsc();
    let mut table = VERIFY_TABLE.lock();
    let _ = reap_expired_locked(&mut table, now);

    let mut owner_active = 0usize;
    let mut free_idx = None;
    for (idx, ctx) in table.iter().enumerate() {
        if ctx.in_use {
            if ctx.owner_principal == owner_principal {
                owner_active += 1;
            }
        } else if free_idx.is_none() {
            free_idx = Some(idx);
        }
    }

    if owner_active >= MAX_VERIFY_PER_OWNER {
        return 0;
    }
    let Some(idx) = free_idx else {
        return 0;
    };

    let ctx = &mut table[idx];
    let gen = next_generation(ctx.generation);
    ctx.in_use = true;
    ctx.generation = gen;
    ctx.created_tsc = now;
    ctx.owner_principal = owner_principal;
    ctx.public_key = public_key;
    ctx.signature = signature;
    ctx.total_len = total_len as u16;
    ctx.received_len = 0;

    encode_handle(idx, gen)
}

/// Appends a message chunk to an active verification context owned by `owner_principal`.
pub fn append_verify_context(ctx_handle: u32, owner_principal: u64, chunk: &[u8]) -> bool {
    let Some((idx, expected_gen)) = decode_handle(ctx_handle) else {
        return false;
    };

    let now = read_tsc();
    let mut table = VERIFY_TABLE.lock();
    let ctx = &mut table[idx];
    if !ctx.in_use || ctx.generation != expected_gen || ctx.owner_principal != owner_principal {
        return false;
    }
    if now.wrapping_sub(ctx.created_tsc) > VERIFY_CONTEXT_TIMEOUT_TSC {
        reset_verify_context(ctx);
        return false;
    }

    let start = ctx.received_len as usize;
    let end = start.saturating_add(chunk.len());
    if end > ctx.total_len as usize || end > VERIFY_MAX_MESSAGE {
        return false;
    }

    ctx.message[start..end].copy_from_slice(chunk);
    ctx.received_len = end as u16;
    true
}

/// Aborts and scrubs an in-progress verification context owned by `owner_principal`.
pub fn abort_verify_context(ctx_handle: u32, owner_principal: u64) -> bool {
    let Some((idx, expected_gen)) = decode_handle(ctx_handle) else {
        return false;
    };

    let mut table = VERIFY_TABLE.lock();
    let ctx = &mut table[idx];
    if !ctx.in_use || ctx.generation != expected_gen || ctx.owner_principal != owner_principal {
        return false;
    }
    reset_verify_context(ctx);
    true
}

/// Finalizes a streaming Ed25519 verification via `verify_strict` (anti-malleability,
/// anti-small-order public key) and scrubs the context regardless of outcome.
pub fn finalize_verify_context(ctx_handle: u32, owner_principal: u64) -> Option<bool> {
    let (idx, expected_gen) = decode_handle(ctx_handle)?;

    let now = read_tsc();
    let mut table = VERIFY_TABLE.lock();
    let ctx = &mut table[idx];
    if !ctx.in_use || ctx.generation != expected_gen || ctx.owner_principal != owner_principal {
        return None;
    }
    if now.wrapping_sub(ctx.created_tsc) > VERIFY_CONTEXT_TIMEOUT_TSC {
        reset_verify_context(ctx);
        return None;
    }

    if ctx.received_len != ctx.total_len {
        reset_verify_context(ctx);
        return Some(false);
    }

    let verify_result = VerifyingKey::from_bytes(&ctx.public_key)
        .ok()
        .map(|vk| {
            let sig = Signature::from_bytes(&ctx.signature);
            // `verify_strict` rejects low-order keys and malleable signatures.
            vk.verify_strict(&ctx.message[..ctx.total_len as usize], &sig)
                .is_ok()
        })
        .unwrap_or(false);

    reset_verify_context(ctx);
    Some(verify_result)
}

/// Host-only helper to backdate a context timestamp for timeout-eviction unit tests.
#[cfg(not(target_os = "none"))]
pub fn force_expire_context_for_test(ctx_handle: u32) -> bool {
    let Some((idx, expected_gen)) = decode_handle(ctx_handle) else {
        return false;
    };
    let mut table = VERIFY_TABLE.lock();
    let ctx = &mut table[idx];
    if !ctx.in_use || ctx.generation != expected_gen {
        return false;
    }
    ctx.created_tsc = read_tsc().wrapping_sub(VERIFY_CONTEXT_TIMEOUT_TSC + 1);
    true
}
