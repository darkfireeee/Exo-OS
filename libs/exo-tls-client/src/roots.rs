//! Trust anchors from a PEM bundle (phase 2). Phase 3 replaces the file with
//! roots signed by `crypto_server`.

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use rustls::RootCertStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootsError {
    /// The bundle held no usable certificate.
    Empty,
    /// A PEM section could not be decoded.
    Pem,
}

/// Parses every `CERTIFICATE` block of a PEM bundle into a root store.
///
/// Returns the store and how many certificates rustls rejected as trust anchors.
pub fn parse_pem_roots(pem: &[u8]) -> Result<(RootCertStore, usize), RootsError> {
    let mut store = RootCertStore::empty();
    let mut certs = alloc::vec::Vec::new();
    for cert in CertificateDer::pem_slice_iter(pem) {
        certs.push(cert.map_err(|_| RootsError::Pem)?);
    }
    let (_added, ignored) = store.add_parsable_certificates(certs);
    if store.is_empty() {
        return Err(RootsError::Empty);
    }
    Ok((store, ignored))
}
