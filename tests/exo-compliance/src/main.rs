mod inet;
mod posix_files;
mod runner;
mod runtime;
mod signals;
mod unix;

pub(crate) use unix::t4_wayland_live_ipc;

use raw::*;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{
    Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs, UdpSocket,
};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Condvar, Mutex, Once, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use runner::{run_case, run_helper, run_self_check, run_supervisor};

mod advice;
mod connections;
mod balance;
mod cores;
mod crowd;
mod devices;
mod given_files;
mod inet6;
mod ipc_speed;
mod links;
mod large;
mod ngav;
mod numbers;
mod phoenix_qualification;
mod place;
mod raw;
mod registers;
mod scaling;
mod security_and_phoenix;
mod shared_files;
mod stopped;
mod short_calls;
mod side_doors;
mod standing;
mod streams;
mod threads;
mod timers;
mod together;

const SELF_BIN: &str = "/bin/exo-compliance-runner";

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() >= 3 && args[1] == "--case" {
        let name = args[2].as_str();
        let res = run_case(name);
        match res {
            Ok(()) => std::process::exit(0),
            Err(msg) => {
                eprintln!("FAIL {name}: {msg}");
                std::process::exit(1);
            }
        }
    }
    if args.len() >= 3 && args[1] == "--helper" {
        run_helper(&args[2..]);
        return;
    }
    if args.len() >= 3 && args[1] == "--sec-helper" {
        security_and_phoenix::run_security_helper(&args[2..]);
    }
    if args.len() >= 3 && args[1] == "--qual-helper" {
        phoenix_qualification::run_qual_helper(&args[2..]);
    }
    if args.len() >= 2 && args[1] == "--phoenix-qual" {
        let exit_qemu = args.iter().any(|a| a == "--exit-qemu");
        let suite = args
            .windows(2)
            .find(|w| w[0] == "--suite")
            .map(|w| w[1].as_str())
            .unwrap_or("all");
        phoenix_qualification::run_phoenix_qualification(suite, exit_qemu);
    }
    if args.len() >= 3 && args[1] == "--net-vtd-e2e" {
        let target = args[2].as_str();
        let with_soft = args.iter().any(|a| a == "--with-soft-phoenix");
        let with_cold = args.iter().any(|a| a == "--with-cold-respawn");
        let exit_qemu = args.iter().any(|a| a == "--exit-qemu");
        phoenix_qualification::run_net_vtd_e2e(target, with_soft, with_cold, exit_qemu);
    }
    if args.len() >= 2 && args[1] == "--security-audit" {
        let exit_qemu = args.iter().any(|a| a == "--exit-qemu");
        security_and_phoenix::run_security_audit(exit_qemu);
    }
    if args.len() >= 2 && args[1] == "--phoenix-bench-a" {
        security_and_phoenix::run_phoenix_bench(false);
    }
    if args.len() >= 2 && args[1] == "--phoenix-bench-b" {
        security_and_phoenix::run_phoenix_bench(true);
    }
    if args.len() >= 2 && args[1] == "--places" {
        println!("{}", standing::own_places().map(|place| format!("{place:x}")).join(" "));
        std::process::exit(0);
    }
    if args.len() >= 2 && args[1] == "--self-check" {
        match run_self_check() {
            Ok(msg) => {
                println!("{msg}");
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("[EXO_SELF] FAIL: {err}");
                std::process::exit(1);
            }
        }
    }

    let exit_qemu = args.iter().any(|a| a == "--exit-qemu");
    run_supervisor(exit_qemu);
}
