//! Which files a command is given, and the questions about all the others.
//!
//! To name a file is to give it: `rm a` may remove `a`, and `cat a` may read it. The kernel keeps the list
//! (`security/capability/files.rs`) and refuses the rest, or asks here. A program that did not come with the system has its
//! list made by the kernel, from what it is started with: the shell only knows what the commands of the system do.

use crate::terminal::{read_shell_key_poll, set_tty_echo};
use crate::types::{ShellKey, ShellState};
use crate::util::{absolute_path, print_errno, write_all, PATH_MAX};
use exo_syscall_abi as syscall;
use exo_syscall_abi::Question;

const READ: u64 = syscall::EXO_FILES_READ | syscall::EXO_FILES_ALL;
const ALL: u64 = READ | syscall::EXO_FILES_CHANGE | syscall::EXO_FILES_MAKE;

/// Commands that only read what they are given.
const READERS: [&str; 24] = [
    "basename", "calendar", "cat", "cut", "date", "dirname", "echo", "env", "find", "grep", "head", "id", "ls", "printf", "ps", "pwd", "seq", "sort", "stat", "tail", "tr",
    "tree", "uniq", "wc",
];
/// Those that look at the folder where one is, if no other is named.
const HERE: [&str; 4] = ["find", "grep", "ls", "tree"];

fn files(operation: u64, path: &[u8], rights: u64) -> i64 {
    // SAFETY: a path with its size.
    unsafe { syscall::syscall4(syscall::SYS_EXO_FILES, operation, path.as_ptr() as u64, path.len() as u64, rights) }
}

/// The person at the console is a user. `root` only is on the systems made for tests, that check the kernel itself.
fn is_a_person() -> bool {
    // SAFETY: no argument.
    unsafe { syscall::syscall0(syscall::SYS_GETUID) != 0 }
}

/// One word of a command: the file that it names, `--name=file` included. `false`: it names nothing that is there.
fn give(word: &[u8], cwd: &[u8], rights: u64) -> bool {
    let value = word.iter().position(|&byte| byte == b'=').map(|at| &word[at + 1..]);
    let mut is_there = false;
    for name in [Some(word), value].into_iter().flatten().filter(|name| !name.is_empty() && name[0] != b'-') {
        let mut path = [0u8; PATH_MAX];
        if let Some(length) = absolute_path(cwd, name, &mut path) {
            is_there |= std::fs::metadata(std::path::Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&path[..length]))).is_ok();
            // Refused: a script gives at most what it has. The command asks for it if it needs it.
            files(syscall::EXO_FILES_ADD, &path[..length], rights);
        }
    }
    is_there
}

/// Just before `execve`, in the process that is going to be this command. `program`: where it is. One that did not come with
/// the system only gets to read what is named here: the kernel knows which ones they are.
pub fn give_to_command(program: &[u8], words: &[&[u8]], cwd: &[u8]) {
    let name = program.strip_prefix(b"/bin/").or_else(|| program.strip_prefix(b"/sbin/"));
    let Some(name) = name.and_then(|name| std::str::from_utf8(name).ok()).filter(|_| is_a_person()) else { return };
    let arguments = words.get(1..).unwrap_or_default();
    if name == "exosh" {
        // Of a text that is typed, each command gets its own. A script closes itself in once it is read.
        return;
    }
    if files(syscall::EXO_FILES_BEGIN, b"", 0) != 0 {
        return;
    }
    let is_reader = READERS.contains(&name);
    let last = arguments.iter().rposition(|word| !word.starts_with(b"-"));
    let mut names_one = false;
    for (i, word) in arguments.iter().enumerate() {
        // `cp` reads all of them but the last one.
        let rights = if is_reader || name == "cp" && Some(i) != last { READ } else { ALL };
        names_one |= give(word, cwd, rights);
    }
    if HERE.contains(&name) && !names_one {
        files(syscall::EXO_FILES_ADD, cwd, READ);
    }
}

/// This shell is going to run this text, that it has read there.
pub fn become_script(script: &[u8], text: &str, arguments: &[&[u8]], cwd: &[u8]) {
    let mut path = [0u8; PATH_MAX];
    let Some(length) = absolute_path(cwd, script, &mut path).filter(|_| is_a_person()) else { return };
    if files(syscall::EXO_FILES_BEGIN, b"", 0) != 0 {
        return;
    }
    // SAFETY: a path and a text, each with its size.
    unsafe {
        let (path, text) = (&path[..length], text.as_bytes());
        syscall::syscall6(syscall::SYS_EXO_FILES, syscall::EXO_FILES_SCRIPT, path.as_ptr() as u64, path.len() as u64, 0, text.as_ptr() as u64, text.len() as u64);
    }
    files(syscall::EXO_FILES_ADD, &path[..length], READ);
    for word in arguments {
        give(word, cwd, READ);
    }
    files(syscall::EXO_FILES_SEAL, b"", 0);
}

// ── Questions ────────────────────────────────────────────────────────────────

fn text_in(bytes: &[u8]) -> String {
    let text = bytes.split(|&byte| byte == 0).next().unwrap_or_default();
    // A name that a program has chosen changes nothing on the terminal.
    String::from_utf8_lossy(text).chars().map(|letter| if letter.is_control() { '?' } else { letter }).collect()
}

/// `is_all`: of a folder, all that is in it.
pub fn what_is_wanted(wanted: u32, is_all: bool) -> &'static str {
    let has = |right: u64| u64::from(wanted) & right != 0;
    match (has(syscall::EXO_FILES_READ), has(syscall::EXO_FILES_CHANGE), is_all) {
        (true, true, false) => "read and change",
        (true, true, true) => "read and change all that is in",
        (false, true, false) => "change or remove",
        (false, true, true) => "change or remove all that is in",
        (true, false, false) => "read",
        (true, false, true) => "read all that is in",
        _ => "make",
    }
}

/// A program may ask for a word, and then for a file: what was typed for the first is no answer to the second.
///
/// A delay is not enough: on a busy machine, keys arrive late. Nobody touches the keyboard for that long before the answer.
const SILENCE: std::time::Duration = std::time::Duration::from_millis(700);

fn wait_for_silence() {
    let mut last = std::time::Instant::now();
    while last.elapsed() < SILENCE {
        match read_shell_key_poll() {
            Some(_) => last = std::time::Instant::now(),
            None => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
}

fn ask(question: &Question) -> u8 {
    let (name, path) = (text_in(&question.name), text_in(&question.path));
    let is_folder = question.is(Question::IS_FOLDER);
    let folder = match path.rfind('/') {
        Some(0) | None => "/",
        Some(at) => &path[..at],
    };
    let folder = if is_folder { path.as_str() } else { folder };
    let what = match what_is_wanted(question.wanted, false) {
        // To read a folder is to see what is in it, and not to read that.
        "read" if is_folder => "see the names in",
        what => what,
    };
    let mut text = format!("\n{name} wants to {what} {path}\n  [y] yes  [f] and all of {folder}");
    if question.may_be_kept() {
        text += &format!("  [a] always, all of {folder}");
    }
    set_tty_echo(false);
    write_all(format!("{text}  [N] no: ").as_bytes());
    // Whoever is typing something else has not read it yet.
    wait_for_silence();
    let answer = loop {
        match read_shell_key_poll() {
            Some(ShellKey::Char(b'y' | b'Y')) => break syscall::ANSWER_YES,
            Some(ShellKey::Char(b'f' | b'F')) => break syscall::ANSWER_FOLDER,
            Some(ShellKey::Char(b'a' | b'A')) if question.may_be_kept() => break syscall::ANSWER_ALWAYS,
            Some(ShellKey::Char(b'n' | b'N') | ShellKey::Enter | ShellKey::Interrupt | ShellKey::EndOfFile) => break syscall::ANSWER_NO,
            Some(_) => {}
            None => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    };
    set_tty_echo(true);
    write_all(match answer {
        syscall::ANSWER_NO => b"no\n",
        syscall::ANSWER_YES => b"yes\n",
        syscall::ANSWER_FOLDER => b"yes, all of it\n",
        _ => b"always\n",
    });
    answer
}

/// A command of this shell has stopped. `true`: it goes on, there is nothing to say.
pub fn goes_on_after_a_question(pid: i64, status: i32) -> bool {
    /// Ctrl+Z is another one.
    const SIGSTOP: i32 = 19;
    // All that a script has started waits with it for the shell of the console, that shows the question.
    answer_questions(Some(pid)) || status >> 8 & 0xFF == SIGSTOP && !crate::terminal::is_the_console()
}

/// Shows the questions of the commands of this shell, or only those of `of`. `true`: one was answered.
pub fn answer_questions(of: Option<i64>) -> bool {
    let mut has_answered = false;
    let mut rank = 0;
    // Each answer takes one away: the next one has its rank.
    while let Ok(question) = syscall::question_for_a_person(rank) {
        if question.is(Question::FROM_THE_DESKTOP) || of.is_some_and(|pid| pid != i64::from(question.story)) {
            rank += 1;
            continue;
        }
        let answer = ask(&question);
        let mut content = [0u8; 5];
        content[..4].copy_from_slice(&question.number.to_le_bytes());
        content[4] = answer;
        if let Err(error) = syscall::ask(syscall::SHIELD_ENDPOINT, syscall::SHIELD_ANSWER, &content, 2000) {
            print_errno(b"the answer is lost", error);
            break;
        }
        has_answered = true;
    }
    has_answered
}

/// `decisions::Decision`, in `exo_shield`.
#[repr(C)]
struct Decision {
    code: [u8; 32],
    rights: u32,
    why: u32,
    name: [u8; 16],
    folder: [u8; 192],
}

/// `exo rights`, and `exo rights forget NUMBER`.
pub fn show(rest: &[u8], state: &mut ShellState) {
    state.last_status = 0;
    if let Some(number) = rest.strip_prefix(b"forget ") {
        let number = std::str::from_utf8(number).ok().and_then(|number| number.trim().parse::<u32>().ok()).and_then(|number| number.checked_sub(1));
        let done = number.ok_or(syscall::EINVAL).and_then(|number| syscall::ask(syscall::SHIELD_ENDPOINT, syscall::SHIELD_FORGET, &number.to_le_bytes(), 2000));
        if let Err(error) = done {
            state.last_status = 1;
            print_errno(b"exo rights", error);
        }
        return;
    }
    let mut rank = 0;
    loop {
        let mut bytes = [0u8; size_of::<Decision>()];
        if syscall::read_in_pieces(syscall::SHIELD_DECISION, rank, &mut bytes).is_err() {
            break;
        }
        // SAFETY: only numbers, any value of them is good, and as many bytes.
        let decision = unsafe { bytes.as_ptr().cast::<Decision>().read_unaligned() };
        rank += 1;
        let what = if decision.why == 0 {
            format!("may {} {}", what_is_wanted(decision.rights, true), text_in(&decision.folder))
        } else {
            format!("is not held any more, though it {}", syscall::shield_reason(decision.why as u8))
        };
        write_all(format!("{rank:>3}  {:<16} {:02x}{:02x}{:02x}{:02x}  {what}\n", text_in(&decision.name), decision.code[0], decision.code[1], decision.code[2], decision.code[3]).as_bytes());
    }
    if rank == 0 {
        write_all(b"No program was given anything for ever\n");
    } else {
        write_all(b"exo rights forget NUMBER takes it back\n");
    }
}
