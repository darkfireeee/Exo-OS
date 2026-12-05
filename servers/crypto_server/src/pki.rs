//! # pki — Public Key Infrastructure (PKI) for Exo-OS
//!
//! Minimal PKI system for inter-server authentication.
//! Uses Ed25519 for signatures and a certificate hierarchy
//! with an embedded root, intermediate CA, and leaf certificates.
//!
//! ## Hierarchy
//! - Root CA: key embedded in the binary, offline signing only
//! - Intermediate CA: signed by Root, can sign leaf certificates
//! - Leaf: service certificate (crypto_server, vfs_server, etc.)
//!
//! ## Security
//! - Ed25519 signatures (RFC 8032)
//! - Full chain verification
//! - Static CRL (Certificate Revocation List)
//! - TSC-based expiration

#![allow(dead_code)]

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

// ── Constants ────────────────────────────────────────────────────────────────

/// Size of an Ed25519 public key (256 bits).
pub const PUBLIC_KEY_SIZE: usize = 32;

/// Size of an Ed25519 signature (512 bits).
pub const SIGNATURE_SIZE: usize = 64;

/// Size of a certificate identifier.
pub const CERT_ID_SIZE: usize = 16;

/// Maximum number of certificates in the chain.
const MAX_CHAIN_DEPTH: usize = 8;

/// Maximum number of entries in the CRL.
const CRL_MAX_ENTRIES: usize = 64;

/// Validity duration of a leaf certificate: ~30 days in TSC cycles (at 3 GHz).
const LEAF_CERT_LIFETIME_TSC: u64 = 7_776_000_000_000_000;

/// Validity duration of an intermediate CA certificate: ~1 year.
const INTERMEDIATE_CERT_LIFETIME_TSC: u64 = 94_608_000_000_000_000;

// ── Certificate types ────────────────────────────────────────────────────────

/// Certificate type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CertificateType {
    /// Root certificate (offline, never used for online signing).
    Root = 0,
    /// Intermediate CA certificate (can sign leaf certificates).
    Intermediate = 1,
    /// Service certificate (leaf).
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

/// Certificate capabilities (bitmap).
#[derive(Clone, Copy, Debug)]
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

// ── Certificate ──────────────────────────────────────────────────────────────

/// PKI certificate.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Certificate {
    /// Unique certificate identifier.
    pub cert_id: [u8; CERT_ID_SIZE],
    /// Issuer identifier (0 for Root).
    pub issuer_id: [u8; CERT_ID_SIZE],
    /// Subject identifier.
    pub subject_id: [u8; CERT_ID_SIZE],
    /// Subject public key.
    pub public_key: [u8; PUBLIC_KEY_SIZE],
    /// Issuer Ed25519 signature.
    pub signature: [u8; SIGNATURE_SIZE],
    /// Validity start TSC.
    pub not_before_tsc: u64,
    /// Validity end TSC.
    pub not_after_tsc: u64,
    /// Certificate type.
    pub cert_type: u8,
    /// Subject capabilities.
    pub capabilities: u32,
    /// Serial number.
    pub serial: u32,
}

impl Certificate {
    /// Creates an empty certificate.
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

// ── Certificate chain ────────────────────────────────────────────────────────

/// Certificate chain (max 8 certificates).
#[repr(C)]
pub struct CertificateChain {
    pub certs: [Certificate; MAX_CHAIN_DEPTH],
    pub length: u8,
}

impl CertificateChain {
    pub const fn new() -> Self {
        Self {
            certs: [
                Certificate::empty(),
                Certificate::empty(),
                Certificate::empty(),
                Certificate::empty(),
                Certificate::empty(),
                Certificate::empty(),
                Certificate::empty(),
                Certificate::empty(),
            ],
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

    pub fn iter(&self) -> CertificateChainIter<'_> {
        CertificateChainIter {
            chain: self,
            pos: 0,
        }
    }
}

pub struct CertificateChainIter<'a> {
    chain: &'a CertificateChain,
    pos: usize,
}

impl<'a> Iterator for CertificateChainIter<'a> {
    type Item = &'a Certificate;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.chain.length as usize {
            None
        } else {
            let cert = &self.chain.certs[self.pos];
            self.pos += 1;
            Some(cert)
        }
    }
}

// ── CRL (Certificate Revocation List) ────────────────────────────────────────

/// Revocation list entry.
#[repr(C)]
struct CrlEntry {
    serial: u32,
    revocation_tsc: u64,
    reason: u8,
    active: u8,
}

/// Static revocation list.
static CRL: spin::Mutex<[CrlEntry; CRL_MAX_ENTRIES]> = spin::Mutex::new([
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
    CrlEntry {
        serial: 0,
        revocation_tsc: 0,
        reason: 0,
        active: 0,
    },
]);

static CRL_COUNT: AtomicU32 = AtomicU32::new(0);

/// Revocation reason.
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

/// Self-signed root certificate.
static ROOT_CERTIFICATE: spin::Once<Certificate> = spin::Once::new();

/// Root CA private key — generated by CSPRNG at boot, **never exported** outside
/// crypto_server (resides in isolated service memory). Used to sign intermediate
/// certs. FIX-SEC-2C-PKI: replaces the old `[0u8;32]` root key
/// (all-zeros = reconstructible by anyone → forgery of any certificate).
static ROOT_PRIVATE_KEY: spin::Once<[u8; 32]> = spin::Once::new();

/// Signs a message with the Root CA private key (intermediates). Returns `None`
/// if the PKI is not initialized (root key absent).
pub fn root_sign(message: &[u8]) -> Option<[u8; SIGNATURE_SIZE]> {
    let key = ROOT_PRIVATE_KEY.get()?;
    Some(sign_data(key, message))
}

// ── Certificate registry ─────────────────────────────────────────────────────

/// Validated certificate registry (cache).
static CERT_REGISTRY: spin::Mutex<[Option<Certificate>; 32]> = spin::Mutex::new([
    None, None, None, None, None, None, None, None, None, None, None, None, None, None, None, None,
    None, None, None, None, None, None, None, None, None, None, None, None, None, None, None, None,
]);

static CERT_REGISTRY_COUNT: AtomicU32 = AtomicU32::new(0);
static PKI_INITIALIZED: AtomicBool = AtomicBool::new(false);

// ── Ed25519 signing ──────────────────────────────────────────────────────────

/// Ed25519 signature verification via ed25519-dalek.
pub fn verify_signature(
    public_key: &[u8; PUBLIC_KEY_SIZE],
    message: &[u8],
    signature: &[u8; SIGNATURE_SIZE],
) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    let sig = Signature::from_bytes(signature);
    // FIX-DEEP-CRYPTO: verify_strict — anti weak-key + anti-malleability.
    // PKI chain verification: malleability would accept two distinct signatures
    // for the same certificate. Strict mode is mandatory.
    vk.verify_strict(message, &sig).is_ok()
}

/// Signs a message with Ed25519.
/// Only the intermediate CA can sign (the root key is never online).
pub fn sign_data(private_key: &[u8; 32], message: &[u8]) -> [u8; SIGNATURE_SIZE] {
    SigningKey::from_bytes(private_key).sign(message).to_bytes()
}

fn certificate_message(cert: &Certificate, out: &mut [u8; 256]) -> usize {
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

// ── Certificate verification ──────────────────────────────────────────────────

/// Verifies an individual certificate:
/// 1. Checks that the signature is valid
/// 2. Checks expiration (TSC)
/// 3. Checks that the serial is not in the CRL
pub fn verify_certificate(cert: &Certificate) -> bool {
    let now = read_tsc();

    // Check expiration
    if now < cert.not_before_tsc || now > cert.not_after_tsc {
        return false;
    }

    // Check CRL
    if is_revoked(cert.serial) {
        return false;
    }

    let mut msg = [0u8; 256];
    let pos = certificate_message(cert, &mut msg);

    // Find the issuer's public key
    let issuer_pk = if cert.cert_type == CertificateType::Root as u8 {
        cert.public_key
    } else {
        // Search in the registry
        let registry = CERT_REGISTRY.lock();
        let mut found = None;
        for entry in registry.iter() {
            if let Some(c) = entry {
                if c.subject_id == cert.issuer_id {
                    found = Some(c.public_key);
                    break;
                }
            }
        }
        match found {
            Some(pk) => pk,
            None => return false, // Unknown issuer
        }
    };

    verify_signature(&issuer_pk, &msg[..pos], &cert.signature)
}

/// Validates a complete certificate chain.
/// Traverses from leaf to root, verifying each link.
pub fn validate_chain(chain: &CertificateChain) -> bool {
    if chain.length == 0 {
        return false;
    }

    // Verify each certificate in the chain
    for i in 0..chain.length as usize {
        let cert = &chain.certs[i];

        // Verify the individual certificate
        if !verify_certificate(cert) {
            return false;
        }

        // Verify the issuance link (except for the root)
        if cert.cert_type != CertificateType::Root as u8 {
            // Find the issuer's certificate in the chain
            let mut found_issuer = false;
            for j in 0..chain.length as usize {
                if j != i && chain.certs[j].subject_id == cert.issuer_id {
                    // Verify that the issuer can sign certificates
                    let issuer_caps = Capabilities::new(chain.certs[j].capabilities);
                    if !issuer_caps.has(Capabilities::SIGN_CERTIFICATES) {
                        return false;
                    }
                    found_issuer = true;
                    break;
                }
            }
            if !found_issuer {
                // The issuer might be the embedded root certificate
                let mut is_root_issuer = true;
                for i in 0..CERT_ID_SIZE {
                    if cert.issuer_id[i] != 0 {
                        is_root_issuer = false;
                        break;
                    }
                }
                if !is_root_issuer {
                    return false;
                }
            }
        }

        // Verify the hierarchy: Root > Intermediate > Leaf
        if i > 0 {
            let parent_type = CertificateType::from_u8(chain.certs[i].cert_type);
            let child_type = CertificateType::from_u8(chain.certs[i - 1].cert_type);
            match (parent_type, child_type) {
                (Some(CertificateType::Root), Some(CertificateType::Intermediate)) => {}
                (Some(CertificateType::Intermediate), Some(CertificateType::Leaf)) => {}
                _ => return false, // Invalid hierarchy
            }
        }
    }

    true
}

// ── Expiration check ───────────────────────────────────────────────────────

/// Checks certificate expiration at the current TSC.
pub fn check_expiry(cert: &Certificate) -> bool {
    let now = read_tsc();
    now >= cert.not_before_tsc && now <= cert.not_after_tsc
}

// ── Capability check ───────────────────────────────────────────────────────

/// Checks whether the certificate grants the requested capability.
pub fn check_capabilities(cert: &Certificate, required_cap: u32) -> bool {
    let caps = Capabilities::new(cert.capabilities);
    caps.has(required_cap)
}

// ── CRL ──────────────────────────────────────────────────────────────────────

/// Adds a serial number to the CRL.
pub fn revoke_certificate(serial: u32, reason: RevocationReason) -> bool {
    let mut crl = CRL.lock();
    let count = CRL_COUNT.load(Ordering::Acquire) as usize;

    // Check if already revoked
    for i in 0..count.min(CRL_MAX_ENTRIES) {
        if crl[i].active != 0 && crl[i].serial == serial {
            return false; // Already revoked
        }
    }

    // Find a free slot
    let slot = if count < CRL_MAX_ENTRIES {
        count
    } else {
        // Find an inactive slot
        let mut found = None;
        for i in 0..CRL_MAX_ENTRIES {
            if crl[i].active == 0 {
                found = Some(i);
                break;
            }
        }
        match found {
            Some(s) => s,
            None => return false, // CRL full
        }
    };

    crl[slot].serial = serial;
    crl[slot].revocation_tsc = read_tsc();
    crl[slot].reason = reason as u8;
    crl[slot].active = 1;
    CRL_COUNT.fetch_add(1, Ordering::Release);
    true
}

/// Checks whether a serial number is in the CRL.
pub fn is_revoked(serial: u32) -> bool {
    let crl = CRL.lock();
    let count = CRL_COUNT.load(Ordering::Acquire) as usize;
    for i in 0..count.min(CRL_MAX_ENTRIES) {
        if crl[i].active != 0 && crl[i].serial == serial {
            return true;
        }
    }
    false
}

/// Removes a serial number from the CRL (unrevocation — rare, administrative use).
pub fn unrevoke_certificate(serial: u32) -> bool {
    let mut crl = CRL.lock();
    let count = CRL_COUNT.load(Ordering::Acquire) as usize;
    for i in 0..count.min(CRL_MAX_ENTRIES) {
        if crl[i].active != 0 && crl[i].serial == serial {
            crl[i].active = 0;
            CRL_COUNT.fetch_sub(1, Ordering::Release);
            return true;
        }
    }
    false
}

// ── Certificate registration ───────────────────────────────────────────────

/// Registers a certificate in the local cache.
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

    let count = CERT_REGISTRY_COUNT.load(Ordering::Acquire) as usize;
    if count >= 32 {
        // Find a None slot
        for entry in registry.iter_mut() {
            if entry.is_none() {
                *entry = Some(*cert);
                return true;
            }
        }
        return false;
    }
    for entry in registry.iter_mut() {
        if entry.is_none() {
            *entry = Some(*cert);
            CERT_REGISTRY_COUNT.fetch_add(1, Ordering::Release);
            return true;
        }
    }
    false
}

/// Initializes the PKI: sets up the root certificate.
pub fn pki_init() {
    if PKI_INITIALIZED.load(Ordering::Acquire) {
        return;
    }

    // FIX-SEC-2C-PKI: root private key = kernel CSPRNG (never [0u8;32]).
    // Entropy failure → do NOT initialize the PKI (fail-closed: all
    // non-root issuer cert verification will fail, rather than establishing
    // a weak root).
    let mut root_priv = [0u8; 32];
    if !crate::secure_random(&mut root_priv) {
        return;
    }
    let root_signing_key = SigningKey::from_bytes(&root_priv);

    // Create the self-signed root certificate
    let mut root_cert = Certificate::empty();
    root_cert.cert_id = [0u8; CERT_ID_SIZE]; // Zero ID = Root
    root_cert.issuer_id = [0u8; CERT_ID_SIZE]; // Self-signed
    root_cert.subject_id = [0u8; CERT_ID_SIZE];
    root_cert.public_key = root_signing_key.verifying_key().to_bytes();
    root_cert.not_before_tsc = read_tsc();
    root_cert.not_after_tsc = root_cert.not_before_tsc + INTERMEDIATE_CERT_LIFETIME_TSC * 12; // ~12 years
    root_cert.cert_type = CertificateType::Root as u8;
    root_cert.capabilities = Capabilities::SIGN_CERTIFICATES;
    root_cert.serial = 1;

    let mut msg = [0u8; 256];
    let msg_len = certificate_message(&root_cert, &mut msg);
    root_cert.signature = sign_data(&root_priv, &msg[..msg_len]);

    // Store the root private key (isolated service memory), then wipe
    // the local stack copy.
    ROOT_PRIVATE_KEY.call_once(|| root_priv);
    for b in root_priv.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);

    ROOT_CERTIFICATE.call_once(|| root_cert);
    if register_certificate(&root_cert) {
        PKI_INITIALIZED.store(true, Ordering::Release);
    }
}
