//! Directory listing, metadata inspection, and tree traversal (`ls`, `stat`, `tree`).
#![allow(dead_code, unused_imports)]
use exo_syscall_abi as syscall;
use crate::builtins::*;
use crate::types::*;
use crate::util::*;
use crate::terminal::*;
use crate::exec::*;

pub fn cmd_ls(rest: &[u8], state: &ShellState) {
    const O_DIRECTORY: u64 = 0o200_000;
    let (opts, target_arg) = parse_ls_args(rest);
    let target = if target_arg.is_empty() {
        state.cwd()
    } else {
        target_arg
    };
    let mut path = [0u8; PATH_MAX];
    let Some(path_len) = absolute_path(state.cwd(), target, &mut path) else {
        write_all(b"ls: path too long\n");
        return;
    };

    let fd = unsafe {
        syscall::syscall4(
            syscall::SYS_OPENAT,
            AT_FDCWD,
            path.as_ptr() as u64,
            // A file is shown alone, further down.
            syscall::O_RDONLY | O_DIRECTORY,
            0,
        )
    };
    if fd < 0 {
        if opts.long {
            print_long_entry(&path, path_len, basename(&path[..path_len]), opts);
        } else if let Some(stat) = stat_path(&path) {
            let mut line = [0u8; PATH_MAX + 32];
            let mut len = 0usize;
            push_colored_name(
                &mut line,
                &mut len,
                basename(&path[..path_len]),
                stat.st_mode,
                is_dir_mode(stat.st_mode) && path_len > 1,
            );
            push_bytes(&mut line, &mut len, b"\n");
            write_bytes(&line[..len]);
        } else {
            print_errno(b"ls", fd);
        }
        return;
    }

    let mut buf = [0u8; IO_BUF];
    let mut out_buf = [0u8; IO_BUF];
    let mut out_len = 0usize;
    let mut printed = false;
    loop {
        let n = unsafe {
            syscall::syscall3(
                syscall::SYS_GETDENTS64,
                fd as u64,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
            )
        };
        if n == 0 {
            break;
        }
        if n < 0 {
            if out_len > 0 {
                write_bytes(&out_buf[..out_len]);
                out_len = 0;
            }
            print_errno(b"ls", n);
            break;
        }
        parse_ls_dirents(
            &buf[..n as usize],
            &path,
            path_len,
            opts,
            &mut printed,
            &mut out_buf,
            &mut out_len,
        );
    }
    if out_len > 0 {
        write_bytes(&out_buf[..out_len]);
    }
    if printed && !opts.long {
        write_all(b"\n");
    }
    let _ = close_fd(fd);
}


pub fn cmd_tree(rest: &[u8], state: &ShellState) {
    let (arg, _) = next_arg(rest);
    let target = if arg.is_empty() { state.cwd() } else { arg };
    let mut path = [0u8; PATH_MAX];
    let Some(len) = absolute_path(state.cwd(), target, &mut path) else {
        write_all(b"tree: path too long\n");
        return;
    };

    write_bytes(&path[..len]);
    write_all(b"\n");
    tree_walk(&path, len, 0);
}

pub fn tree_walk(path: &[u8; PATH_MAX], path_len: usize, depth: usize) {
    if depth >= TREE_MAX_DEPTH {
        return;
    }

    let fd = unsafe {
        syscall::syscall4(
            syscall::SYS_OPENAT,
            AT_FDCWD,
            path.as_ptr() as u64,
            syscall::O_RDONLY,
            0,
        )
    };
    if fd < 0 {
        if depth == 0 {
            print_errno(b"tree", fd);
        }
        return;
    }

    let mut buf = [0u8; IO_BUF];
    loop {
        let n = unsafe {
            syscall::syscall3(
                syscall::SYS_GETDENTS64,
                fd as u64,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
            )
        };
        if n == 0 {
            break;
        }
        if n < 0 {
            if depth == 0 {
                print_errno(b"tree", n);
            }
            break;
        }
        parse_tree_dirents(&buf[..n as usize], path, path_len, depth);
    }

    let _ = close_fd(fd);
}

pub fn cmd_stat(rest: &[u8], state: &ShellState) {
    let (arg, _) = next_arg(rest);
    if arg.is_empty() {
        write_all(b"stat: usage: stat <path>\n");
        return;
    }
    let mut path = [0u8; PATH_MAX];
    let Some(path_len) = absolute_path(state.cwd(), arg, &mut path) else {
        write_all(b"stat: path too long\n");
        return;
    };
    let Some(about) = stat_path(&path) else {
        print_errno(b"stat", syscall::ENOENT);
        return;
    };
    let kind: &[u8] = match about.st_mode & 0o170_000 {
        S_IFDIR => b"folder",
        0o120_000 => b"symbolic link",
        0o140_000 => b"socket",
        S_IFREG => b"file",
        _ => b"device or pipe",
    };
    write_all(b"Name     : ");
    write_bytes(&path[..path_len]);
    write_all(b"\nType     : ");
    write_all(kind);
    write_all(b"\nRights   : ");
    write_all(&rights_of(about.st_mode));
    write_all(b"\nOwner    : ");
    write_u64(about.st_uid.into());
    write_all(b"\nGroup    : ");
    write_u64(about.st_gid.into());
    write_all(b"\nSize     : ");
    write_i64(about.st_size);
    write_all(b" bytes\nNames    : ");
    write_u64(about.st_nlink);
    write_all(b"\nNumber   : ");
    write_u64(about.st_ino);
    write_all(b"\n");
}

/// Who may do what, as the kernel checks it: the owner, the group, the others.
fn rights_of(mode: u32) -> [u8; 9] {
    core::array::from_fn(|i| if mode & 0o400 >> i != 0 { b"rwx"[i % 3] } else { b'-' })
}

pub fn parse_ls_args(mut rest: &[u8]) -> (LsOptions, &[u8]) {
    let mut opts = LsOptions::default();
    loop {
        let (arg, tail) = next_arg(rest);
        if arg.len() < 2 || arg[0] != b'-' {
            return (opts, arg);
        }
        let mut i = 1usize;
        while i < arg.len() {
            match arg[i] {
                b'l' => opts.long = true,
                b'a' => opts.all = true,
                b'h' => opts.human = true,
                _ => {}
            }
            i += 1;
        }
        rest = tail;
    }
}

pub fn parse_ls_dirents(
    buf: &[u8],
    parent_path: &[u8; PATH_MAX],
    parent_len: usize,
    opts: LsOptions,
    printed: &mut bool,
    out_buf: &mut [u8; IO_BUF],
    out_len: &mut usize,
) {
    let mut off = 0usize;
    while off + DIRENT64_HEADER_SIZE <= buf.len() {
        let reclen = u16::from_le_bytes([buf[off + 16], buf[off + 17]]) as usize;
        if reclen == 0 || off + reclen > buf.len() {
            break;
        }
        let dtype = buf[off + 18];
        let name_start = off + DIRENT64_HEADER_SIZE;
        let mut name_end = name_start;
        while name_end < off + reclen && buf[name_end] != 0 {
            name_end += 1;
        }
        let name = &buf[name_start..name_end];
        if !name.is_empty() && (opts.all || name[0] != b'.') {
            if opts.long {
                if *out_len > 0 {
                    write_bytes(&out_buf[..*out_len]);
                    *out_len = 0;
                }
                let mut child = [0u8; PATH_MAX];
                if let Some(child_len) =
                    append_path_component(parent_path, parent_len, name, &mut child)
                {
                    print_long_entry(&child, child_len, name, opts);
                }
            } else {
                if *printed {
                    if *out_len + 2 >= out_buf.len() {
                        write_bytes(&out_buf[..*out_len]);
                        *out_len = 0;
                    }
                    push_bytes(out_buf, out_len, b"  ");
                }
                if *out_len + name.len() + 32 >= out_buf.len() {
                    write_bytes(&out_buf[..*out_len]);
                    *out_len = 0;
                }
                if dtype == DT_DIR {
                    push_colored_name(out_buf, out_len, name, S_IFDIR | 0o755, true);
                } else {
                    push_colored_name(out_buf, out_len, name, S_IFREG | 0o644, false);
                }
            }
            *printed = true;
        }
        off += reclen;
    }
}

/// Something at the right of a column of `width` letters.
fn push_column(line: &mut [u8], len: &mut usize, width: usize, write: impl FnOnce(&mut [u8], &mut usize)) {
    let mut text = [0u8; 32];
    let mut size = 0;
    write(&mut text, &mut size);
    (size..width).for_each(|_| push_bytes(line, len, b" "));
    push_bytes(line, len, &text[..size]);
}

pub fn print_long_entry(path: &[u8; PATH_MAX], path_len: usize, name: &[u8], opts: LsOptions) {
    let mut line = [0u8; PATH_MAX + 160];
    let mut len = 0usize;

    let Some(about) = stat_path(path) else {
        push_bytes(&mut line, &mut len, b"?---------      ?        ?  ");
        push_bytes(&mut line, &mut len, name);
        push_bytes(&mut line, &mut len, b"\n");
        write_bytes(&line[..len]);
        return;
    };
    let is_dir = is_dir_mode(about.st_mode);
    let kind = match about.st_mode & 0o170_000 {
        S_IFDIR => b'd',
        0o120_000 => b'l',
        0o140_000 => b's',
        _ => b'-',
    };
    push_bytes(&mut line, &mut len, &[kind]);
    push_bytes(&mut line, &mut len, &rights_of(about.st_mode));
    push_column(&mut line, &mut len, 7, |line, len| push_i64(line, len, about.st_uid.into()));
    push_column(&mut line, &mut len, 9, |line, len| if opts.human { push_human_size(line, len, about.st_size) } else { push_i64(line, len, about.st_size) });
    push_bytes(&mut line, &mut len, b"  ");

    push_colored_name(
        &mut line,
        &mut len,
        name,
        about.st_mode,
        is_dir && path_len > 1,
    );
    push_bytes(&mut line, &mut len, b"\n");
    write_bytes(&line[..len]);
}

pub fn write_colored_name(name: &[u8], mode: u32, append_slash: bool) {
    let mut buf = [0u8; PATH_MAX + 32];
    let mut len = 0usize;
    push_colored_name(&mut buf, &mut len, name, mode, append_slash);
    write_bytes(&buf[..len]);
}

pub fn parse_tree_dirents(buf: &[u8], parent_path: &[u8; PATH_MAX], parent_len: usize, depth: usize) {
    let mut off = 0usize;
    while off + DIRENT64_HEADER_SIZE <= buf.len() {
        let reclen = u16::from_le_bytes([buf[off + 16], buf[off + 17]]) as usize;
        if reclen == 0 || off + reclen > buf.len() {
            break;
        }
        let dtype = buf[off + 18];
        let name_start = off + DIRENT64_HEADER_SIZE;
        let mut name_end = name_start;
        while name_end < off + reclen && buf[name_end] != 0 {
            name_end += 1;
        }
        let name = &buf[name_start..name_end];
        if !name.is_empty() && !bytes_eq(name, b".") && !bytes_eq(name, b"..") {
            write_tree_indent(depth);
            write_bytes(name);
            if dtype == DT_DIR {
                write_all(b"/");
            }
            write_all(b"\n");

            if dtype == DT_DIR && depth + 1 < TREE_MAX_DEPTH {
                let mut child = [0u8; PATH_MAX];
                if let Some(child_len) =
                    append_path_component(parent_path, parent_len, name, &mut child)
                {
                    tree_walk(&child, child_len, depth + 1);
                }
            }
        }
        off += reclen;
    }
}

pub fn write_tree_indent(depth: usize) {
    let mut i = 0usize;
    while i <= depth {
        write_all(b"  ");
        i += 1;
    }
}

