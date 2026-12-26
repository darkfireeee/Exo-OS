//! # servers/exosh
#![allow(dead_code, unused_imports)]
use core::cell::UnsafeCell;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use exo_syscall_abi as syscall;

use crate::types::*;
use crate::util::*;
use crate::terminal::*;
use crate::builtins::*;

/// Commands that the shell runs itself, without another process.
const BUILTINS: &[&str] = &[
    "help", "exo", "pwd", "cd", "ls", "touch", "tree",
    "stat", "history", "time", "dd", "sync", "meminfo", "syscall-stat", "ipc-stat",
    "shutdown", "poweroff", "reboot", "ping", "tcping", "netrate", "resolve", "tlsget", "tlsserve",
    "bench", "top", "ps", "kill", "clear", "beep", "chime", "calendar", "cal", "exo-calendar", "admin",
];

pub fn is_builtin(name: &[u8]) -> bool {
    BUILTINS.iter().any(|builtin| builtin.as_bytes() == name)
}

/// Runs one of `BUILTINS`. `rest`: the arguments, with quotes around those that need them.
pub fn run_builtin(cmd: &[u8], rest: &[u8], state: &mut ShellState) {
    if bytes_eq(cmd, b"help") {
        cmd_help();
    } else if bytes_eq(cmd, b"admin") {
        cmd_admin(rest, state);
    } else if bytes_eq(cmd, b"exo") {
        cmd_exo(rest, state);
    } else if bytes_eq(cmd, b"pwd") {
        cmd_pwd(state);
    } else if bytes_eq(cmd, b"cd") {
        cmd_cd(rest, state);
    } else if bytes_eq(cmd, b"ls") {
        cmd_ls(rest, state);
    } else if bytes_eq(cmd, b"touch") {
        cmd_touch(rest, state);
    } else if bytes_eq(cmd, b"tree") {
        cmd_tree(rest, state);
    } else if bytes_eq(cmd, b"stat") {
        cmd_stat(rest, state);
    } else if bytes_eq(cmd, b"history") {
        cmd_history(state);
    } else if bytes_eq(cmd, b"time") {
        cmd_time(rest, state);
    } else if bytes_eq(cmd, b"dd") {
        cmd_dd(rest, state);
    } else if bytes_eq(cmd, b"sync") {
        cmd_sync();
    } else if bytes_eq(cmd, b"meminfo") {
        cmd_meminfo();
    } else if bytes_eq(cmd, b"syscall-stat") {
        cmd_syscall_stat();
    } else if bytes_eq(cmd, b"ipc-stat") {
        cmd_ipc_stat();
    } else if bytes_eq(cmd, b"shutdown") || bytes_eq(cmd, b"poweroff") {
        cmd_shutdown();
    } else if bytes_eq(cmd, b"reboot") {
        cmd_reboot();
    } else if bytes_eq(cmd, b"ping") {
        cmd_ping(rest);
    } else if bytes_eq(cmd, b"tcping") {
        cmd_tcping(rest);
    } else if bytes_eq(cmd, b"netrate") {
        cmd_netrate(rest);
    } else if bytes_eq(cmd, b"resolve") {
        cmd_resolve(rest);
    } else if bytes_eq(cmd, b"tlsget") {
        cmd_tlsget(rest);
    } else if bytes_eq(cmd, b"tlsserve") {
        cmd_tlsserve(rest);
    } else if bytes_eq(cmd, b"bench") {
        cmd_bench(rest);
    } else if bytes_eq(cmd, b"top") || bytes_eq(cmd, b"ps") {
        cmd_top();
    } else if bytes_eq(cmd, b"kill") {
        cmd_kill(rest);
    } else if bytes_eq(cmd, b"clear") {
        write_all(b"\x0c");
    } else if bytes_eq(cmd, b"beep") {
        cmd_beep(rest);
    } else if bytes_eq(cmd, b"chime") {
        cmd_chime(rest);
    } else if bytes_eq(cmd, b"calendar") || bytes_eq(cmd, b"cal") || bytes_eq(cmd, b"exo-calendar") {
        cmd_calendar(rest);
    }
}

/// Executes an external binary, optionally confining the child via `SYS_EXO_PLEDGE (324)`
/// immediately before `execve` (used by `exo compat run`, S2.3).
pub fn run_external_with_pledge(
    line: &[u8],
    state: &mut ShellState,
    pledge: Option<(u64, u64)>,
) -> Result<(), ()> {
    let mut arg_storage = [[0u8; EXEC_ARG_MAX]; EXEC_MAX_ARGS];
    let mut argv = [0u64; EXEC_MAX_ARGS + 1];
    let mut argc = 0usize;

    let mut stdin_file = [0u8; PATH_MAX];
    let mut stdout_file = [0u8; PATH_MAX];
    let mut stderr_file = [0u8; PATH_MAX];
    let mut has_stdin = false;
    let mut has_stdout = false;
    let mut stdout_append = false;
    let mut has_stderr = false;

    let mut rest = line;
    loop {
        let (arg, tail) = next_arg(rest);
        if arg.is_empty() {
            break;
        }

        if bytes_eq(arg, b">") || bytes_eq(arg, b">>") {
            let (target, after_target) = next_arg(tail);
            if target.is_empty() {
                write_all(b"exosh: syntax error near unexpected token 'newline'\n");
                return Ok(());
            }
            let mut resolved = [0u8; PATH_MAX];
            if let Some(rlen) = absolute_path(state.cwd(), target, &mut resolved) {
                stdout_file[..rlen].copy_from_slice(&resolved[..rlen]);
                stdout_file[rlen] = 0;
                has_stdout = true;
                stdout_append = bytes_eq(arg, b">>");
            }
            rest = after_target;
            continue;
        } else if bytes_eq(arg, b"<") {
            let (target, after_target) = next_arg(tail);
            if target.is_empty() {
                write_all(b"exosh: syntax error near unexpected token 'newline'\n");
                return Ok(());
            }
            let mut resolved = [0u8; PATH_MAX];
            if let Some(rlen) = absolute_path(state.cwd(), target, &mut resolved) {
                stdin_file[..rlen].copy_from_slice(&resolved[..rlen]);
                stdin_file[rlen] = 0;
                has_stdin = true;
            }
            rest = after_target;
            continue;
        } else if bytes_eq(arg, b"2>") {
            let (target, after_target) = next_arg(tail);
            if target.is_empty() {
                write_all(b"exosh: syntax error near unexpected token 'newline'\n");
                return Ok(());
            }
            let mut resolved = [0u8; PATH_MAX];
            if let Some(rlen) = absolute_path(state.cwd(), target, &mut resolved) {
                stderr_file[..rlen].copy_from_slice(&resolved[..rlen]);
                stderr_file[rlen] = 0;
                has_stderr = true;
            }
            rest = after_target;
            continue;
        }

        if argc == EXEC_MAX_ARGS {
            write_all(b"exosh: too many arguments\n");
            return Ok(());
        }

        // Variable expansion ($?, $PWD, $HOME)
        if bytes_eq(arg, b"$?") {
            let mut num_buf = [0u8; 16];
            let nlen = u64_to_str(state.last_status as u64, &mut num_buf);
            arg_storage[argc][..nlen].copy_from_slice(&num_buf[..nlen]);
            arg_storage[argc][nlen] = 0;
        } else if bytes_eq(arg, b"$PWD") {
            let cwd = state.cwd();
            let nlen = cwd.len().min(EXEC_ARG_MAX - 1);
            arg_storage[argc][..nlen].copy_from_slice(&cwd[..nlen]);
            arg_storage[argc][nlen] = 0;
        } else if bytes_eq(arg, b"$HOME") {
            arg_storage[argc][0] = b'/';
            arg_storage[argc][1] = 0;
        } else {
            let n = arg.len().min(EXEC_ARG_MAX - 1);
            arg_storage[argc][..n].copy_from_slice(&arg[..n]);
            arg_storage[argc][n] = 0;
        }

        argv[argc] = arg_storage[argc].as_ptr() as u64;
        argc += 1;
        rest = tail;
    }
    if argc == 0 {
        return Ok(());
    }

    let mut exec_path = [0u8; PATH_MAX];
    let mut fallback_path = [0u8; PATH_MAX];
    let Some(exec_len) =
        external_command_path(&arg_storage[0], state, &mut exec_path, &mut fallback_path)
    else {
        return Err(());
    };

    let mut env_storage: std::vec::Vec<std::vec::Vec<u8>> = std::vec::Vec::new();
    let cwd = state.cwd();
    let cwd_len = cwd.len().min(PATH_MAX);
    let mut pwd_entry = std::vec::Vec::with_capacity(5 + cwd_len);
    pwd_entry.extend_from_slice(b"PWD=");
    pwd_entry.extend_from_slice(&cwd[..cwd_len]);
    pwd_entry.push(0);
    env_storage.push(pwd_entry);
    for (k, v) in std::env::vars_os() {
        let kb = k.as_encoded_bytes();
        if kb.is_empty() || kb == b"PWD" {
            continue;
        }
        let vb = v.as_encoded_bytes();
        let mut entry = std::vec::Vec::with_capacity(kb.len() + 1 + vb.len() + 1);
        entry.extend_from_slice(kb);
        entry.push(b'=');
        entry.extend_from_slice(vb);
        entry.push(0);
        env_storage.push(entry);
    }
    let mut envp: std::vec::Vec<u64> = std::vec::Vec::with_capacity(env_storage.len() + 1);
    for entry in &env_storage {
        envp.push(entry.as_ptr() as u64);
    }
    envp.push(0u64);

    exo_libc::fflush_all();
    let child = match std::os::exo::fork() {
        Ok(pid) => pid as i64,
        Err(e) => -(e as i64),
    };
    if child < 0 {
        print_errno(b"fork", child);
        return Ok(());
    }
    let has_group = !state.script.is_child;
    if child == 0 {
        if has_group {
            crate::shell::join_group(0, 0);
        }
        restore_signals();
        // Apply redirections
        if has_stdin {
            let fd = unsafe {
                syscall::syscall4(
                    syscall::SYS_OPENAT,
                    AT_FDCWD,
                    stdin_file.as_ptr() as u64,
                    syscall::O_RDONLY,
                    0,
                )
            };
            if fd >= 0 {
                unsafe {
                    let _ = syscall::syscall2(syscall::SYS_DUP2, fd as u64, STDIN);
                    let _ = syscall::syscall1(syscall::SYS_CLOSE, fd as u64);
                }
            }
        }
        if has_stdout {
            let flags = syscall::O_CREAT
                | syscall::O_WRONLY
                | if stdout_append {
                    syscall::O_APPEND
                } else {
                    syscall::O_TRUNC
                };
            let fd = unsafe {
                syscall::syscall4(
                    syscall::SYS_OPENAT,
                    AT_FDCWD,
                    stdout_file.as_ptr() as u64,
                    flags,
                    0o644,
                )
            };
            if fd >= 0 {
                unsafe {
                    let _ = syscall::syscall2(syscall::SYS_DUP2, fd as u64, STDOUT);
                    let _ = syscall::syscall1(syscall::SYS_CLOSE, fd as u64);
                }
            }
        }
        if has_stderr {
            let flags = syscall::O_CREAT | syscall::O_WRONLY | syscall::O_TRUNC;
            let fd = unsafe {
                syscall::syscall4(
                    syscall::SYS_OPENAT,
                    AT_FDCWD,
                    stderr_file.as_ptr() as u64,
                    flags,
                    0o644,
                )
            };
            if fd >= 0 {
                unsafe {
                    let _ = syscall::syscall2(syscall::SYS_DUP2, fd as u64, STDERR);
                    let _ = syscall::syscall1(syscall::SYS_CLOSE, fd as u64);
                }
            }
        }

        // S2.3: Apply `SYS_EXO_PLEDGE (324)` confinement right before `execve` when launched
        // via `exo compat run`.
        if let Some((promises, pledge_flags)) = pledge {
            let p_rc = unsafe { syscall::syscall2(syscall::SYS_EXO_PLEDGE, promises, pledge_flags) };
            if p_rc < 0 {
                write_all(b"exo compat run: SYS_EXO_PLEDGE failed: errno ");
                write_i64(p_rc);
                write_all(b"\n");
                unsafe {
                    let _ = syscall::syscall1(syscall::SYS_EXIT, 126);
                    let _ = syscall::syscall1(syscall::SYS_EXIT_GROUP, 126);
                }
                loop {
                    core::hint::spin_loop();
                }
            }
        }

        let words: std::vec::Vec<&[u8]> = arg_storage[..argc].iter().map(|word| cstr_prefix(word)).collect();
        crate::rights::give_to_command(&exec_path[..exec_len], &words, state.cwd());
        let mut rc = unsafe {
            syscall::syscall3(
                syscall::SYS_EXECVE,
                exec_path.as_ptr() as u64,
                argv.as_ptr() as u64,
                envp.as_ptr() as u64,
            )
        };
        if rc < 0 && fallback_path[0] != 0 {
            rc = unsafe {
                syscall::syscall3(
                    syscall::SYS_EXECVE,
                    fallback_path.as_ptr() as u64,
                    argv.as_ptr() as u64,
                    envp.as_ptr() as u64,
                )
            };
        }
        write_all(b"execve: ");
        write_bytes(&exec_path[..exec_len]);
        write_all(b": errno ");
        write_i64(rc);
        write_all(b"\n");
        unsafe {
            let _ = syscall::syscall1(syscall::SYS_EXIT, 127);
            let _ = syscall::syscall1(syscall::SYS_EXIT_GROUP, 127);
        }
        loop {
            core::hint::spin_loop();
        }
    }

    if has_group {
        crate::shell::join_group(child, 0);
        set_tty_foreground(child as u32);
    }
    let mut status = 0i32;
    let wait_rc = loop {
        let rc = unsafe {
            syscall::syscall4(
                syscall::SYS_WAIT4,
                child as u64,
                &mut status as *mut i32 as u64,
                if has_group { crate::shell::UNTRACED } else { 0 },
                0,
            )
        };
        let is_stopped = rc > 0 && status & 0xFF == crate::shell::STOPPED;
        if is_stopped {
            take_back_terminal();
            if crate::rights::goes_on_after_a_question(child, status) {
                set_tty_foreground(child as u32);
                continue;
            }
        }
        if rc != -4 {
            break rc;
        }
    };
    if has_group {
        take_back_terminal();
    }
    if wait_rc < 0 {
        print_errno(b"wait4", wait_rc);
    } else if status & 0xFF == crate::shell::STOPPED {
        crate::shell::note_stopped(child, String::from_utf8_lossy(line.trim_ascii()).into_owned(), state);
    } else {
        state.last_status = if (status & 0x7f) == 0 { (status >> 8) & 0xff } else { 128 + (status & 0x7f) };
    }
    Ok(())
}

pub fn external_command_path(
    raw_cmd: &[u8; EXEC_ARG_MAX],
    state: &ShellState,
    out: &mut [u8; PATH_MAX],
    fallback: &mut [u8; PATH_MAX],
) -> Option<usize> {
    let cmd = cstr_prefix(raw_cmd);
    if cmd_contains_slash(cmd) {
        return absolute_path(state.cwd(), cmd, out);
    }
    let bin_len = build_prefixed_command_path(b"/bin/", cmd, out)?;
    let _ = build_prefixed_command_path(b"/sbin/", cmd, fallback);
    Some(bin_len)
}

pub fn cstr_prefix(buf: &[u8]) -> &[u8] {
    let mut len = 0usize;
    while len < buf.len() && buf[len] != 0 {
        len += 1;
    }
    &buf[..len]
}

pub fn cmd_contains_slash(cmd: &[u8]) -> bool {
    let mut i = 0usize;
    while i < cmd.len() {
        if cmd[i] == b'/' {
            return true;
        }
        i += 1;
    }
    false
}

pub fn build_prefixed_command_path(
    prefix: &[u8],
    cmd: &[u8],
    out: &mut [u8; PATH_MAX],
) -> Option<usize> {
    if cmd.is_empty() || prefix.len() + cmd.len() >= PATH_MAX {
        return None;
    }
    out[..prefix.len()].copy_from_slice(prefix);
    out[prefix.len()..prefix.len() + cmd.len()].copy_from_slice(cmd);
    let len = prefix.len() + cmd.len();
    out[len] = 0;
    Some(len)
}

