// kernel/src/security/integrity/code_signing.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Code Signing — Ed25519 signature verification for kernel modules
// ═══════════════════════════════════════════════════════════════════════════════
//
// Architecture:
//   • Each kernel module must be signed by an Exo-OS Ed25519 key
//   • The verification public key is embedded in the kernel (ROM)
//   • Verification: Ed25519.verify(module_hash || metadata, signature, pub_key)
//   • The list of loaded modules is audited
//
// RULE CSIGN-01: An unsigned module can NEVER be loaded in kernel-space.
// RULE CSIGN-02: The master public key is in ROM (not modifiable at runtime).
// RULE CSIGN-03: Each module has its own verified metadata (name, version).
// ═══════════════════════════════════════════════════════════════════════════════

// ─────────────────────────────────────────────────────────────────────────────
// Master public key (embedded in ROM)
// ─────────────────────────────────────────────────────────────────────────────

/// Master Ed25519 public key for Exo-OS module verification.
///
/// SECURITY (FIX-F5): replaces the old RFC 8032 Test Vectors (whose private key
/// was PUBLIC → trivial forgery). Real **development** pair
/// generated outside RFC; corresponding private key is in
/// `.secrets/exoseal_master.pem` (gitignored, NEVER committed). Production:
/// regenerate offline, store private key in HSM, embed prod public key here.
///   openssl genpkey -algorithm ed25519 -out master.pem
///   openssl pkey -in master.pem -pubout -outform DER | tail -c 32 | xxd -i
static MASTER_PUBLIC_KEY: [u8; 32] = [
    0x76, 0xb5, 0x51, 0x12, 0x36, 0xc3, 0x00, 0x59, 0x88, 0xf3, 0xe2, 0x37, 0xcd, 0xd0, 0xd7, 0x97,
    0x97, 0xaf, 0x31, 0x8f, 0x15, 0xb0, 0x54, 0x49, 0xf3, 0xbb, 0x6b, 0xb8, 0x6d, 0x5d, 0xd6, 0x6e,
];

/// Secondary public key for in-flight updates (firmware updates).
/// FIX-F5: real dev pair; private key in `.secrets/exoseal_update.pem` (gitignored).
static UPDATE_PUBLIC_KEY: [u8; 32] = [
    0x15, 0x90, 0x98, 0x7c, 0xc2, 0x16, 0xc2, 0x4f, 0x6f, 0xa7, 0xbb, 0xa4, 0x9b, 0x4a, 0xd1, 0x99,
    0x6c, 0x29, 0x47, 0xf3, 0x89, 0x1a, 0xd4, 0x72, 0x5d, 0xf2, 0x05, 0x92, 0x03, 0xf7, 0xfa, 0xd8,
];

// ─────────────────────────────────────────────────────────────────────────────
// FIX-DEEP-CRYPTO: structural guard against "false security"
//
// A NULL verification key or one equal to a known public test vector makes
// the signature trivially forgeable (the corresponding private key is public).
// This is exactly the bug fixed by F5. We now prevent it from RE-APPEARING
// at the compiler level: if one of these keys becomes a test vector again, the
// kernel **no longer compiles**. Security can no longer regress silently.
// ─────────────────────────────────────────────────────────────────────────────

/// True if `k` is all-zero or a known Ed25519 test vector (FORBIDDEN in ROM).
const fn key_is_forbidden(k: &[u8; 32]) -> bool {
    let mut all_zero = true;
    let mut i = 0;
    while i < 32 {
        if k[i] != 0 {
            all_zero = false;
        }
        i += 1;
    }
    if all_zero {
        return true;
    }
    // RFC 8032 Test 1: public key, AND seed (incorrectly) used as public
    // key (the historic bootloader bug).
    const RFC8032_PUB: [u8; 32] = [
        0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07,
        0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07,
        0x51, 0x1a,
    ];
    const RFC8032_SEED_AS_PUB: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0x44, 0xda, 0xe8, 0x86, 0x0d, 0x30, 0x68, 0xd4, 0x96, 0x97, 0xf4, 0x3d, 0xfb, 0x7f, 0xed,
        0xce, 0x08,
    ];
    arrays_eq_32(k, &RFC8032_PUB) || arrays_eq_32(k, &RFC8032_SEED_AS_PUB)
}

const fn arrays_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut i = 0;
    while i < 32 {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = {
    assert!(
        !key_is_forbidden(&MASTER_PUBLIC_KEY),
        "MASTER_PUBLIC_KEY est une clé de test/nulle — INTERDIT (fausse sécurité)"
    );
    assert!(
        !key_is_forbidden(&UPDATE_PUBLIC_KEY),
        "UPDATE_PUBLIC_KEY est une clé de test/nulle — INTERDIT (fausse sécurité)"
    );
};
