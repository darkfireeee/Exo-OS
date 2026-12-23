//! SHA-256 / SHA-384 for the TLS transcript.

use alloc::boxed::Box;

use rustls::crypto::hash::{Context, Hash, HashAlgorithm, Output};
use sha2::Digest;

macro_rules! sha2_hash {
    ($name:ident, $ctx:ident, $digest:ty, $alg:expr, $len:expr) => {
        pub(crate) struct $name;

        impl Hash for $name {
            fn start(&self) -> Box<dyn Context> {
                Box::new($ctx(<$digest>::new()))
            }

            fn hash(&self, data: &[u8]) -> Output {
                Output::new(&<$digest>::digest(data)[..])
            }

            fn algorithm(&self) -> HashAlgorithm {
                $alg
            }

            fn output_len(&self) -> usize {
                $len
            }
        }

        struct $ctx($digest);

        impl Context for $ctx {
            fn fork_finish(&self) -> Output {
                Output::new(&self.0.clone().finalize()[..])
            }

            fn fork(&self) -> Box<dyn Context> {
                Box::new(Self(self.0.clone()))
            }

            fn finish(self: Box<Self>) -> Output {
                Output::new(&self.0.finalize()[..])
            }

            fn update(&mut self, data: &[u8]) {
                self.0.update(data);
            }
        }
    };
}

sha2_hash!(
    Sha256,
    Sha256Context,
    sha2::Sha256,
    HashAlgorithm::SHA256,
    32
);
sha2_hash!(
    Sha384,
    Sha384Context,
    sha2::Sha384,
    HashAlgorithm::SHA384,
    48
);
