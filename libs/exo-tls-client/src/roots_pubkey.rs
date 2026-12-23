//! GÉNÉRÉ par `tools/kernel_signer` (keygen --pubkey-const TLS_ROOTS_PUBLIC_KEY). NE PAS ÉDITER.
//!
//! Clé PUBLIQUE Ed25519 vérifiée avec `exo-verity::verify_image`.
//!
//! ⚠ CLÉ DE TEST (TLS plan, phase 3) : générée dans un bac à sable de
//! développement ; sa graine privée n'a jamais été committée ni distribuée.
//! Aucun magasin ne peut donc être signé pour elle hors de ce bac à sable.
//! Remplacer par la vraie clé : `make keygen-tls-roots` (graine dans
//! `.secrets/tls_roots.seed`, réécrit ce fichier).

/// Clé publique Ed25519 (32 octets).
pub const TLS_ROOTS_PUBLIC_KEY: [u8; 32] = [
    0xb2, 0x7e, 0xa2, 0xd0, 0xc7, 0x0a, 0x61, 0x93, 0x14, 0x2b, 0x3b, 0x89, 0x22, 0x94, 0x5c, 0xfb,
    0x36, 0x61, 0x1f, 0xef, 0x37, 0x54, 0x69, 0x41, 0xb0, 0x6f, 0x40, 0xfb, 0xd7, 0x70, 0x09, 0xfe,
];
