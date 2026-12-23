//! Certificate and handshake signature verification (no signing).

use der::Reader;
use rsa::traits::PublicKeyParts;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{
    alg_id, AlgorithmIdentifier, InvalidSignature, SignatureVerificationAlgorithm,
};
use rustls::SignatureScheme;
use signature::Verifier;

pub(crate) static ALGORITHMS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[
        ECDSA_P256_SHA256,
        ECDSA_P384_SHA384,
        ECDSA_P256_SHA384,
        ECDSA_P384_SHA256,
        ED25519,
        RSA_PSS_SHA256,
        RSA_PSS_SHA384,
        RSA_PSS_SHA512,
        RSA_PKCS1_SHA256,
        RSA_PKCS1_SHA384,
        RSA_PKCS1_SHA512,
    ],
    mapping: &[
        // TLS 1.2 ties the ECDSA scheme to the hash only, not the curve: a P-256 key
        // may sign with SHA-384 (seen with OpenSSL servers). TLS 1.3 forbids the mix,
        // and rustls checks that itself. Same mapping as the rustls ring provider.
        (
            SignatureScheme::ECDSA_NISTP384_SHA384,
            &[ECDSA_P384_SHA384, ECDSA_P256_SHA384],
        ),
        (
            SignatureScheme::ECDSA_NISTP256_SHA256,
            &[ECDSA_P256_SHA256, ECDSA_P384_SHA256],
        ),
        (SignatureScheme::ED25519, &[ED25519]),
        (SignatureScheme::RSA_PSS_SHA512, &[RSA_PSS_SHA512]),
        (SignatureScheme::RSA_PSS_SHA384, &[RSA_PSS_SHA384]),
        (SignatureScheme::RSA_PSS_SHA256, &[RSA_PSS_SHA256]),
        (SignatureScheme::RSA_PKCS1_SHA512, &[RSA_PKCS1_SHA512]),
        (SignatureScheme::RSA_PKCS1_SHA384, &[RSA_PKCS1_SHA384]),
        (SignatureScheme::RSA_PKCS1_SHA256, &[RSA_PKCS1_SHA256]),
    ],
};

static ECDSA_P256_SHA256: &dyn SignatureVerificationAlgorithm = &EcdsaP256Sha256;
static ECDSA_P384_SHA384: &dyn SignatureVerificationAlgorithm = &EcdsaP384Sha384;
static ECDSA_P256_SHA384: &dyn SignatureVerificationAlgorithm = &EcdsaP256Sha384;
static ECDSA_P384_SHA256: &dyn SignatureVerificationAlgorithm = &EcdsaP384Sha256;
static ED25519: &dyn SignatureVerificationAlgorithm = &Ed25519;
static RSA_PSS_SHA256: &dyn SignatureVerificationAlgorithm = &RsaPssSha256;
static RSA_PSS_SHA384: &dyn SignatureVerificationAlgorithm = &RsaPssSha384;
static RSA_PSS_SHA512: &dyn SignatureVerificationAlgorithm = &RsaPssSha512;
static RSA_PKCS1_SHA256: &dyn SignatureVerificationAlgorithm = &RsaPkcs1Sha256;
static RSA_PKCS1_SHA384: &dyn SignatureVerificationAlgorithm = &RsaPkcs1Sha384;
static RSA_PKCS1_SHA512: &dyn SignatureVerificationAlgorithm = &RsaPkcs1Sha512;

#[derive(Debug)]
struct EcdsaP256Sha256;

impl SignatureVerificationAlgorithm for EcdsaP256Sha256 {
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ECDSA_P256
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ECDSA_SHA256
    }

    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        let key =
            p256::ecdsa::VerifyingKey::from_sec1_bytes(public_key).map_err(|_| InvalidSignature)?;
        let sig = p256::ecdsa::Signature::from_der(signature).map_err(|_| InvalidSignature)?;
        key.verify(message, &sig).map_err(|_| InvalidSignature)
    }
}

#[derive(Debug)]
struct EcdsaP384Sha384;

impl SignatureVerificationAlgorithm for EcdsaP384Sha384 {
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ECDSA_P384
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ECDSA_SHA384
    }

    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        let key =
            p384::ecdsa::VerifyingKey::from_sec1_bytes(public_key).map_err(|_| InvalidSignature)?;
        let sig = p384::ecdsa::Signature::from_der(signature).map_err(|_| InvalidSignature)?;
        key.verify(message, &sig).map_err(|_| InvalidSignature)
    }
}

/// ECDSA over `$curve` with a hash other than the curve's default.
macro_rules! ecdsa_prehash_verify {
    ($name:ident, $curve:ident, $key_alg:expr, $sig_alg:expr, $digest:ty) => {
        #[derive(Debug)]
        struct $name;

        impl SignatureVerificationAlgorithm for $name {
            fn public_key_alg_id(&self) -> AlgorithmIdentifier {
                $key_alg
            }

            fn signature_alg_id(&self) -> AlgorithmIdentifier {
                $sig_alg
            }

            fn verify_signature(
                &self,
                public_key: &[u8],
                message: &[u8],
                signature: &[u8],
            ) -> Result<(), InvalidSignature> {
                use sha2::Digest;
                use signature::hazmat::PrehashVerifier;
                let key = $curve::ecdsa::VerifyingKey::from_sec1_bytes(public_key)
                    .map_err(|_| InvalidSignature)?;
                let sig =
                    $curve::ecdsa::Signature::from_der(signature).map_err(|_| InvalidSignature)?;
                let prehash = <$digest>::digest(message);
                key.verify_prehash(&prehash, &sig)
                    .map_err(|_| InvalidSignature)
            }
        }
    };
}

ecdsa_prehash_verify!(
    EcdsaP256Sha384,
    p256,
    alg_id::ECDSA_P256,
    alg_id::ECDSA_SHA384,
    sha2::Sha384
);
ecdsa_prehash_verify!(
    EcdsaP384Sha256,
    p384,
    alg_id::ECDSA_P384,
    alg_id::ECDSA_SHA256,
    sha2::Sha256
);

#[derive(Debug)]
struct Ed25519;

impl SignatureVerificationAlgorithm for Ed25519 {
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ED25519
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ED25519
    }

    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        let key: &[u8; 32] = public_key.try_into().map_err(|_| InvalidSignature)?;
        let key = ed25519_dalek::VerifyingKey::from_bytes(key).map_err(|_| InvalidSignature)?;
        let sig = ed25519_dalek::Signature::from_slice(signature).map_err(|_| InvalidSignature)?;
        key.verify_strict(message, &sig)
            .map_err(|_| InvalidSignature)
    }
}

/// Smallest RSA modulus accepted, as in rustls-webpki's `ring`/`aws-lc-rs` backends.
const RSA_MIN_MODULUS_BITS: usize = 2048;

macro_rules! rsa_verify {
    ($name:ident, $sig_alg:expr, $scheme:ident, $digest:ty) => {
        #[derive(Debug)]
        struct $name;

        impl SignatureVerificationAlgorithm for $name {
            fn public_key_alg_id(&self) -> AlgorithmIdentifier {
                alg_id::RSA_ENCRYPTION
            }

            fn signature_alg_id(&self) -> AlgorithmIdentifier {
                $sig_alg
            }

            fn verify_signature(
                &self,
                public_key: &[u8],
                message: &[u8],
                signature: &[u8],
            ) -> Result<(), InvalidSignature> {
                let key = decode_rsa_public_key(public_key)?;
                let sig =
                    rsa::$scheme::Signature::try_from(signature).map_err(|_| InvalidSignature)?;
                rsa::$scheme::VerifyingKey::<$digest>::new(key)
                    .verify(message, &sig)
                    .map_err(|_| InvalidSignature)
            }
        }
    };
}

rsa_verify!(RsaPssSha256, alg_id::RSA_PSS_SHA256, pss, sha2::Sha256);
rsa_verify!(RsaPssSha384, alg_id::RSA_PSS_SHA384, pss, sha2::Sha384);
rsa_verify!(RsaPssSha512, alg_id::RSA_PSS_SHA512, pss, sha2::Sha512);
rsa_verify!(
    RsaPkcs1Sha256,
    alg_id::RSA_PKCS1_SHA256,
    pkcs1v15,
    sha2::Sha256
);
rsa_verify!(
    RsaPkcs1Sha384,
    alg_id::RSA_PKCS1_SHA384,
    pkcs1v15,
    sha2::Sha384
);
rsa_verify!(
    RsaPkcs1Sha512,
    alg_id::RSA_PKCS1_SHA512,
    pkcs1v15,
    sha2::Sha512
);

/// `public_key` is the subjectPublicKey content: an `RSAPublicKey ::= SEQUENCE { n, e }`.
pub(crate) fn decode_rsa_public_key(public_key: &[u8]) -> Result<rsa::PublicKey, InvalidSignature> {
    let mut reader = der::SliceReader::new(public_key).map_err(|_| InvalidSignature)?;
    let (n, e) = reader
        .sequence(|r| {
            let n: der::asn1::UintRef<'_> = r.decode()?;
            let e: der::asn1::UintRef<'_> = r.decode()?;
            Ok::<_, der::Error>((n, e))
        })
        .map_err(|_| InvalidSignature)?;
    reader.finish().map_err(|_| InvalidSignature)?;
    // Public values: variable-time conversion is fine here.
    let key = rsa::PublicKey::new(
        rsa::BoxedUint::from_be_slice_vartime(n.as_bytes()),
        rsa::BoxedUint::from_be_slice_vartime(e.as_bytes()),
    )
    .map_err(|_| InvalidSignature)?;
    if (key.n().bit_width_vartime() as usize) < RSA_MIN_MODULUS_BITS {
        return Err(InvalidSignature);
    }
    Ok(key)
}
