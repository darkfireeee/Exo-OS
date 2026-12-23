//! `net-pacts` — network policy compiler (network/TLS plan, phase 4).

use std::fs;
use std::process::ExitCode;

use exo_netpolicy::pacts::Policy;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, src, out] if cmd == "pack" => pack(src, out),
        [cmd, file] if cmd == "image-id" => image_id(file),
        _ => {
            eprintln!("usage : net-pacts pack <source> <out>");
            eprintln!("        net-pacts image-id <executable as staged in the rootfs>");
            ExitCode::from(2)
        }
    }
}

fn pack(src_path: &str, out_path: &str) -> ExitCode {
    let src = match fs::read_to_string(src_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("lecture de '{src_path}' impossible : {e}");
            return ExitCode::from(1);
        }
    };
    let policy = match Policy::from_source(&src) {
        Ok(p) => p,
        Err((0, why)) => {
            eprintln!("{src_path} : {why}");
            return ExitCode::from(1);
        }
        Err((line, why)) => {
            eprintln!("{src_path}:{line} : {why}");
            return ExitCode::from(1);
        }
    };
    let body = policy.encode();
    // The binary must read back to the same policy (format self-check).
    if Policy::parse_body(&body).as_ref() != Ok(&policy) {
        eprintln!("erreur interne : le format EXOPACT1 ne relit pas la politique");
        return ExitCode::from(1);
    }
    if let Err(e) = fs::write(out_path, &body) {
        eprintln!("écriture de '{out_path}' impossible : {e}");
        return ExitCode::from(1);
    }
    println!(
        "{out_path} : {} pacts, {} resolvers, {} octets (non signé : kernel-signer sign)",
        policy.pacts.len(),
        policy.resolvers.len(),
        body.len()
    );
    ExitCode::SUCCESS
}

fn image_id(path: &str) -> ExitCode {
    match fs::read(path) {
        Ok(bytes) => {
            println!("{}", blake3::hash(&bytes).to_hex());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("lecture de '{path}' impossible : {e}");
            ExitCode::from(1)
        }
    }
}
