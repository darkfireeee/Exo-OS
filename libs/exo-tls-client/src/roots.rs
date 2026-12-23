//! Trust anchors.
//!
//! Phase 3: the root store shipped in the image is an EXOROOT1 file signed
//! with Ed25519 (EXOSIG01 footer, the same `exo-verity` code as the kernel
//! signature). [`load_signed_roots`] refuses any store whose signature does not
//! verify against [`crate::TLS_ROOTS_PUBLIC_KEY`].

use alloc::vec::Vec;

use exo_verity::{verify_image, KernelVerdict, SIG_FOOTER_SIZE};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use rustls::RootCertStore;

const MAGIC: &[u8; 8] = b"EXOROOT1";
/// Upper bound on anchors in one store (Mozilla's set is well below this).
const MAX_ROOTS: u32 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootsError {
    /// No usable certificate.
    Empty,
    /// A PEM section could not be decoded.
    Pem,
    /// No EXOSIG01 footer: the store was never signed.
    Unsigned,
    /// The footer is there but the signature or digest does not match.
    BadSignature,
    /// Signature fine, but the EXOROOT1 body is malformed.
    Malformed,
}

/// Parses every `CERTIFICATE` block of a PEM bundle (host tools and tests;
/// applications use [`load_signed_roots`]).
pub fn parse_pem_roots(pem: &[u8]) -> Result<(RootCertStore, usize), RootsError> {
    let mut certs = Vec::new();
    for cert in CertificateDer::pem_slice_iter(pem) {
        certs.push(cert.map_err(|_| RootsError::Pem)?);
    }
    store_from(certs)
}

/// Parses every `CERTIFICATE` block of a PEM bundle, in order (a server chain, leaf first).
pub fn parse_pem_certs(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, RootsError> {
    let mut certs = Vec::new();
    for cert in CertificateDer::pem_slice_iter(pem) {
        certs.push(cert.map_err(|_| RootsError::Pem)?);
    }
    if certs.is_empty() {
        return Err(RootsError::Empty);
    }
    Ok(certs)
}

/// Verifies the Ed25519 signature of a signed EXOROOT1 store with the embedded
/// public key, then returns the anchors and how many rustls could not parse.
pub fn load_signed_roots(signed: &[u8]) -> Result<(RootCertStore, usize), RootsError> {
    load_signed_roots_with_key(signed, &crate::TLS_ROOTS_PUBLIC_KEY)
}

pub(crate) fn load_signed_roots_with_key(
    signed: &[u8],
    pubkey: &[u8; 32],
) -> Result<(RootCertStore, usize), RootsError> {
    match verify_image(signed, pubkey) {
        KernelVerdict::Verified => {}
        KernelVerdict::Unsigned => return Err(RootsError::Unsigned),
        _ => return Err(RootsError::BadSignature),
    }
    let body = &signed[..signed.len() - SIG_FOOTER_SIZE];
    store_from(parse_body(body)?)
}

fn parse_body(body: &[u8]) -> Result<Vec<CertificateDer<'static>>, RootsError> {
    let rest = body.strip_prefix(&MAGIC[..]).ok_or(RootsError::Malformed)?;
    let (count, mut rest) = take_u32(rest)?;
    if count == 0 || count > MAX_ROOTS {
        return Err(RootsError::Malformed);
    }
    let mut certs = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let (len, tail) = take_u32(rest)?;
        let len = len as usize;
        if len == 0 || len > tail.len() {
            return Err(RootsError::Malformed);
        }
        certs.push(CertificateDer::from(tail[..len].to_vec()));
        rest = &tail[len..];
    }
    if !rest.is_empty() {
        return Err(RootsError::Malformed);
    }
    Ok(certs)
}

fn take_u32(b: &[u8]) -> Result<(u32, &[u8]), RootsError> {
    if b.len() < 4 {
        return Err(RootsError::Malformed);
    }
    let (head, tail) = b.split_at(4);
    Ok((
        u32::from_le_bytes([head[0], head[1], head[2], head[3]]),
        tail,
    ))
}

fn store_from(certs: Vec<CertificateDer<'static>>) -> Result<(RootCertStore, usize), RootsError> {
    let mut store = RootCertStore::empty();
    let (_added, ignored) = store.add_parsable_certificates(certs);
    if store.is_empty() {
        return Err(RootsError::Empty);
    }
    Ok((store, ignored))
}
