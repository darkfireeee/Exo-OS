#![allow(dead_code, unused_imports)]

pub mod types;
pub mod util;
pub mod terminal;
pub mod builtins;
pub mod exec;
pub mod rights;
pub mod shell;

use types::*;
use util::*;
use terminal::*;
use builtins::*;
use exec::*;

#[allow(unused_unsafe)]
fn seed_default_wayland_env() {
    unsafe {
        // SAFETY: one thread. `SYS_GETUID` has no argument.
        let (user, home) = if exo_syscall_abi::syscall0(exo_syscall_abi::SYS_GETUID) == 0 { ("root", "/root") } else { ("user", "/home/user") };
        for (name, value) in [("USER", user), ("HOME", home)] {
            if std::env::var_os(name).is_none() {
                std::env::set_var(name, value);
            }
        }
        if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
            std::env::set_var("XDG_RUNTIME_DIR", "/run/user");
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
        }
    }
}

fn main() {
    let mut state = ShellState::new();
    if let Some(status) = shell::run_arguments(&mut state) {
        std::process::exit(status);
    }
    attach_stdio_to_tty();
    register_readiness_endpoint();
    ensure_input_ready();
    ignore_signals();
    seed_default_wayland_env();
    crate::terminal::register_exosh_wayland_surface();

    write_all(b"\x0cExo-OS userspace console ready\n");
    write_all(b"Target: x86_64-unknown-exo (Rust std + wayland-rs 0.31.11)\n");
    write_all(b"Services launched by init_server. Type 'help' or 'exo wayland'.\n\n");

    loop {
        let command = read_command(&mut state);
        if !command.is_empty() {
            shell::run_typed(&command, &mut state, read_command);
        }
    }
}

/// A line of the keyboard, without spaces around it.
fn read_command(state: &mut ShellState) -> Vec<u8> {
    let mut line = [0u8; LINE_MAX];
    let len = read_line_interactive(&mut line, state);
    let command = trim(&line[..len]);
    if !command.is_empty() {
        state.remember(command);
    }
    command.to_vec()
}
