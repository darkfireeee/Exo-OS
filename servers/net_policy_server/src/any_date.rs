//! Certificates while the date of this machine may be wrong.
//!
//! A clock that is ahead makes every certificate look expired: the time servers could never be asked
//! for the right date. Everything of their certificate is checked at once except the date, that is
//! checked afterwards, against the one that they give ([`AnyDate::is_valid_at`]). A server whose
//! certificate has expired can then only give a date at which it was still good.

use std::sync::{Arc, Mutex};
use std::vec::Vec;

use exo_tls_client::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use exo_tls_client::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use exo_tls_client::rustls::{CertificateError, DigitallySignedStruct, Error, SignatureScheme};

#[derive(Debug)]
struct Seen {
    server: CertificateDer<'static>,
    others: Vec<CertificateDer<'static>>,
    name: ServerName<'static>,
}

#[derive(Debug)]
pub struct AnyDate {
    inner: Arc<dyn ServerCertVerifier>,
    seen: Mutex<Option<Seen>>,
}

impl AnyDate {
    pub fn new(inner: Arc<dyn ServerCertVerifier>) -> Arc<Self> {
        Arc::new(Self { inner, seen: Mutex::new(None) })
    }

    /// True if the certificates seen were good at this date, in seconds since 1970.
    pub fn is_valid_at(&self, date: u64) -> bool {
        let date = UnixTime::since_unix_epoch(core::time::Duration::from_secs(date));
        self.seen.lock().is_ok_and(|seen| {
            seen.as_ref().is_some_and(|seen| self.inner.verify_server_cert(&seen.server, &seen.others, &seen.name, &[], date).is_ok())
        })
    }
}

impl ServerCertVerifier for AnyDate {
    fn verify_server_cert(
        &self,
        server: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        /// Each certificate of the chain has its own dates.
        const TRIES: usize = 8;
        let mut date = now;
        for _ in 0..TRIES {
            match self.inner.verify_server_cert(server, others, name, ocsp, date) {
                Err(Error::InvalidCertificate(CertificateError::ExpiredContext { not_after, .. })) => date = not_after,
                Err(Error::InvalidCertificate(CertificateError::NotValidYetContext { not_before, .. })) => date = not_before,
                Ok(verified) => {
                    let seen = Seen {
                        server: server.clone().into_owned(),
                        others: others.iter().map(|other| other.clone().into_owned()).collect(),
                        name: name.to_owned(),
                    };
                    self.seen.lock().map_err(|_| Error::General("poisoned".into()))?.replace(seen);
                    return Ok(verified);
                }
                Err(error) => return Err(error),
            }
        }
        // The certificates were never all good at the same date.
        Err(Error::InvalidCertificate(CertificateError::Expired))
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two certificates, with the first and last date of each.
    #[derive(Debug)]
    struct Chain([(u64, u64); 2], Option<CertificateError>);

    fn at(date: u64) -> UnixTime {
        UnixTime::since_unix_epoch(core::time::Duration::from_secs(date))
    }

    impl ServerCertVerifier for Chain {
        fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], now: UnixTime) -> Result<ServerCertVerified, Error> {
            if let Some(error) = &self.1 {
                return Err(Error::InvalidCertificate(error.clone()));
            }
            for (first, last) in self.0 {
                if now.as_secs() > last {
                    return Err(Error::InvalidCertificate(CertificateError::ExpiredContext { time: now, not_after: at(last) }));
                }
                if now.as_secs() < first {
                    return Err(Error::InvalidCertificate(CertificateError::NotValidYetContext { time: now, not_before: at(first) }));
                }
            }
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
            Err(Error::General("refused".into()))
        }

        fn verify_tls13_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
            Err(Error::General("refused".into()))
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![SignatureScheme::ED25519]
        }
    }

    fn verify(chain: Chain, now: u64) -> (bool, Arc<AnyDate>) {
        let any = AnyDate::new(Arc::new(chain));
        let name = ServerName::try_from("time.test").unwrap();
        let ok = any.verify_server_cert(&CertificateDer::from(vec![1]), &[], &name, &[], at(now)).is_ok();
        (ok, any)
    }

    #[test]
    fn a_wrong_clock_does_not_hide_the_server_but_the_date_is_checked_after() {
        for now in [0, 99, 100, 150, 200, 201, u64::from(u32::MAX)] {
            let (ok, any) = verify(Chain([(100, 200), (50, 1000)], None), now);
            assert!(ok, "{now}");
            assert_eq!([99, 100, 200, 201].map(|date| any.is_valid_at(date)), [false, true, true, false]);
        }
        // Each one alone is not enough.
        let (ok, any) = verify(Chain([(100, 200), (180, 1000)], None), 5000);
        assert!(ok && any.is_valid_at(190) && !any.is_valid_at(150));
    }

    #[test]
    fn everything_else_is_refused_at_once() {
        for error in [CertificateError::UnknownIssuer, CertificateError::NotValidForName, CertificateError::BadSignature, CertificateError::Revoked] {
            let (ok, any) = verify(Chain([(0, 1000); 2], Some(error)), 500);
            assert!(!ok && !any.is_valid_at(500));
        }
        let (ok, any) = verify(Chain([(100, 200), (300, 400)], None), 150);
        assert!(!ok && !any.is_valid_at(150), "never good at the same date");
    }
}
