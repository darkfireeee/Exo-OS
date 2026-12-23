//! GÉNÉRÉ par `tools/kernel_signer` (keygen --pubkey-const NET_PACTS_PUBLIC_KEY). NE PAS ÉDITER.
//!
//! Clé PUBLIQUE Ed25519 vérifiée avec `exo-verity::verify_image`.
//!
//! ⚠ CLÉ DE TEST (plan réseau/TLS, phase 4) : générée dans un bac à sable de
//! développement ; sa graine privée n'a jamais été committée ni distribuée.
//! Aucun fichier de Pactes ne peut donc être signé pour elle hors de ce bac à
//! sable. Remplacer par la vraie clé : `make keygen-net-pacts` (graine dans
//! `.secrets/net_pacts.seed`, réécrit ce fichier).

/// Clé publique Ed25519 (32 octets).
pub const NET_PACTS_PUBLIC_KEY: [u8; 32] = [
    0xb1, 0x68, 0x84, 0x29, 0x57, 0x4d, 0xa3, 0x62, 0x2f, 0x08, 0x81, 0x36, 0x7e, 0x79, 0x6e, 0x2c,
    0xbc, 0x07, 0xae, 0xe6, 0xe6, 0xea, 0x4f, 0x97, 0x10, 0x64, 0xa0, 0x7d, 0xa6, 0x77, 0xbd, 0x93,
];
