//! Host tests: known-answer vectors and full handshakes against an independent
//! TLS stack (rustls with the `ring` provider) acting as the server.

extern crate std;

use alloc::sync::Arc;
use alloc::vec::Vec;
use std::io::{Read, Write};

use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::tls13::Hkdf;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::time_provider::TimeProvider;
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};

use crate::rng;

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

// ── Known-answer vectors ────────────────────────────────────────────────────

#[test]
fn sha2_abc_vectors() {
    use rustls::crypto::hash::Hash;
    // FIPS 180-4 examples, message "abc".
    assert_eq!(
        crate::hash::Sha256.hash(b"abc").as_ref(),
        &hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")[..]
    );
    assert_eq!(
        crate::hash::Sha384.hash(b"abc").as_ref(),
        &hex("cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7")[..]
    );
    // Incremental context agrees with one-shot hashing.
    let mut ctx = crate::hash::Sha256.start();
    ctx.update(b"a");
    ctx.update(b"bc");
    assert_eq!(
        ctx.finish().as_ref(),
        crate::hash::Sha256.hash(b"abc").as_ref()
    );
}

#[test]
fn hmac_rfc4231_case2() {
    use rustls::crypto::hmac::Hmac;
    let key = crate::hmac::Sha256Hmac.with_key(b"Jefe");
    let tag = key.sign(&[b"what do ya want ", b"for nothing?"]);
    assert_eq!(
        tag.as_ref(),
        &hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")[..]
    );
    let key = crate::hmac::Sha384Hmac.with_key(b"Jefe");
    assert_eq!(
        key.sign(&[b"what do ya want for nothing?"]).as_ref(),
        &hex("af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e8e2240ca5e69e2c78b3239ecfab21649")[..]
    );
}

#[test]
fn hkdf_rfc5869_case1() {
    let hkdf = rustls::crypto::tls13::HkdfUsingHmac(&crate::hmac::Sha256Hmac);
    let ikm = [0x0bu8; 22];
    let salt = hex("000102030405060708090a0b0c");
    let info = hex("f0f1f2f3f4f5f6f7f8f9");
    let expander = hkdf.extract_from_secret(Some(&salt), &ikm);
    let mut okm = [0u8; 42];
    expander.expand_slice(&[&info], &mut okm).unwrap();
    assert_eq!(
        &okm[..],
        &hex(
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        )[..]
    );
}

#[test]
fn x25519_rejects_small_order_peer() {
    use rustls::crypto::SupportedKxGroup;
    let kx = crate::kx::X25519.start().unwrap();
    assert_eq!(kx.pub_key().len(), 32);
    assert!(kx.complete(&[0u8; 32]).is_err());
}

#[test]
fn secp256r1_rejects_compressed_and_garbage_points() {
    use rustls::crypto::SupportedKxGroup;
    let kx = crate::kx::SECP256R1.start().unwrap();
    assert_eq!(kx.pub_key().len(), 65);
    let mut compressed = kx.pub_key()[..33].to_vec();
    compressed[0] = 0x02;
    assert!(kx.complete(&compressed).is_err());
    let kx = crate::kx::SECP256R1.start().unwrap();
    let mut bogus = [0u8; 65];
    bogus[0] = 0x04;
    assert!(kx.complete(&bogus).is_err());
}

#[test]
fn rsa_keys_below_2048_bits_are_refused() {
    use rsa::pkcs1::EncodeRsaPublicKey;
    let mut seed = [0u8; 32];
    rng::fill(&mut seed).unwrap();
    let mut prng = TestRng::new(seed);
    let small = rsa::PrivateKey::new(&mut prng, 1024).unwrap();
    let der = small.to_public_key().to_pkcs1_der().unwrap();
    assert!(crate::verify::decode_rsa_public_key(der.as_bytes()).is_err());
}

#[test]
fn ecdsa_curve_and_hash_mismatch_allowed_for_tls12() {
    use p256::ecdsa::signature::hazmat::PrehashSigner;
    use sha2::Digest;
    let mut seed = [0u8; 32];
    rng::fill(&mut seed).unwrap();
    let sk = p256::ecdsa::SigningKey::from_slice(&seed).unwrap();
    let pk = sk.verifying_key().to_sec1_point(false);
    let msg = b"ServerKeyExchange params";
    let sig: p256::ecdsa::Signature = sk.sign_prehash(&sha2::Sha384::digest(msg)).unwrap();
    let der = sig.to_der();
    let algs = crate::verify::ALGORITHMS;
    let (_, p384_sha384_family) = algs
        .mapping
        .iter()
        .find(|(s, _)| *s == rustls::SignatureScheme::ECDSA_NISTP384_SHA384)
        .unwrap();
    // One of the algorithms mapped to the SHA-384 scheme accepts a P-256 key.
    let ok = p384_sha384_family.iter().any(|a| {
        a.public_key_alg_id() == rustls::pki_types::alg_id::ECDSA_P256
            && a.verify_signature(pk.as_bytes(), msg, der.as_bytes())
                .is_ok()
    });
    assert!(ok);
    // Tampered message is refused.
    assert!(p384_sha384_family.iter().all(|a| a
        .verify_signature(pk.as_bytes(), b"tampered", der.as_bytes())
        .is_err()));
}

#[test]
fn server_keys_are_not_loaded_by_this_provider() {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(Vec::new()));
    assert!(crate::provider()
        .key_provider
        .load_private_key(key)
        .is_err());
}

// ── Handshakes against rustls + ring ────────────────────────────────────────

const NAME: &str = "exo-test.local";

#[derive(Debug)]
struct FixedTime(u64);

impl TimeProvider for FixedTime {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(core::time::Duration::from_secs(
            self.0,
        )))
    }
}

/// 2027-01-01T00:00:00Z, inside the generated certificates' validity window.
const VALID_TIME: u64 = 1_798_761_600;
/// 2020-01-01T00:00:00Z, before `not_before`.
const TOO_EARLY: u64 = 1_577_836_800;

struct Chain {
    ca: CertificateDer<'static>,
    leaf: CertificateDer<'static>,
    leaf_key: PrivateKeyDer<'static>,
}

fn params(cn: &str, ca: bool) -> rcgen::CertificateParams {
    let mut p = rcgen::CertificateParams::new(if ca {
        Vec::new()
    } else {
        alloc::vec![alloc::string::String::from(NAME)]
    })
    .unwrap();
    p.distinguished_name.push(rcgen::DnType::CommonName, cn);
    p.not_before = rcgen::date_time_ymd(2026, 12, 1);
    p.not_after = rcgen::date_time_ymd(2126, 12, 1);
    if ca {
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        p.key_usages = alloc::vec![rcgen::KeyUsagePurpose::KeyCertSign];
    } else {
        p.extended_key_usages = alloc::vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    }
    p
}

fn chain(ca_key: rcgen::KeyPair, leaf_key: rcgen::KeyPair) -> Chain {
    let ca = params("Exo Test CA", true).self_signed(&ca_key).unwrap();
    let leaf = params(NAME, false)
        .signed_by(&leaf_key, &ca, &ca_key)
        .unwrap();
    Chain {
        ca: ca.der().clone(),
        leaf: leaf.der().clone(),
        leaf_key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    }
}

/// CA on P-384 signing a P-256 leaf: exercises both ECDSA verifiers.
fn ecdsa_chain() -> Chain {
    chain(
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap(),
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap(),
    )
}

fn ed25519_chain() -> Chain {
    chain(
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap(),
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap(),
    )
}

fn rsa_key(bits: usize) -> rcgen::KeyPair {
    use rsa::pkcs8::EncodePrivateKey;
    let mut seed = [0u8; 32];
    rng::fill(&mut seed).unwrap();
    let key = rsa::PrivateKey::new(&mut TestRng::new(seed), bits).unwrap();
    let der = key.to_pkcs8_der().unwrap();
    let der = PrivatePkcs8KeyDer::from(der.as_bytes().to_vec());
    rcgen::KeyPair::from_pkcs8_der_and_sign_algo(&der, &rcgen::PKCS_RSA_SHA256).unwrap()
}

fn rsa_chain() -> Chain {
    chain(rsa_key(3072), rsa_key(2048))
}

fn client_config(ca: &CertificateDer<'static>, time: u64) -> ClientConfig {
    let mut roots = RootCertStore::empty();
    roots.add(ca.clone()).unwrap();
    ClientConfig::builder_with_details(Arc::new(crate::provider()), Arc::new(FixedTime(time)))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// The rustls `ring` provider, used only as an independent peer in host tests.
#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecates ring::default_provider for lacking post-quantum \
              groups; irrelevant for an interop peer in host tests"
)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn ring_server(
    chain: &Chain,
    suites: Option<&[rustls::SupportedCipherSuite]>,
    tls12_only: bool,
) -> ServerConfig {
    let mut provider = ring_provider();
    if let Some(suites) = suites {
        provider.cipher_suites = suites.to_vec();
    }
    let builder = ServerConfig::builder_with_provider(Arc::new(provider));
    let builder = if tls12_only {
        builder
            .with_protocol_versions(&[&rustls::version::TLS12])
            .unwrap()
    } else {
        builder.with_safe_default_protocol_versions().unwrap()
    };
    builder
        .with_no_client_auth()
        .with_single_cert(
            alloc::vec![chain.leaf.clone(), chain.ca.clone()],
            chain.leaf_key.clone_key(),
        )
        .unwrap()
}

/// Pumps records between both ends until the handshake ends, then echoes data.
fn handshake(
    client: ClientConfig,
    server: ServerConfig,
    name: &str,
) -> Result<rustls::CipherSuite, rustls::Error> {
    let mut c = ClientConnection::new(
        Arc::new(client),
        ServerName::try_from(alloc::string::String::from(name)).unwrap(),
    )?;
    let mut s = ServerConnection::new(Arc::new(server))?;
    for _ in 0..32 {
        let mut buf = Vec::new();
        c.write_tls(&mut buf).unwrap();
        if !buf.is_empty() {
            s.read_tls(&mut &buf[..]).unwrap();
            s.process_new_packets()?;
        }
        let mut buf = Vec::new();
        s.write_tls(&mut buf).unwrap();
        if !buf.is_empty() {
            c.read_tls(&mut &buf[..]).unwrap();
            c.process_new_packets()?;
        }
        if !c.is_handshaking() && !s.is_handshaking() {
            break;
        }
    }
    assert!(!c.is_handshaking(), "handshake did not complete");

    // Application data both ways through our AEAD.
    c.writer().write_all(b"GET / exo").unwrap();
    let mut buf = Vec::new();
    c.write_tls(&mut buf).unwrap();
    s.read_tls(&mut &buf[..]).unwrap();
    s.process_new_packets()?;
    let mut got = [0u8; 9];
    s.reader().read_exact(&mut got).unwrap();
    assert_eq!(&got, b"GET / exo");
    s.writer().write_all(b"200 OK").unwrap();
    let mut buf = Vec::new();
    s.write_tls(&mut buf).unwrap();
    c.read_tls(&mut &buf[..]).unwrap();
    c.process_new_packets()?;
    let mut got = [0u8; 6];
    c.reader().read_exact(&mut got).unwrap();
    assert_eq!(&got, b"200 OK");

    Ok(c.negotiated_cipher_suite().unwrap().suite())
}

fn ring_suite(suite: rustls::CipherSuite) -> rustls::SupportedCipherSuite {
    *rustls::crypto::ring::ALL_CIPHER_SUITES
        .iter()
        .find(|s| s.suite() == suite)
        .unwrap()
}

#[test]
fn tls13_every_suite_with_every_certificate_family() {
    use rustls::CipherSuite as C;
    let chains = [ecdsa_chain(), ed25519_chain(), rsa_chain()];
    for chain in &chains {
        for suite in [
            C::TLS13_CHACHA20_POLY1305_SHA256,
            C::TLS13_AES_256_GCM_SHA384,
            C::TLS13_AES_128_GCM_SHA256,
        ] {
            let server = ring_server(chain, Some(&[ring_suite(suite)]), false);
            let got = handshake(client_config(&chain.ca, VALID_TIME), server, NAME).unwrap();
            assert_eq!(got, suite);
        }
    }
}

#[test]
fn tls12_chacha20_with_ecdsa_and_rsa() {
    use rustls::CipherSuite as C;
    for (chain, suite) in [
        (
            ecdsa_chain(),
            C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        ),
        (rsa_chain(), C::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256),
    ] {
        let server = ring_server(&chain, Some(&[ring_suite(suite)]), true);
        assert_eq!(
            handshake(client_config(&chain.ca, VALID_TIME), server, NAME).unwrap(),
            suite
        );
    }
}

#[test]
fn secp256r1_key_exchange_against_ring() {
    let chain = ecdsa_chain();
    let mut provider = ring_provider();
    provider.kx_groups = alloc::vec![rustls::crypto::ring::kx_group::SECP256R1];
    let server = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            alloc::vec![chain.leaf.clone(), chain.ca.clone()],
            chain.leaf_key.clone_key(),
        )
        .unwrap();
    handshake(client_config(&chain.ca, VALID_TIME), server, NAME).unwrap();
}

#[test]
fn wrong_name_is_refused() {
    let chain = ecdsa_chain();
    let err = handshake(
        client_config(&chain.ca, VALID_TIME),
        ring_server(&chain, None, false),
        "other.local",
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName)
                | rustls::Error::InvalidCertificate(
                    rustls::CertificateError::NotValidForNameContext { .. }
                )
        ),
        "{err:?}"
    );
}

#[test]
fn certificate_before_not_before_is_refused() {
    let chain = ecdsa_chain();
    let err = handshake(
        client_config(&chain.ca, TOO_EARLY),
        ring_server(&chain, None, false),
        NAME,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidYet)
                | rustls::Error::InvalidCertificate(
                    rustls::CertificateError::NotValidYetContext { .. }
                )
        ),
        "{err:?}"
    );
}

#[test]
fn unknown_root_is_refused() {
    // Same CA name, different key: the leaf's signature must not verify.
    let chain = ecdsa_chain();
    let other = ecdsa_chain();
    let err = handshake(
        client_config(&other.ca, VALID_TIME),
        ring_server(&chain, None, false),
        NAME,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            rustls::Error::InvalidCertificate(
                rustls::CertificateError::BadSignature | rustls::CertificateError::UnknownIssuer
            )
        ),
        "{err:?}"
    );
}

#[test]
fn verifier_advertises_our_algorithms_only() {
    let roots = {
        let mut r = RootCertStore::empty();
        r.add(ecdsa_chain().ca).unwrap();
        Arc::new(r)
    };
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
        roots,
        Arc::new(crate::provider()),
    )
    .build()
    .unwrap();
    let schemes = verifier.supported_verify_schemes();
    assert!(schemes.contains(&rustls::SignatureScheme::ED25519));
    assert!(schemes.contains(&rustls::SignatureScheme::RSA_PSS_SHA256));
    assert!(!schemes.contains(&rustls::SignatureScheme::RSA_PKCS1_SHA1));
}

/// Deterministic ChaCha-free PRNG for RSA key generation in tests only
/// (seeded from the host OS); `rsa` needs a `TryCryptoRng`.
struct TestRng(sha2::Sha256, u64);

impl TestRng {
    fn new(seed: [u8; 32]) -> Self {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        h.update(seed);
        Self(h, 0)
    }
}

impl TestRng {
    fn fill(&mut self, dest: &mut [u8]) {
        use sha2::Digest;
        for chunk in dest.chunks_mut(32) {
            let mut h = self.0.clone();
            h.update(self.1.to_le_bytes());
            self.1 += 1;
            let out = h.finalize();
            chunk.copy_from_slice(&out[..chunk.len()]);
        }
    }
}

impl rsa::rand_core::TryRng for TestRng {
    type Error = core::convert::Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        let mut b = [0u8; 4];
        self.fill(&mut b);
        Ok(u32::from_le_bytes(b))
    }
    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        let mut b = [0u8; 8];
        self.fill(&mut b);
        Ok(u64::from_le_bytes(b))
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        self.fill(dest);
        Ok(())
    }
}

impl rsa::rand_core::TryCryptoRng for TestRng {}
