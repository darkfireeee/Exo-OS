//! # pki — Internal Public Key Infrastructure (PKI) for `crypto_server` (`SRV-04`)
//!
//! Minimal Ed25519 PKI anchored strictly at the boot-initialized `ROOT_CERTIFICATE`
//! held inside `crypto_server` memory:
//! - Root CA: ephemeral per-boot Ed25519 key generated from `secure_random` (never exported)
//! - Intermediate CA: signed by Root (`SIGN_CERTIFICATES` capability required)
//! - Leaf: service certificate signed by an Intermediate CA
//!
//! ## Security Invariants
//! - Ed25519 strict verification (`verify_strict`: rejects low-order keys & malleability)
//! - Untrusted self-signed Root certificates are rejected (must match `ROOT_CERTIFICATE`)
//! - Chain validation enforces strict Root -> Intermediate -> Leaf hierarchy anchored at `ROOT_CERTIFICATE`
//! - Full-table CRL scanning prevents revocation holes after `unrevoke_certificate`

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use crate::wire::wipe_bytes;

// ── Constants ────────────────────────────────────────────────────────────────

/// Size of an Ed25519 public key (256 bits).
pub const PUBLIC_KEY_SIZE: usize = 32;
/// Size of an Ed25519 signature (512 bits).
pub const SIGNATURE_SIZE: usize = 64;
/// Size of a certificate identifier.
pub const CERT_ID_SIZE: usize = 16;

/// Maximum number of certificates in a chain.
const MAX_CHAIN_DEPTH: usize = 8;
/// Maximum number of entries in the CRL.
const CRL_MAX_ENTRIES: usize = 64;
/// Validity duration of an intermediate CA certificate (~1 year at 3 GHz).
const INTERMEDIATE_CERT_LIFETIME_TSC: u64 = 94_608_000_000_000_000;

// ── Certificate types ────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CertificateType {
    Root = 0,
    Intermediate = 1,
    Leaf = 2,
}

impl CertificateType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Root),
            1 => Some(Self::Intermediate),
            2 => Some(Self::Leaf),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Capabilities(u32);

impl Capabilities {
    pub const NONE: u32 = 0;
    pub const IPC_SEND: u32 = 1 << 0;
    pub const IPC_RECV: u32 = 1 << 1;
    pub const CRYPTO_DERIVE: u32 = 1 << 2;
    pub const CRYPTO_ENCRYPT: u32 = 1 << 3;
    pub const CRYPTO_SIGN: u32 = 1 << 4;
    pub const FS_READ: u32 = 1 << 5;
    pub const FS_WRITE: u32 = 1 << 6;
    pub const NET_CONNECT: u32 = 1 << 7;
    pub const NET_LISTEN: u32 = 1 << 8;
    pub const DEVICE_ACCESS: u32 = 1 << 9;
    pub const PROCESS_SPAWN: u32 = 1 << 10;
    pub const SIGN_CERTIFICATES: u32 = 1 << 11;
    pub const ALL: u32 = 0xFFFF;

    pub fn new(bits: u32) -> Self {
        Self(bits)
    }

    pub fn has(&self, cap: u32) -> bool {
        (self.0 & cap) != 0
    }

    pub fn is_subset_of(&self, other: &Self) -> bool {
        (self.0 & other.0) == self.0
    }
}

// ── Certificate & chain ──────────────────────────────────────────────────────

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Certificate {
    pub cert_id: [u8; CERT_ID_SIZE],
    pub issuer_id: [u8; CERT_ID_SIZE],
    pub subject_id: [u8; CERT_ID_SIZE],
    pub public_key: [u8; PUBLIC_KEY_SIZE],
    pub signature: [u8; SIGNATURE_SIZE],
    pub not_before_tsc: u64,
    pub not_after_tsc: u64,
    pub cert_type: u8,
    pub capabilities: u32,
    pub serial: u32,
}

impl Certificate {
    pub const fn empty() -> Self {
        Self {
            cert_id: [0u8; CERT_ID_SIZE],
            issuer_id: [0u8; CERT_ID_SIZE],
            subject_id: [0u8; CERT_ID_SIZE],
            public_key: [0u8; PUBLIC_KEY_SIZE],
            signature: [0u8; SIGNATURE_SIZE],
            not_before_tsc: 0,
            not_after_tsc: 0,
            cert_type: CertificateType::Leaf as u8,
            capabilities: Capabilities::NONE,
            serial: 0,
        }
    }
}

#[repr(C)]
pub struct CertificateChain {
    pub certs: [Certificate; MAX_CHAIN_DEPTH],
    pub length: u8,
}

impl CertificateChain {
    pub const fn new() -> Self {
        Self {
            certs: [Certificate::empty(); MAX_CHAIN_DEPTH],
            length: 0,
        }
    }

    pub fn add(&mut self, cert: Certificate) -> bool {
        if self.length as usize >= MAX_CHAIN_DEPTH {
            return false;
        }
        self.certs[self.length as usize] = cert;
        self.length += 1;
        true
    }

    pub fn leaf(&self) -> Option<&Certificate> {
        if self.length == 0 {
            None
        } else {
            Some(&self.certs[0])
        }
    }
}

// ── CRL (Certificate Revocation List) ────────────────────────────────────────

#[derive(Clone, Copy)]
#[repr(C)]
struct CrlEntry {
    serial: u32,
    revocation_tsc: u64,
    reason: u8,
    active: u8,
}

impl CrlEntry {
    const fn empty() -> Self {
        Self {
            serial: 0,
            revocation_tsc: 0,
            reason: 0,
            active: 0,
        }
    }
}

static CRL: spin::Mutex<[CrlEntry; CRL_MAX_ENTRIES]> =
    spin::Mutex::new([const { CrlEntry::empty() }; CRL_MAX_ENTRIES]);

static CRL_COUNT: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RevocationReason {
    Unspecified = 0,
    KeyCompromise = 1,
    CACompromise = 2,
    Superseded = 3,
    PrivilegeWithdrawn = 4,
}

// ── TSC reading ──────────────────────────────────────────────────────────────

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
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[inline]
fn valid_issuer_child_pair(issuer_type: Option<CertificateType>, child_type: Option<CertificateType>) -> bool {
    matches!(
        (issuer_type, child_type),
        (Some(CertificateType::Root), Some(CertificateType::Intermediate))
            | (Some(CertificateType::Intermediate), Some(CertificateType::Leaf))
    )
}

// ── Root trust anchor & registry ─────────────────────────────────────────────

static ROOT_CERTIFICATE: spin::Once<Certificate> = spin::Once::new();
static ROOT_PRIVATE_KEY: spin::Once<[u8; 32]> = spin::Once::new();

static CERT_REGISTRY: spin::Mutex<[Option<Certificate>; 32]> = spin::Mutex::new([None; 32]);
static CERT_REGISTRY_COUNT: AtomicU32 = AtomicU32::new(0);
static PKI_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Returns a copy of the trusted Root CA certificate once initialized.
pub fn root_certificate() -> Option<Certificate> {
    ROOT_CERTIFICATE.get().copied()
}

/// Signs a message with the internal Root CA private key (for issuing Intermediate CAs).
pub fn root_sign(message: &[u8]) -> Option<[u8; SIGNATURE_SIZE]> {
    let key = ROOT_PRIVATE_KEY.get()?;
    Some(sign_data(key, message))
}

/// Ed25519 strict signature verification (`verify_strict`).
pub fn verify_signature(
    public_key: &[u8; PUBLIC_KEY_SIZE],
    message: &[u8],
    signature: &[u8; SIGNATURE_SIZE],
) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    let sig = Signature::from_bytes(signature);
    vk.verify_strict(message, &sig).is_ok()
}

/// Signs a message with Ed25519.
pub fn sign_data(private_key: &[u8; 32], message: &[u8]) -> [u8; SIGNATURE_SIZE] {
    SigningKey::from_bytes(private_key).sign(message).to_bytes()
}

/// Derives the Ed25519 verifying public key corresponding to a 32-byte private seed.
pub fn public_key_from_seed(private_key: &[u8; 32]) -> [u8; PUBLIC_KEY_SIZE] {
    SigningKey::from_bytes(private_key)
        .verifying_key()
        .to_bytes()
}

/// Serializes the canonical signed TBS (to-be-signed) body of `cert` into `out`.
pub fn certificate_message(cert: &Certificate, out: &mut [u8; 256]) -> usize {
    let mut pos = 0usize;
    out[pos..pos + CERT_ID_SIZE].copy_from_slice(&cert.cert_id);
    pos += CERT_ID_SIZE;
    out[pos..pos + CERT_ID_SIZE].copy_from_slice(&cert.issuer_id);
    pos += CERT_ID_SIZE;
    out[pos..pos + CERT_ID_SIZE].copy_from_slice(&cert.subject_id);
    pos += CERT_ID_SIZE;
    out[pos..pos + PUBLIC_KEY_SIZE].copy_from_slice(&cert.public_key);
    pos += PUBLIC_KEY_SIZE;
    out[pos..pos + 8].copy_from_slice(&cert.not_before_tsc.to_le_bytes());
    pos += 8;
    out[pos..pos + 8].copy_from_slice(&cert.not_after_tsc.to_le_bytes());
    pos += 8;
    out[pos] = cert.cert_type;
    pos += 1;
    out[pos..pos + 4].copy_from_slice(&cert.capabilities.to_le_bytes());
    pos += 4;
    out[pos..pos + 4].copy_from_slice(&cert.serial.to_le_bytes());
    pos += 4;
    pos
}

fn matches_trusted_root(cert: &Certificate, trusted_root: &Certificate) -> bool {
    cert.cert_type == CertificateType::Root as u8
        && cert.issuer_id == [0u8; CERT_ID_SIZE]
        && ct_eq(&cert.public_key, &trusted_root.public_key)
        && ct_eq(&cert.cert_id, &trusted_root.cert_id)
        && ct_eq(&cert.subject_id, &trusted_root.subject_id)
}

// ── Certificate & chain verification ─────────────────────────────────────────

/// Verifies an individual certificate strictly against the initialized `ROOT_CERTIFICATE`
/// and registered non-revoked issuers in `CERT_REGISTRY`.
pub fn verify_certificate(cert: &Certificate) -> bool {
    let Some(trusted_root) = ROOT_CERTIFICATE.get() else {
        return false;
    };
    let Some(cert_type) = CertificateType::from_u8(cert.cert_type) else {
        return false;
    };

    if !check_expiry(cert) || is_revoked(cert.serial) {
        return false;
    }

    let mut msg = [0u8; 256];
    let pos = certificate_message(cert, &mut msg);

    let issuer_pk = if cert_type == CertificateType::Root {
        // Reject any forged/untrusted self-signed Root certificate.
        if !matches_trusted_root(cert, trusted_root) {
            return false;
        }
        trusted_root.public_key
    } else {
        let issuer = {
            let registry = CERT_REGISTRY.lock();
            let mut found = None;
            for entry in registry.iter() {
                if let Some(c) = entry {
                    if c.subject_id == cert.issuer_id {
                        found = Some(*c);
                        break;
                    }
                }
            }
            found
        };
        let Some(issuer) = issuer else {
            return false;
        };
        if !check_expiry(&issuer) || is_revoked(issuer.serial) {
            return false;
        }
        if !Capabilities::new(issuer.capabilities).has(Capabilities::SIGN_CERTIFICATES) {
            return false;
        }
        if !valid_issuer_child_pair(CertificateType::from_u8(issuer.cert_type), Some(cert_type)) {
            return false;
        }
        issuer.public_key
    };

    verify_signature(&issuer_pk, &msg[..pos], &cert.signature)
}

/// Validates a complete ordered certificate chain (`certs[0]` = leaf/child ... `certs[len-1]` = CA/root),
/// verifying expiry, CRL, `SIGN_CERTIFICATES`, Ed25519 link signatures, and anchoring at `ROOT_CERTIFICATE`.
pub fn validate_chain(chain: &CertificateChain) -> bool {
    let len = chain.length as usize;
    if len == 0 || len > MAX_CHAIN_DEPTH {
        return false;
    }
    let Some(trusted_root) = ROOT_CERTIFICATE.get() else {
        return false;
    };

    for i in 0..len {
        let cert = &chain.certs[i];
        let Some(cert_type) = CertificateType::from_u8(cert.cert_type) else {
            return false;
        };
        if !check_expiry(cert) || is_revoked(cert.serial) {
            return false;
        }

        if i + 1 < len {
            let parent = &chain.certs[i + 1];
            let parent_type = CertificateType::from_u8(parent.cert_type);
            if !valid_issuer_child_pair(parent_type, Some(cert_type)) {
                return false;
            }
            if parent.subject_id != cert.issuer_id {
                return false;
            }
            if !Capabilities::new(parent.capabilities).has(Capabilities::SIGN_CERTIFICATES) {
                return false;
            }
            let mut msg = [0u8; 256];
            let pos = certificate_message(cert, &mut msg);
            if !verify_signature(&parent.public_key, &msg[..pos], &cert.signature) {
                return false;
            }
        } else {
            // Top of chain MUST anchor at the trusted Root CA (or a verified registered issuer).
            if cert_type == CertificateType::Root {
                if !matches_trusted_root(cert, trusted_root) {
                    return false;
                }
                let mut msg = [0u8; 256];
                let pos = certificate_message(cert, &mut msg);
                if !verify_signature(&trusted_root.public_key, &msg[..pos], &cert.signature) {
                    return false;
                }
            } else if !verify_certificate(cert) {
                return false;
            }
        }
    }

    true
}

/// Checks certificate validity window against current TSC.
pub fn check_expiry(cert: &Certificate) -> bool {
    let now = read_tsc();
    now >= cert.not_before_tsc && now <= cert.not_after_tsc
}

/// Checks whether `cert` carries `required_cap`.
pub fn check_capabilities(cert: &Certificate, required_cap: u32) -> bool {
    Capabilities::new(cert.capabilities).has(required_cap)
}

// ── CRL (full-table scan, hole-safe) ─────────────────────────────────────────

/// Adds `serial` to the CRL. Scans the entire table to avoid duplicate or hole-skipping bugs.
pub fn revoke_certificate(serial: u32, reason: RevocationReason) -> bool {
    let mut crl = CRL.lock();

    let mut free_slot = None;
    for (idx, entry) in crl.iter().enumerate() {
        if entry.active != 0 {
            if entry.serial == serial {
                return false; // Already revoked
            }
        } else if free_slot.is_none() {
            free_slot = Some(idx);
        }
    }

    let Some(slot) = free_slot else {
        return false; // CRL full
    };

    crl[slot].serial = serial;
    crl[slot].revocation_tsc = read_tsc();
    crl[slot].reason = reason as u8;
    crl[slot].active = 1;
    CRL_COUNT.fetch_add(1, Ordering::AcqRel);
    true
}

/// Checks whether `serial` is actively revoked across all `CRL_MAX_ENTRIES` slots.
pub fn is_revoked(serial: u32) -> bool {
    let crl = CRL.lock();
    for entry in crl.iter() {
        if entry.active != 0 && entry.serial == serial {
            return true;
        }
    }
    false
}

/// Removes `serial` from the CRL without shifting or hiding higher-index active entries.
pub fn unrevoke_certificate(serial: u32) -> bool {
    let mut crl = CRL.lock();
    for entry in crl.iter_mut() {
        if entry.active != 0 && entry.serial == serial {
            entry.active = 0;
            entry.serial = 0;
            entry.revocation_tsc = 0;
            entry.reason = 0;
            let _ = CRL_COUNT.fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_sub(1))
            });
            return true;
        }
    }
    false
}

// ── Certificate registration ─────────────────────────────────────────────────

/// Verifies and registers a certificate in the local cache.
pub fn register_certificate(cert: &Certificate) -> bool {
    if !verify_certificate(cert) {
        return false;
    }

    let mut registry = CERT_REGISTRY.lock();
    for entry in registry.iter() {
        if let Some(existing) = entry {
            if existing.cert_id == cert.cert_id {
                return true;
            }
        }
    }

    for entry in registry.iter_mut() {
        if entry.is_none() {
            *entry = Some(*cert);
            CERT_REGISTRY_COUNT.fetch_add(1, Ordering::AcqRel);
            return true;
        }
    }
    false
}

/// Initializes the PKI with a CSPRNG-generated Root CA key pair (fail-closed on RNG failure).
pub fn pki_init() {
    if PKI_INITIALIZED.load(Ordering::Acquire) {
        return;
    }

    let mut root_priv = [0u8; 32];
    if !crate::secure_random(&mut root_priv) {
        wipe_bytes(&mut root_priv);
        return;
    }
    let root_signing_key = SigningKey::from_bytes(&root_priv);

    let mut root_cert = Certificate::empty();
    root_cert.cert_id = [0u8; CERT_ID_SIZE];
    root_cert.issuer_id = [0u8; CERT_ID_SIZE];
    root_cert.subject_id = [0u8; CERT_ID_SIZE];
    root_cert.public_key = root_signing_key.verifying_key().to_bytes();
    root_cert.not_before_tsc = read_tsc();
    root_cert.not_after_tsc = root_cert
        .not_before_tsc
        .saturating_add(INTERMEDIATE_CERT_LIFETIME_TSC.saturating_mul(12));
    root_cert.cert_type = CertificateType::Root as u8;
    root_cert.capabilities = Capabilities::SIGN_CERTIFICATES;
    root_cert.serial = 1;

    let mut msg = [0u8; 256];
    let msg_len = certificate_message(&root_cert, &mut msg);
    root_cert.signature = sign_data(&root_priv, &msg[..msg_len]);

    ROOT_PRIVATE_KEY.call_once(|| root_priv);
    wipe_bytes(&mut root_priv);

    ROOT_CERTIFICATE.call_once(|| root_cert);
    if register_certificate(&root_cert) {
        PKI_INITIALIZED.store(true, Ordering::Release);
    }
}
