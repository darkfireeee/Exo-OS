//! Runs what `exo_shell` understands: pipelines, conditions, loops, variables, background tasks.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use exo_shell::{expand, parse, Command, Error, Link, Node, Piece, Redirection, Step, Target};
use exo_syscall_abi as syscall;

use crate::exec::{external_command_path, run_builtin};
use crate::terminal::{check_ctrl_c_poll, restore_signals, set_tty_foreground, take_back_terminal};
use crate::types::*;
use crate::util::*;

/// Lines of one block typed at the keyboard.
const MAX_LINES: usize = 200;
const INTERRUPTED: i32 = 130;

/// Set when a command of the shell itself reports an error.
static FAILED: AtomicBool = AtomicBool::new(false);

pub fn note_failure() {
    FAILED.store(true, Ordering::Relaxed);
}

/// What leaves the ordinary course of a script.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Leave {
    Break,
    Continue,
    /// Ctrl-C: everything stops, up to the prompt.
    Interrupt,
}

struct Job {
    number: usize,
    pid: i64,
    text: String,
    /// Somebody has stopped it: it does not end by itself.
    is_stopped: bool,
}

#[derive(Default)]
pub struct ScriptState {
    /// Variables that are not given to the commands. The others are in the environment.
    variables: BTreeMap<String, String>,
    /// `$0`, `$1`…
    arguments: Vec<String>,
    jobs: Vec<Job>,
    leave: Option<Leave>,
    /// True in a process made for one part of a pipeline.
    pub is_child: bool,
    /// This process was made for one command only, and becomes it.
    has_one_command: bool,
    /// Commands come from the keyboard.
    is_typed: bool,
}

struct World<'a>(&'a ShellState);

impl expand::World for World<'_> {
    fn variable(&self, name: &str) -> Option<String> {
        let script = &self.0.script;
        match name {
            "?" => Some(self.0.last_status.to_string()),
            "$" => Some(std::process::id().to_string()),
            "#" => Some(script.arguments.len().saturating_sub(1).to_string()),
            "@" | "*" => Some(script.arguments.get(1..).unwrap_or_default().join(" ")),
            "PWD" => Some(String::from_utf8_lossy(self.0.cwd()).into_owned()),
            _ if name.starts_with(|c: char| c.is_ascii_digit()) => script.arguments.get(name.parse::<usize>().ok()?).cloned(),
            _ => script.variables.get(name).cloned().or_else(|| std::env::var(name).ok()).or_else(|| (name == "HOME").then(|| "/".into())),
        }
    }

    fn names(&self, directory: &str) -> Option<Vec<String>> {
        let entries = std::fs::read_dir(path_from(self.0, directory)).ok()?;
        Some(entries.filter_map(|entry| entry.ok()?.file_name().into_string().ok()).collect())
    }

    fn is_directory(&self, path: &str) -> Option<bool> {
        std::fs::metadata(path_from(self.0, path)).ok().map(|about| about.is_dir())
    }
}

fn path_from(state: &ShellState, path: &str) -> PathBuf {
    Path::new(std::ffi::OsStr::from_bytes(state.cwd())).join(path)
}

fn complain(what: &str) {
    note_failure();
    let _ = write_fd_all(STDERR as i64, format!("exosh: {what}\n").as_bytes());
}

/// Runs a line typed at the prompt. `more` reads the next one, if the line is not finished.
pub fn run_typed(line: &[u8], state: &mut ShellState, mut more: impl FnMut(&mut ShellState) -> Vec<u8>) {
    let mut text = String::from_utf8_lossy(line).into_owned();
    state.script.is_typed = true;
    for _ in 0..MAX_LINES {
        match parse(&text) {
            Err(Error::Unfinished) => {
                let next = more(state);
                if next.is_empty() {
                    break;
                }
                text.push('\n');
                text.push_str(&String::from_utf8_lossy(&next));
            }
            Err(error) => {
                complain(&error.to_string());
                state.last_status = 2;
                return;
            }
            Ok(steps) => {
                run_steps(&steps, state);
                state.script.leave = None;
                report_ended_jobs(state);
                return;
            }
        }
    }
    complain(&Error::Unfinished.to_string());
    state.last_status = 2;
}

/// Runs a whole text. Returns the status of the last command.
pub fn run_text(text: &str, state: &mut ShellState) -> i32 {
    match parse(text) {
        Ok(steps) => run_steps(&steps, state),
        Err(error) => {
            complain(&error.to_string());
            state.last_status = 2;
        }
    }
    state.last_status
}

/// `exosh -c "text"` or `exosh file arguments…`; `None` without arguments: an ordinary shell.
pub fn run_arguments(state: &mut ShellState) -> Option<i32> {
    let arguments: Vec<String> = std::env::args().collect();
    let (text, arguments) = match arguments.get(1)?.as_str() {
        "-c" => (arguments.get(2).cloned().unwrap_or_default(), arguments.get(3..).unwrap_or_default().to_vec()),
        file => match std::fs::read_to_string(file) {
            Ok(text) => {
                let given: Vec<&[u8]> = arguments[2..].iter().map(|argument| argument.as_bytes()).collect();
                let here = std::env::current_dir().unwrap_or_default();
                crate::rights::become_script(file.as_bytes(), &text, &given, here.as_os_str().as_bytes());
                (text, arguments[1..].to_vec())
            }
            Err(error) => {
                complain(&format!("{file}: {error}"));
                return Some(127);
            }
        },
    };
    if let Ok(directory) = std::env::current_dir() {
        state.set_cwd(directory.as_os_str().as_bytes());
    }
    state.script.arguments = arguments;
    Some(run_text(&text, state))
}

fn run_steps(steps: &[Step], state: &mut ShellState) {
    for step in steps {
        if state.script.leave.is_some() {
            return;
        }
        let runs = match step.link {
            Link::Always => true,
            Link::IfOk => state.last_status == 0,
            Link::IfFailed => state.last_status != 0,
        };
        if !runs {
            continue;
        }
        if step.background {
            start_job(step, state);
        } else {
            run_pipeline(&step.pipeline, state);
        }
        if state.last_status == INTERRUPTED {
            state.script.leave = Some(Leave::Interrupt);
        }
    }
}

fn run_node(node: &Node, state: &mut ShellState) {
    if !matches!(node, Node::Command(_)) {
        state.script.has_one_command = false;
    }
    match node {
        Node::Command(command) => run_command(command, state),
        Node::Block(steps) => run_steps(steps, state),
        Node::If(branches, otherwise) => {
            for (condition, then) in branches {
                run_steps(condition, state);
                if state.script.leave.is_some() {
                    return;
                }
                if state.last_status == 0 {
                    return run_steps(then, state);
                }
            }
            state.last_status = 0;
            run_steps(otherwise, state);
        }
        Node::While { condition, until, body } => {
            let mut status = 0;
            loop {
                run_steps(condition, state);
                if state.script.leave.is_some() || (state.last_status == 0) == *until {
                    break;
                }
                run_steps(body, state);
                status = state.last_status;
                if !goes_on(state) {
                    break;
                }
            }
            if state.script.leave != Some(Leave::Interrupt) {
                state.last_status = status;
            }
            end_loop(state);
        }
        Node::For { name, values, body } => {
            for value in expand::many(values, &World(state)) {
                set_variable(state, name, value);
                run_steps(body, state);
                if !goes_on(state) {
                    break;
                }
            }
            end_loop(state);
        }
    }
}

/// True if a loop has another turn.
fn goes_on(state: &mut ShellState) -> bool {
    if state.script.leave == Some(Leave::Continue) {
        state.script.leave = None;
    }
    if !state.script.is_child && check_ctrl_c_poll() {
        state.script.leave = Some(Leave::Interrupt);
        state.last_status = INTERRUPTED;
    }
    state.script.leave.is_none()
}

fn end_loop(state: &mut ShellState) {
    if matches!(state.script.leave, Some(Leave::Break | Leave::Continue)) {
        state.script.leave = None;
    }
}

fn set_variable(state: &mut ShellState, name: &str, value: String) {
    if std::env::var_os(name).is_some() {
        std::env::set_var(name, value);
    } else {
        state.script.variables.insert(name.into(), value);
    }
}

// ── Processes ───────────────────────────────────────────────────────────────

fn close(descriptor: i64) {
    // SAFETY: no pointer.
    unsafe { syscall::syscall1(syscall::SYS_CLOSE, descriptor as u64) };
}

fn move_to(descriptor: i64, wanted: u64) {
    if descriptor as u64 != wanted {
        // SAFETY: no pointer.
        unsafe { syscall::syscall2(syscall::SYS_DUP2, descriptor as u64, wanted) };
        close(descriptor);
    }
}

/// Puts `child` (0: this process) in a group (0: a new one, with its number): the keyboard and Ctrl-C are for a whole
/// group. Done on both sides of the `fork`, since nobody knows which one runs first.
pub fn join_group(child: i64, group: i64) {
    // SAFETY: only numbers.
    unsafe { syscall::syscall2(syscall::SYS_SETPGID, child as u64, group as u64) };
}

/// Starts a copy of the shell that runs `work`, then ends. Returns its number.
fn spawn(state: &mut ShellState, work: impl FnOnce(&mut ShellState)) -> Option<i64> {
    spawn_in(state, 0, work)
}

/// `group`: that of the first command of the same line. Those of a script stay in the one of the script.
fn spawn_in(state: &mut ShellState, group: i64, work: impl FnOnce(&mut ShellState)) -> Option<i64> {
    exo_libc::fflush_all();
    let has_group = !state.script.is_child;
    match std::os::exo::fork() {
        Ok(0) => {
            if has_group {
                join_group(0, group);
            }
            restore_signals();
            state.script.is_child = true;
            state.script.has_one_command = true;
            state.script.is_typed = false;
            state.script.jobs.clear();
            work(state);
            std::process::exit(state.last_status);
        }
        Ok(pid) => {
            if has_group {
                join_group(pid as i64, group);
            }
            Some(pid as i64)
        }
        Err(error) => {
            print_errno(b"fork", -(error as i64));
            state.last_status = 126;
            None
        }
    }
}

/// What a process says when somebody has stopped it: it waits, and is one of the jobs.
pub const STOPPED: i32 = 0x7F;
/// `wait4` also tells about those.
pub const UNTRACED: u64 = 2;

/// A program was stopped in front of the terminal: whoever is there goes on without it.
pub fn note_stopped(pid: i64, text: String, state: &mut ShellState) {
    let number = state.script.jobs.iter().map(|job| job.number).max().unwrap_or(0) + 1;
    write_all(format!("\n[{number}] {pid} is stopped: {text}\n").as_bytes());
    state.script.jobs.push(Job { number, pid, text, is_stopped: true });
    state.last_status = 128 + 19;
}

/// What has become of a process that was stopped, since the last time. `None`: nothing.
fn news_of_stopped(pid: i64) -> Option<i32> {
    const NOHANG: u64 = 1;
    const CONTINUED: u64 = 8;
    let mut status = 0i32;
    // SAFETY: the kernel writes the status.
    let who = unsafe { syscall::syscall4(syscall::SYS_WAIT4, pid as u64, &mut status as *mut i32 as u64, NOHANG | CONTINUED, 0) };
    (who != 0).then_some(status)
}

/// Waits for a process, and returns its status. `block`: false to only look.
fn wait_for(pid: i64, block: bool) -> Option<i32> {
    const NOHANG: u64 = 1;
    const EINTR: i64 = -4;
    let mut status = 0i32;
    loop {
        // SAFETY: the kernel writes the status.
        let rc = unsafe {
            syscall::syscall4(syscall::SYS_WAIT4, pid as u64, &mut status as *mut i32 as u64, if block { 0 } else { NOHANG }, 0)
        };
        match rc {
            EINTR => continue,
            0 => return None,
            rc if rc < 0 => return Some(127),
            _ if status & 0x7F != 0 => return Some(128 + (status & 0x7F)),
            _ => return Some(status >> 8 & 0xFF),
        }
    }
}

fn wait_in_front(pid: i64, group: i64, text: impl FnOnce() -> String, state: &mut ShellState) {
    if state.script.is_child {
        state.last_status = wait_for(pid, true).unwrap_or(0);
        return;
    }
    let mut status = 0i32;
    loop {
        set_tty_foreground(group as u32);
        // Any of the commands of this line may have a question, and the last one tells the status.
        // SAFETY: the kernel writes the status.
        let who = unsafe { syscall::syscall4(syscall::SYS_WAIT4, -group as u64, &mut status as *mut i32 as u64, UNTRACED, 0) };
        take_back_terminal();
        match who {
            syscall::EINTR => {}
            who if who > 0 && status & 0xFF == STOPPED => {
                if !crate::rights::goes_on_after_a_question(who, status) {
                    break;
                }
            }
            who if who > 0 && who != pid => {}
            _ => break,
        }
    }
    match status & 0xFF {
        STOPPED => note_stopped(pid, text(), state),
        signal if signal & 0x7F != 0 => state.last_status = 128 + (signal & 0x7F),
        _ => state.last_status = status >> 8 & 0xFF,
    }
}

/// `ps` or `top`, that run in the shell itself.
fn lists_processes(node: &Node) -> bool {
    let Node::Command(command) = node else { return false };
    matches!(command.words.first().map(Vec::as_slice), Some([Piece::Text { text, .. }]) if text == "ps" || text == "top")
}

fn run_pipeline(nodes: &[Node], state: &mut ShellState) {
    if let [node] = nodes {
        return run_node(node, state);
    }
    let shows_list = nodes.iter().any(lists_processes);
    if shows_list {
        crate::builtins::proc::list_for_children();
    }
    let mut children = Vec::new();
    let mut input: Option<i64> = None;
    for (i, node) in nodes.iter().enumerate() {
        let mut ends = [0i32; 2];
        let last = i + 1 == nodes.len();
        if !last {
            // SAFETY: the kernel writes both descriptors.
            let rc = unsafe { syscall::syscall2(syscall::SYS_PIPE2, ends.as_mut_ptr() as u64, 0) };
            if rc < 0 {
                print_errno(b"pipe", rc);
                break;
            }
        }
        let [read, write] = ends.map(i64::from);
        let before = input.take();
        let group = children.first().copied().unwrap_or(0);
        let child = spawn_in(state, group, |state| {
            if let Some(input) = before {
                move_to(input, STDIN);
            }
            if !last {
                close(read);
                move_to(write, STDOUT);
            }
            run_node(node, state);
        });
        if let Some(input) = before {
            close(input);
        }
        if !last {
            close(write);
            input = Some(read);
        }
        match child {
            Some(pid) => children.push(pid),
            None => break,
        }
    }
    if let Some(input) = input {
        close(input);
    }
    if shows_list {
        crate::builtins::proc::forget_list();
    }
    // The last one tells the status. Those before it end by themselves: nobody reads them any more.
    if let Some(last) = children.pop() {
        // Those of them that have ended before are waited for at the same time.
        wait_in_front(last, children.first().copied().unwrap_or(last), || nodes.iter().map(describe).collect::<Vec<_>>().join(" | "), state);
        let status = state.last_status;
        if status == INTERRUPTED {
            for &pid in &children {
                // SAFETY: no pointer.
                unsafe { syscall::syscall2(syscall::SYS_KILL, pid as u64, SIGINT) };
            }
        }
        for pid in children {
            let _ = wait_for(pid, true);
        }
        state.last_status = status;
    }
}

// ── Background tasks ────────────────────────────────────────────────────────

fn start_job(step: &Step, state: &mut ShellState) {
    let child = spawn(state, |state| {
        // The keyboard belongs to the shell.
        let nothing = open(state, "/dev/null", 0);
        if nothing >= 0 {
            move_to(nothing, STDIN);
        } else {
            close(STDIN as i64);
        }
        run_pipeline(&step.pipeline, state);
    });
    let Some(pid) = child else { return };
    let number = state.script.jobs.iter().map(|job| job.number).max().unwrap_or(0) + 1;
    write_all(format!("[{number}] {pid}\n").as_bytes());
    let text = step.pipeline.iter().map(describe).collect::<Vec<_>>().join(" | ");
    state.script.jobs.push(Job { number, pid, text, is_stopped: false });
    state.last_status = 0;
}

fn describe(node: &Node) -> String {
    match node {
        Node::Command(command) => {
            let words = command.words.iter().map(|word| {
                word.iter().map(|piece| match piece {
                    exo_shell::Piece::Text { text, .. } => text.clone(),
                    exo_shell::Piece::Variable { name, .. } => format!("${name}"),
                })
                .collect::<String>()
            });
            words.collect::<Vec<_>>().join(" ")
        }
        _ => "{ … }".into(),
    }
}

fn report_ended_jobs(state: &mut ShellState) {
    if !state.script.jobs.is_empty() {
        crate::rights::answer_questions(None);
    }
    state.script.jobs.retain(|job| match wait_for(job.pid, false) {
        None => true,
        Some(status) => {
            let how = if status == 0 { "done".into() } else { format!("ended with {status}") };
            write_all(format!("[{}] {how}: {}\n", job.number, job.text).as_bytes());
            false
        }
    });
}

// ── Commands ────────────────────────────────────────────────────────────────

fn open(state: &ShellState, path: &str, flags: u64) -> i64 {
    let Ok(path) = CString::new(path_from(state, path).as_os_str().as_bytes()) else { return -22 };
    // SAFETY: a string with its end.
    unsafe { syscall::syscall4(syscall::SYS_OPENAT, AT_FDCWD, path.as_ptr() as u64, flags, 0o644) }
}

/// Opens the files of the redirections. Each result is a descriptor and the place it goes to.
fn redirect(redirections: &[Redirection], state: &ShellState) -> Result<(), String> {
    for redirection in redirections {
        let wanted = u64::from(redirection.descriptor);
        let create = syscall::O_CREAT | syscall::O_WRONLY;
        let (file, flags) = match &redirection.target {
            Target::Same(other) => {
                // SAFETY: no pointer.
                unsafe { syscall::syscall2(syscall::SYS_DUP2, u64::from(*other), wanted) };
                continue;
            }
            Target::Read(file) => (file, syscall::O_RDONLY),
            Target::Write(file) => (file, create | syscall::O_TRUNC),
            Target::Append(file) => (file, create | syscall::O_APPEND),
        };
        let name = expand::one(file, &World(state));
        let descriptor = open(state, &name, flags);
        if descriptor < 0 {
            return Err(format!("{name}: errno {descriptor}"));
        }
        move_to(descriptor, wanted);
    }
    Ok(())
}

fn run_command(command: &Command, state: &mut ShellState) {
    let mut words = expand::many(&command.words, &World(state));
    let assignments: Vec<(String, String)> =
        command.assignments.iter().map(|(name, value)| (name.clone(), expand::one(value, &World(state)))).collect();
    if words.first().is_some_and(|name| name == "kill") {
        // `%1` is the first task of the list.
        for word in &mut words[1..] {
            let job = word.strip_prefix('%').and_then(|number| state.script.jobs.iter().find(|job| job.number.to_string() == number));
            if let Some(job) = job {
                *word = job.pid.to_string();
            }
        }
    }
    // The name that scripts know.
    if let Some(name) = words.first_mut().filter(|name| *name == "sh") {
        *name = "exosh".into();
    }
    let Some(name) = words.first() else {
        state.last_status = 0;
        for (name, value) in assignments {
            set_variable(state, &name, value);
        }
        // `> file` alone creates the file.
        if !command.redirections.is_empty() {
            run_here(command, state, |_| ());
        }
        return;
    };
    if is_shell_command(name) || crate::exec::is_builtin(name.as_bytes()) {
        return run_here(command, state, |state| {
            if !run_shell_command(&words, state) {
                let rest: Vec<u8> = words[1..].iter().map(|word| quote(word)).collect::<Vec<_>>().join(&b' ');
                run_builtin(words[0].as_bytes(), &rest, state);
            }
        });
    }
    if state.script.has_one_command {
        start_program(&words, &assignments, command, state);
        return;
    }
    let child = spawn(state, |state| start_program(&words, &assignments, command, state));
    if let Some(pid) = child {
        wait_in_front(pid, pid, || words.join(" "), state);
    }
}

/// A word as the commands of the shell read it: they know quotes, but no `\`.
fn quote(word: &str) -> Vec<u8> {
    let ordinary = !word.is_empty() && !word.contains(|c: char| c.is_whitespace() || c == '\'' || c == '"');
    match (ordinary, word.contains('\'')) {
        (true, _) => word.into(),
        (_, false) => format!("'{word}'").into(),
        _ => format!("\"{word}\"").into(),
    }
}

/// Runs a command of the shell itself: the redirections only last until its end.
fn run_here(command: &Command, state: &mut ShellState, work: impl FnOnce(&mut ShellState)) {
    const F_DUPFD_CLOEXEC: u64 = 1030;
    const FIRST: u64 = 100;
    let mut kept = Vec::new();
    for redirection in &command.redirections {
        let descriptor = u64::from(redirection.descriptor);
        if kept.iter().all(|(known, _)| *known != descriptor) {
            // SAFETY: no pointer.
            kept.push((descriptor, unsafe { syscall::syscall3(syscall::SYS_FCNTL, descriptor, F_DUPFD_CLOEXEC, FIRST) }));
        }
    }
    FAILED.store(false, Ordering::Relaxed);
    state.last_status = 0;
    match redirect(&command.redirections, state) {
        Ok(()) => work(state),
        Err(error) => complain(&error),
    }
    exo_libc::fflush_all();
    if FAILED.load(Ordering::Relaxed) && state.last_status == 0 {
        state.last_status = 1;
    }
    for (descriptor, copy) in kept {
        if copy >= 0 {
            move_to(copy, descriptor);
        } else {
            close(descriptor as i64);
        }
    }
}

/// Becomes the program. Only comes back if it cannot start.
fn start_program(words: &[String], assignments: &[(String, String)], command: &Command, state: &mut ShellState) {
    state.last_status = 1;
    if let Err(error) = redirect(&command.redirections, state) {
        return complain(&error);
    }
    std::env::set_var("PWD", std::ffi::OsStr::from_bytes(state.cwd()));
    for (name, value) in assignments {
        std::env::set_var(name, value);
    }
    let strings = |list: Vec<Vec<u8>>| list.into_iter().filter_map(|s| CString::new(s).ok()).collect::<Vec<_>>();
    let pointers = |list: &[CString]| list.iter().map(|s| s.as_ptr() as u64).chain([0]).collect::<Vec<_>>();
    let arguments = strings(words.iter().map(|word| word.clone().into_bytes()).collect());
    let environment = strings(std::env::vars_os().map(|(name, value)| [name.as_bytes(), b"=", value.as_bytes()].concat()).collect());
    let (argv, envp) = (pointers(&arguments), pointers(&environment));

    let mut raw = [0u8; EXEC_ARG_MAX];
    let mut path = [0u8; PATH_MAX];
    let mut fallback = [0u8; PATH_MAX];
    let name = words[0].as_bytes();
    state.last_status = 127;
    if name.len() >= raw.len() {
        return complain("command name too long");
    }
    raw[..name.len()].copy_from_slice(name);
    let Some(length) = external_command_path(&raw, state, &mut path, &mut fallback) else {
        return complain(&format!("{}: command not found", words[0]));
    };
    let given: Vec<&[u8]> = words.iter().map(|word| word.as_bytes()).collect();
    crate::rights::give_to_command(&path[..length], &given, state.cwd());
    let execute = |path: &[u8; PATH_MAX]| {
        // SAFETY: strings with their ends, in lists that end with 0.
        unsafe { syscall::syscall3(syscall::SYS_EXECVE, path.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64) }
    };
    const ENOENT: i64 = -2;
    let mut rc = execute(&path);
    if rc == ENOENT && fallback[0] != 0 {
        rc = execute(&fallback);
    }
    if rc == ENOENT {
        return complain(&format!("{}: command not found", words[0]));
    }
    // Not a program: perhaps a script. The kernel has checked that this file may be started, and that this directory may hold
    // programs: a script does as much as one.
    const ENOEXEC: i64 = -8;
    let script = if rc == ENOEXEC { script_at(Path::new(std::ffi::OsStr::from_bytes(&path[..length]))) } else { None };
    if let Some(text) = script {
        crate::rights::become_script(&path[..length], &text, &given[1..], state.cwd());
        state.script.arguments = words.to_vec();
        run_text(&text, state);
        return;
    }
    state.last_status = 126;
    complain(&format!("{}: cannot start, errno {rc}", words[0]));
}

/// The text of a file that starts like a script.
fn script_at(path: &Path) -> Option<String> {
    let mut start = [0u8; 2];
    let mut file = std::fs::File::open(path).ok()?;
    file.read_exact(&mut start).ok()?;
    (start == *b"#!").then(|| std::fs::read_to_string(path).ok())?
}

// ── Commands of the language ────────────────────────────────────────────────

const SHELL_COMMANDS: [&str; 19] = [
    ":", ".", "[", "break", "continue", "echo", "exit", "export", "false", "jobs", "read", "set", "shift", "source", "test",
    "true", "type", "unset", "wait",
];

fn is_shell_command(name: &str) -> bool {
    SHELL_COMMANDS.contains(&name)
}

/// False if it is not one of these commands.
fn run_shell_command(words: &[String], state: &mut ShellState) -> bool {
    let arguments = &words[1..];
    let number = || arguments.first().and_then(|n| n.parse::<i32>().ok());
    match words[0].as_str() {
        ":" | "true" => {}
        "false" => state.last_status = 1,
        "echo" => {
            let (arguments, end) = match arguments.split_first() {
                Some((option, rest)) if option == "-n" => (rest, ""),
                _ => (arguments, "\n"),
            };
            write_all(format!("{}{end}", arguments.join(" ")).as_bytes());
        }
        "exit" => {
            let status = number().unwrap_or(state.last_status);
            if state.script.is_typed {
                write_all(b"exosh: exit requested; init_server may restart the shell\n");
            }
            std::process::exit(status);
        }
        "break" => state.script.leave = Some(Leave::Break),
        "continue" => state.script.leave = Some(Leave::Continue),
        "export" => {
            for argument in arguments {
                let (name, value) = match argument.split_once('=') {
                    Some((name, value)) => (name, Some(value.to_string())),
                    None => (argument.as_str(), None),
                };
                let old = state.script.variables.remove(name);
                if let Some(value) = value.or(old) {
                    std::env::set_var(name, value);
                }
            }
        }
        "unset" => {
            for name in arguments {
                state.script.variables.remove(name);
                std::env::remove_var(name);
            }
        }
        "set" => {
            for (name, value) in &state.script.variables {
                write_all(format!("{name}={value}\n").as_bytes());
            }
            for (name, value) in std::env::vars() {
                write_all(format!("{name}={value}\n").as_bytes());
            }
        }
        "shift" => {
            if state.script.arguments.len() > 1 {
                state.script.arguments.remove(1);
            } else {
                state.last_status = 1;
            }
        }
        "." | "source" => match arguments.first().map(|file| (file, std::fs::read_to_string(path_from(state, file)))) {
            Some((_, Ok(text))) => drop(run_text(&text, state)),
            Some((file, Err(error))) => complain(&format!("{file}: {error}")),
            None => complain("source: a file is needed"),
        },
        "jobs" => {
            for job in &state.script.jobs {
                write_all(format!("[{}] {} {}\n", job.number, job.pid, job.text).as_bytes());
            }
        }
        "wait" => {
            for job in std::mem::take(&mut state.script.jobs) {
                const GOES_ON: i32 = 0xFFFF;
                match if job.is_stopped { news_of_stopped(job.pid) } else { Some(GOES_ON) } {
                    Some(GOES_ON) => {}
                    Some(_) => continue,
                    None => {
                        write_all(format!("[{}] {} is stopped: {}\n", job.number, job.pid, job.text).as_bytes());
                        state.script.jobs.push(job);
                        continue;
                    }
                }
                wait_in_front(job.pid, job.pid, || job.text, state);
            }
        }
        "read" => {
            let mut line = Vec::new();
            let mut byte = 0u8;
            let ended = loop {
                // SAFETY: the kernel writes one byte.
                match unsafe { syscall::syscall3(syscall::SYS_READ, STDIN, &mut byte as *mut u8 as u64, 1) } {
                    1 if byte == b'\n' => break false,
                    1 => line.push(byte),
                    _ => break true,
                }
            };
            let line = String::from_utf8_lossy(&line).into_owned();
            state.last_status = i32::from(ended && line.is_empty());
            let mut rest = line.trim();
            for (i, name) in arguments.iter().enumerate() {
                let (value, after) = match rest.split_once(char::is_whitespace) {
                    Some((value, after)) if i + 1 < arguments.len() => (value, after.trim_start()),
                    _ => (rest, ""),
                };
                set_variable(state, name, value.to_string());
                rest = after;
            }
        }
        "type" => {
            for name in arguments {
                if is_shell_command(name) || crate::exec::is_builtin(name.as_bytes()) {
                    write_all(format!("{name} is a command of the shell\n").as_bytes());
                } else if let Some(folder) = ["/bin", "/sbin"].iter().find(|folder| Path::new(folder).join(name).exists()) {
                    write_all(format!("{name} is {folder}/{name}\n").as_bytes());
                } else {
                    complain(&format!("{name}: not found"));
                }
            }
        }
        "[" | "test" => {
            let mut arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
            if words[0] == "[" && arguments.pop() != Some("]") {
                state.last_status = 2;
                complain("[: missing ']'");
                return true;
            }
            state.last_status = match test(&arguments, state) {
                Some(result) => i32::from(!result),
                None => {
                    complain("test: this condition is not understood");
                    2
                }
            };
        }
        _ => return false,
    }
    true
}

fn test(arguments: &[&str], state: &ShellState) -> Option<bool> {
    let about = |path: &str| std::fs::metadata(path_from(state, path));
    Some(match *arguments {
        [] => false,
        ["!", ref rest @ ..] => !test(rest, state)?,
        [text] => !text.is_empty(),
        ["-n", text] => !text.is_empty(),
        ["-z", text] => text.is_empty(),
        ["-e", path] => about(path).is_ok(),
        ["-f", path] => about(path).is_ok_and(|about| about.is_file()),
        ["-d", path] => about(path).is_ok_and(|about| about.is_dir()),
        ["-s", path] => about(path).is_ok_and(|about| about.len() > 0),
        [a, "=" | "==", b] => a == b,
        [a, "!=", b] => a != b,
        [a, compare, b] => {
            let order = a.trim().parse::<i64>().ok()?.cmp(&b.trim().parse::<i64>().ok()?);
            match compare {
                "-eq" => order.is_eq(),
                "-ne" => order.is_ne(),
                "-lt" => order.is_lt(),
                "-le" => order.is_le(),
                "-gt" => order.is_gt(),
                "-ge" => order.is_ge(),
                _ => return None,
            }
        }
        _ => return None,
    })
}

