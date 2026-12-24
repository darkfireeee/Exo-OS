//! The keys are those that an independent TLS stack exports from the same session.

use std::sync::{Arc, Mutex};

use exo_nts::ke::{Keys, ALPN};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, KeyLog, RootCertStore, ServerConfig, ServerConnection};

#[derive(Debug, Default)]
struct Exporter(Mutex<Vec<u8>>);

impl KeyLog for Exporter {
    fn log(&self, label: &str, _client_random: &[u8], secret: &[u8]) {
        if label == "EXPORTER_SECRET" {
            *self.0.lock().unwrap() = secret.to_vec();
        }
    }
}

#[test]
fn same_keys_as_rustls_for_every_suite() {
    let suites = rustls::crypto::ring::default_provider().cipher_suites;
    let mut sizes = Vec::new();
    for suite in suites.into_iter().filter(|suite| suite.tls13().is_some()) {
        let mut provider = rustls::crypto::ring::default_provider();
        provider.cipher_suites = vec![suite];
        let provider = Arc::new(provider);
        let cert = rcgen::generate_simple_self_signed(vec!["time.test".into()]).unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
        let mut roots = RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let mut server = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key)
            .unwrap();
        server.alpn_protocols = vec![ALPN.to_vec()];
        let mut client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.alpn_protocols = vec![ALPN.to_vec()];
        let exporter = Arc::new(Exporter::default());
        client.key_log = exporter.clone();

        let mut client = ClientConnection::new(Arc::new(client), ServerName::try_from("time.test").unwrap()).unwrap();
        let mut server = ServerConnection::new(Arc::new(server)).unwrap();
        while client.is_handshaking() || server.is_handshaking() {
            let mut wire = Vec::new();
            client.write_tls(&mut wire).unwrap();
            server.read_tls(&mut &wire[..]).unwrap();
            server.process_new_packets().unwrap();
            wire.clear();
            server.write_tls(&mut wire).unwrap();
            client.read_tls(&mut &wire[..]).unwrap();
            client.process_new_packets().unwrap();
        }
        let secret = exporter.0.lock().unwrap().clone();
        sizes.push(secret.len());
        let keys = Keys::from_exporter_secret(&secret).unwrap();
        let expected = |direction: u8| {
            server.export_keying_material([0; 32], b"EXPORTER-network-time-security", Some(&[0, 0, 0, 15, direction])).unwrap()
        };
        assert!(keys.to_server == expected(0) && keys.to_client == expected(1), "{suite:?}");
    }
    sizes.sort();
    sizes.dedup();
    assert_eq!(sizes, [32, 48], "both hashes were used");
    assert!(Keys::from_exporter_secret(&[0; 16]).is_none());
}
