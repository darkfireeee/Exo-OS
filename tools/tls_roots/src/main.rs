//! `tls-roots pack <bundle.pem> <out.roots>` — EXOROOT1 trust-anchor packer.
//!
//! Format (little-endian), parsed by `exo_tls_client::load_signed_roots`:
//!   magic "EXOROOT1" (8) | count u32 | count × (len u32 | DER certificate)
//! The file is then signed in place by `kernel-signer sign <out> --seed …`.

use std::fs;
use std::process::ExitCode;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::CertificateDer;

const MAGIC: &[u8; 8] = b"EXOROOT1";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, pem, out] if cmd == "pack" => pack(pem, out),
        _ => {
            eprintln!("usage : tls-roots pack <bundle.pem> <out.roots>");
            ExitCode::from(2)
        }
    }
}

fn pack(pem_path: &str, out_path: &str) -> ExitCode {
    let pem = match fs::read(pem_path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("lecture de '{pem_path}' impossible : {e}");
            return ExitCode::from(1);
        }
    };
    let mut certs = Vec::new();
    for cert in CertificateDer::pem_slice_iter(&pem) {
        match cert {
            Ok(c) => certs.push(c),
            Err(e) => {
                eprintln!("bloc PEM invalide dans '{pem_path}' : {e:?}");
                return ExitCode::from(1);
            }
        }
    }
    if certs.is_empty() {
        eprintln!("aucun certificat dans '{pem_path}'");
        return ExitCode::from(1);
    }
    let mut out = Vec::with_capacity(16 + certs.iter().map(|c| c.len() + 4).sum::<usize>());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(certs.len() as u32).to_le_bytes());
    for c in &certs {
        out.extend_from_slice(&(c.len() as u32).to_le_bytes());
        out.extend_from_slice(c);
    }
    if let Err(e) = fs::write(out_path, &out) {
        eprintln!("écriture de '{out_path}' impossible : {e}");
        return ExitCode::from(1);
    }
    println!(
        "{} certificats empaquetés dans {out_path} ({} octets, non signé)",
        certs.len(),
        out.len()
    );
    ExitCode::SUCCESS
}
