//! HMAC-SHA-256 / HMAC-SHA-384 (TLS 1.3 HKDF, TLS 1.2 PRF).

use alloc::boxed::Box;

use hmac::{Hmac, KeyInit, Mac};
use rustls::crypto::hmac::{Hmac as RustlsHmac, Key, Tag};

macro_rules! sha2_hmac {
    ($name:ident, $key:ident, $digest:ty, $len:expr) => {
        pub(crate) struct $name;

        impl RustlsHmac for $name {
            fn with_key(&self, key: &[u8]) -> Box<dyn Key> {
                // HMAC accepts keys of any length (RFC 2104); this cannot fail.
                let mac = <Hmac<$digest> as KeyInit>::new_from_slice(key)
                    .expect("HMAC accepts any key length");
                Box::new($key(mac))
            }

            fn hash_output_len(&self) -> usize {
                $len
            }
        }

        struct $key(Hmac<$digest>);

        impl Key for $key {
            fn sign_concat(&self, first: &[u8], middle: &[&[u8]], last: &[u8]) -> Tag {
                let mut ctx = self.0.clone();
                ctx.update(first);
                for m in middle {
                    ctx.update(m);
                }
                ctx.update(last);
                Tag::new(&ctx.finalize().into_bytes()[..])
            }

            fn tag_len(&self) -> usize {
                $len
            }
        }
    };
}

sha2_hmac!(Sha256Hmac, Sha256HmacKey, sha2::Sha256, 32);
sha2_hmac!(Sha384Hmac, Sha384HmacKey, sha2::Sha384, 48);
