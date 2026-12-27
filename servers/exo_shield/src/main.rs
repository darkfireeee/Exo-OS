#![no_std]
#![no_main]

//! Watches what programs are refused, and confines those that look for a hole. The rules are in `judge.rs`.
//!
//! The kernel keeps a short list of what it has refused; this server empties it five times a second, gives its verdicts back to
//! the kernel, and answers to the shell of the console and to the desktop, that show the list to people.

use core::mem::size_of;
use exo_shield::conduct::Seen;
use exo_shield::decisions::{self, Decision, Decisions, TEXT};
use exo_shield::rules::{Rules, OVERLAP};
use exo_shield::judge::{self, Alert, Event, Judge, Role, Verdict, Why, NAME};
use exo_syscall_abi as syscall;
use exo_syscall_abi::{
    monotonic_ms, Question, ANSWER_ALWAYS, ANSWER_FOLDER, ANSWER_NO, ANSWER_YES, SHIELD_ANSWER, SHIELD_DECISION, SHIELD_END, SHIELD_FORGET, SHIELD_QUESTION, SHIELD_ENDPOINT, SHIELD_LINE, SHIELD_LOOK, SHIELD_RELEASE, SHIELD_RULE, SHIELD_STATUS, SHIELD_STORY, SVC_EXOSH, SVC_EXO_COMPOSITOR, SVC_EXO_SHIELD, SVC_INIT_SERVER,
    SVC_IPC_BROKER, SVC_UNKNOWN,
};

/// Between two looks at the list of the kernel, whatever the messages.
const PERIOD_MS: u64 = 200;
const REPLY_TIMEOUT_MS: u64 = 12;

/// Orders to the kernel (`sys_exo_shield_drain`).
const CONFINE: u64 = 1;
const RELEASE: u64 = 2;
const LOST: u64 = 5;
const NAME_OF: u64 = 6;
const STORIES: u64 = 7;
const LOOKED: u64 = 8;
const PAUSE: u64 = 9;
const ALLOW: u64 = 10;
const NEXT_FILE: u64 = 11;
const READ_FILE: u64 = 12;
const JUDGED_FILE: u64 = 13;
const FILE_OF: u64 = 14;
const END: u64 = 15;
const QUESTION: u64 = 16;
const ANSWER: u64 = 17;
const CODE_OF: u64 = 18;
const HELD: u64 = 19;

#[repr(C)]
struct Request {
    sender_pid: u32,
    msg_type: u32,
    payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
}

#[repr(C)]
struct Reply {
    status: i64,
    data: [u8; 56],
}

impl Reply {
    fn new(status: i64) -> Self {
        Self { status, data: [0; 56] }
    }
}

fn order(what: u64, pid: u32) -> i64 {
    // SAFETY: no buffer, only numbers.
    unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, 0, 0, what << 32 | u64::from(pid)) }
}

/// The kernel gives `why` back after a start.
fn pause(pid: u32, why: u8) -> bool {
    // SAFETY: no buffer, only numbers.
    unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, 0, why.into(), PAUSE << 32 | u64::from(pid)) == 0 }
}

/// Those that were held before this server started.
fn find_those_held(judge: &mut Judge) {
    // The kernel keeps 16 of them.
    let held = (0..16).map_while(|rank| u64::try_from(order(HELD, rank)).ok());
    for answer in held {
        let (pid, why) = (answer as u32, (answer >> 32) as u8);
        judge.is_held_already(pid, why, monotonic_ms(), || name_of(pid));
        note(judge, pid, "was held before the start and still waits for you, see `exo shield`");
    }
}

fn role_of(pid: u32) -> Role {
    const KEPT: [u8; 5] = [SVC_INIT_SERVER, SVC_IPC_BROKER, SVC_EXO_SHIELD, SVC_EXOSH, SVC_EXO_COMPOSITOR];
    match syscall::peer_service_class(pid) {
        _ if pid <= 1 => Role::Kept,
        class if KEPT.contains(&class) => Role::Kept,
        SVC_UNKNOWN => Role::Program,
        _ => Role::Server,
    }
}

fn name_of(pid: u32) -> [u8; NAME] {
    let mut name = [0u8; NAME];
    // SAFETY: `name` lives through the call, with its size.
    unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, name.as_mut_ptr() as u64, NAME as u64, NAME_OF << 32 | u64::from(pid)) };
    name
}

/// One line of the journal, that is kept on the disk: `admin log`.
struct Line {
    text: [u8; 200],
    len: usize,
}

impl core::fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let room = &mut self.text[self.len..];
        let count = text.len().min(room.len());
        room[..count].copy_from_slice(&text.as_bytes()[..count]);
        self.len += count;
        Ok(())
    }
}

/// Who, what is done with them, and why. The name is that of a file, that anybody may choose: only its plain letters are written.
fn note(judge: &Judge, pid: u32, what: &str) {
    use core::fmt::Write;
    let Some(alert) = judge.last_about(pid) else { return };
    let mut line = Line { text: [0; 200], len: 0 };
    let name = alert.name.iter().take_while(|&&byte| byte != 0).map(|&byte| if byte.is_ascii_graphic() { char::from(byte) } else { '?' });
    // A line never fails, it is cut.
    let _is_written = line.write_str("exo_shield: ").and_then(|()| name.into_iter().try_for_each(|letter| line.write_char(letter)));
    let _is_written = writeln!(line, " ({pid}) {what}: it {}", syscall::shield_reason(alert.why));
    syscall::boot_log(&line.text[..line.len]);
}

fn carry_out(judge: &mut Judge, verdict: Verdict, pid: u32) {
    const SIGKILL: u64 = 9;
    match verdict {
        Verdict::Confine => {
            order(CONFINE, pid);
            note(judge, pid, "is confined, see `exo shield`");
        }
        Verdict::Stop => {
            order(CONFINE, pid);
            // SAFETY: only numbers.
            unsafe { syscall::syscall2(syscall::SYS_KILL, u64::from(pid), SIGKILL) };
            note(judge, pid, "is stopped");
        }
        Verdict::Pause => {
            let why = judge.last_about(pid).map_or(0, |alert| alert.why);
            let is_there = pause(pid, why);
            note(judge, pid, "is held and waits for you, see `exo shield`");
            if !is_there {
                judge.forget(pid);
            }
        }
        Verdict::Nothing | Verdict::Told => {}
    }
}

fn hear(judge: &mut Judge, event: &Event) {
    let now = monotonic_ms();
    let pid = event.pid;
    let verdict = judge.hear(event, now, role_of(pid), || name_of(pid));
    carry_out(judge, verdict, pid);
    // A program that has its children do it, one try each.
    let is_shared = event.kind == judge::kind::NETWORK || (event.kind, event.opcode) == (judge::kind::MEMORY, judge::CRASH);
    if !is_shared {
        return;
    }
    let parent = event.arg1 as u32;
    let role = role_of(parent);
    if role == Role::Program {
        let verdict = match event.kind {
            judge::kind::NETWORK => judge.door_of_child(parent, event.arg0, now, role, || name_of(parent)),
            _ => judge.child_crashed(parent, now, role, || name_of(parent)),
        };
        carry_out(judge, verdict, parent);
    }
}

// ── Answers of people ────────────────────────────────────────────────────────

const DECISIONS_FILE: &[u8] = b"/var/lib/shield/decisions\0";

/// Too big for the stack.
struct Kept {
    decisions: Decisions,
    text: [u8; TEXT],
}

static KEPT: spin::Mutex<Kept> = spin::Mutex::new(Kept { decisions: Decisions::new(), text: [0; TEXT] });

fn read_the_decisions() {
    let mut kept = KEPT.lock();
    let Kept { decisions, text } = &mut *kept;
    // SAFETY: a path that ends with 0, then `text` with its size.
    let size = unsafe {
        const NO_FOLLOW: u64 = 0o400_000;
        let file = syscall::syscall3(syscall::SYS_OPEN, DECISIONS_FILE.as_ptr() as u64, NO_FOLLOW, 0);
        if file < 0 {
            // Nobody has said anything for ever yet.
            return;
        }
        let size = syscall::syscall3(syscall::SYS_READ, file as u64, text.as_mut_ptr() as u64, text.len() as u64);
        syscall::syscall1(syscall::SYS_CLOSE, file as u64);
        usize::try_from(size).unwrap_or(0).min(TEXT)
    };
    decisions.read(&text[..size]);
}

/// `false`: they are only kept until the machine stops.
fn keep_the_decisions(kept: &mut Kept) -> bool {
    const NEW: u64 = 1 | 0o100 | 0o1000 | 0o400_000;
    let size = kept.decisions.write(&mut kept.text) as u64;
    // SAFETY: a path that ends with 0, then `text` with at most its size.
    unsafe {
        let file = syscall::syscall3(syscall::SYS_OPEN, DECISIONS_FILE.as_ptr() as u64, NEW, 0o600);
        if file < 0 {
            syscall::boot_log(b"exo_shield: the answers cannot be kept\n");
            return false;
        }
        let written = syscall::syscall3(syscall::SYS_WRITE, file as u64, kept.text.as_ptr() as u64, size);
        let saved = syscall::syscall3(syscall::SYS_FSYNC, file as u64, 0, 0);
        syscall::syscall1(syscall::SYS_CLOSE, file as u64);
        written == size as i64 && saved == 0
    }
}

fn question(rank: u32) -> Option<Question> {
    let mut question = Question::NONE;
    // SAFETY: `question` lives through the call, with its size.
    let found = unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, &raw mut question as u64, size_of::<Question>() as u64, QUESTION << 32 | u64::from(rank)) };
    (found == 1).then_some(question)
}

/// The kernel keeps 16 of them.
fn questions() -> impl Iterator<Item = Question> {
    (0..16).map_while(question)
}

fn answer_question(number: u32, verdict: u64) -> bool {
    // SAFETY: only numbers.
    unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, 0, verdict, ANSWER << 32 | u64::from(number)) == 0 }
}

/// What an answer for ever is about, as the size of its path: this folder, or the one of this file.
fn whole_folder_of(question: &Question) -> usize {
    let path = decisions::text_of(&question.path);
    if question.is(Question::IS_FOLDER) {
        return path.len();
    }
    path.iter().rposition(|&byte| byte == b'/').unwrap_or(0).max(1).min(path.len())
}

/// A program waits for the answer: the one that was given for ever, or that of whoever has started it.
fn look_at_questions() {
    const FOR_A_PERSON: u64 = 3;
    for question in questions().filter(|question| !question.is(Question::FOR_A_PERSON)) {
        let path = decisions::text_of(&question.path);
        let folder = &path[..whole_folder_of(&question)];
        let decisions = &KEPT.lock().decisions;
        let verdict = if decisions.allows(&question.code, folder, question.wanted) {
            ANSWER_FOLDER.into()
        } else if decisions.allows(&question.code, path, question.wanted) {
            ANSWER_YES.into()
        } else {
            FOR_A_PERSON
        };
        // It may have ended meanwhile.
        let _is_there = answer_question(question.number, verdict);
    }
}

fn code_of(story: u32) -> [u8; 32] {
    let mut code = [0u8; 32];
    // SAFETY: `code` lives through the call, with its size. Without an answer, it is nobody's.
    unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, code.as_mut_ptr() as u64, 32, CODE_OF << 32 | u64::from(story)) };
    code
}

/// A person has answered. `Err`: an error.
fn answered(number: u32, answer: u8) -> Result<(), i64> {
    let question = questions().find(|question| question.number == number).ok_or(syscall::ESRCH)?;
    let verdict = match answer {
        ANSWER_NO | ANSWER_YES | ANSWER_FOLDER => answer,
        ANSWER_ALWAYS if question.may_be_kept() => ANSWER_FOLDER,
        _ => return Err(syscall::EINVAL),
    };
    let mut is_kept = Ok(());
    if answer == ANSWER_ALWAYS {
        let mut decision = Decision { code: question.code, rights: question.wanted, why: 0, name: question.name, folder: question.path };
        decision.folder[whole_folder_of(&question)..].fill(0);
        is_kept = add_decision(decision);
    }
    if answer_question(number, verdict.into()) { is_kept } else { Err(syscall::ESRCH) }
}

fn add_decision(decision: Decision) -> Result<(), i64> {
    let mut kept = KEPT.lock();
    if !kept.decisions.add(decision) {
        return Err(syscall::ENOSPC);
    }
    if keep_the_decisions(&mut kept) { Ok(()) } else { Err(syscall::EIO) }
}

/// What the commands of people have done since the last time.
fn watch_the_stories(judge: &mut Judge) {
    const AT_ONCE: usize = 8;
    let mut seen = [Seen::default(); AT_ONCE];
    // The kernel keeps 256 of them.
    for _ in 0..32 {
        // SAFETY: `seen` lives through the call, with its size.
        let count = unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, seen.as_mut_ptr() as u64, AT_ONCE as u64, STORIES << 32) };
        let count = usize::try_from(count).unwrap_or(0).min(AT_ONCE);
        for story in &seen[..count] {
            let accepts = |why| KEPT.lock().decisions.accepts(&code_of(story.pid), why);
            let verdict = judge.watch(story, monotonic_ms(), || name_of(story.pid), accepts);
            carry_out(judge, verdict, story.pid);
            // Only now: one that waits must find what was decided.
            order(LOOKED, story.pid);
        }
        if count < AT_ONCE {
            break;
        }
    }
}

// ── Files ────────────────────────────────────────────────────────────────────

/// `activity::files::Offered`, in the kernel.
#[repr(C)]
struct File {
    number: u32,
    pid: u32,
    size: u64,
    /// Not 0: the administrator says that it is not what it looks like.
    is_forgiven: u64,
    path: [u8; 88],
}

const PIECE: usize = 64 << 10;

/// Too big for the stack.
struct Reader {
    rules: Rules,
    piece: [u8; OVERLAP + PIECE],
}

static READER: spin::Mutex<Reader> = spin::Mutex::new(Reader { rules: Rules::new(), piece: [0; OVERLAP + PIECE] });

/// The kernel only gives the file that was signed with the system.
fn read_the_rules() {
    const PATH: &[u8] = b"/etc/exoshield/rules\0";
    let mut reader = READER.lock();
    let Reader { rules, piece } = &mut *reader;
    // SAFETY: a path that ends with 0, then `piece` with its size.
    let size = unsafe {
        let file = syscall::syscall3(syscall::SYS_OPEN, PATH.as_ptr() as u64, 0, 0);
        let mut size = 0;
        while let Ok(more @ 1..) = usize::try_from(syscall::syscall3(syscall::SYS_READ, file as u64, piece[size..].as_mut_ptr() as u64, (piece.len() - size) as u64)) {
            size += more;
        }
        syscall::syscall1(syscall::SYS_CLOSE, file as u64);
        size
    };
    let is_good = size != 0 && size < piece.len() && rules.read(&piece[..size]).is_ok();
    syscall::boot_log(if is_good { b"exo_shield: the rules for files are read\n" } else { b"exo_shield: no rules for files, or wrong ones\n" });
}

/// Which rule a file that the kernel has offered is right for.
fn look_into(number: u32, size: u64) -> Option<usize> {
    let mut reader = READER.lock();
    let Reader { rules, piece } = &mut *reader;
    let (mut search, mut at, mut kept) = (None, 0u64, 0);
    while at < size {
        // SAFETY: the room after the bytes that are kept, with its size.
        let count = unsafe {
            syscall::syscall4(syscall::SYS_EXO_SHIELD_DRAIN, piece[kept..].as_mut_ptr() as u64, PIECE as u64, READ_FILE << 32 | u64::from(number), at)
        };
        let count = usize::try_from(count).unwrap_or(0).min(PIECE);
        if count == 0 {
            break;
        }
        let end = kept + count;
        let search = search.get_or_insert_with(|| rules.begin(&piece[..end]));
        rules.look(search, &piece[..end]);
        at += count as u64;
        kept = end.min(OVERLAP);
        piece.copy_within(end - kept..end, 0);
    }
    search.and_then(|search| rules.end(&search))
}

/// What a file that the kernel has offered holds, all of it, as a hash.
fn content_of(number: u32, size: u64) -> [u8; 32] {
    /// The kernel offers no more of a file, and a person who asks for a look says no size.
    const LARGEST: u64 = 64 << 20;
    let mut reader = READER.lock();
    let piece = &mut reader.piece[..PIECE];
    let (mut hasher, mut at) = (blake3::Hasher::new(), 0u64);
    while at < size.min(LARGEST) {
        // SAFETY: `piece` with its size.
        let count = unsafe { syscall::syscall4(syscall::SYS_EXO_SHIELD_DRAIN, piece.as_mut_ptr() as u64, PIECE as u64, READ_FILE << 32 | u64::from(number), at) };
        let Some(read @ [_, ..]) = usize::try_from(count).ok().and_then(|count| piece.get(..count)) else { break };
        hasher.update(read);
        at += read.len() as u64;
    }
    *hasher.finalize().as_bytes()
}

/// Whether the administrator has opened a dangerous file again. They have opened what it holds: with one more letter, or for
/// another file of the same name, it does not count.
fn is_accepted(number: u32, size: u64, forgiven: Option<[u8; NAME]>) -> bool {
    let code = content_of(number, size);
    if KEPT.lock().decisions.accepts(&code, Why::DangerousFile) {
        return true;
    }
    let Some(name) = forgiven else { return false };
    let decision = Decision { code, why: Why::DangerousFile as u32, name: core::array::from_fn(|i| name[i]), ..Decision::NONE };
    match add_decision(decision) {
        // Only until the machine stops: the journal says so.
        Ok(()) | Err(syscall::EIO) => true,
        Err(_) => {
            syscall::boot_log(b"exo_shield: this answer cannot be kept, the file stays closed\n");
            false
        }
    }
}

/// Looks at the files that programs have written. `true`: there are more.
fn look_at_files(judge: &mut Judge) -> bool {
    /// Between two looks at the messages.
    const AT_ONCE: u64 = 16 << 20;
    let mut done = 0;
    while done < AT_ONCE {
        let mut file = File { number: 0, pid: 0, size: 0, is_forgiven: 0, path: [0; 88] };
        // SAFETY: `file` lives through the call, with its size.
        let found = unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, &raw mut file as u64, size_of::<File>() as u64, NEXT_FILE << 32) };
        if found != 1 {
            return false;
        }
        let forgiven = (file.is_forgiven != 0).then(|| leaf(&file.path));
        let rule = look_into(file.number, file.size).filter(|_| !is_accepted(file.number, file.size, forgiven));
        // SAFETY: only numbers.
        unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, 0, rule.is_some().into(), JUDGED_FILE << 32 | u64::from(file.number)) };
        if let Some(rule) = rule {
            judge.dangerous_file(file.pid, leaf(&file.path), rule as u32, monotonic_ms());
            syscall::boot_log(b"exo_shield: a dangerous file is closed, see `exo shield`\n");
        }
        if let Some(name) = forgiven.filter(|_| rule.is_none()) {
            judge.file_is_back(name);
            syscall::boot_log(b"exo_shield: the administrator has opened a dangerous file again\n");
        }
        // Even an empty one takes a while.
        done += file.size + (64 << 10);
    }
    true
}

/// The name of a file without its folders, as much of it as a line has room for.
fn leaf(path: &[u8]) -> [u8; NAME] {
    let path = &path[..path.iter().position(|&byte| byte == 0).unwrap_or(path.len())];
    let name = &path[path.iter().rposition(|&byte| byte == b'/').map_or(0, |at| at + 1)..];
    let name = &name[..name.len().min(NAME)];
    let mut out = [0; NAME];
    out[..name.len()].copy_from_slice(name);
    out
}

fn hear_the_kernel(judge: &mut Judge) {
    look_at_questions();
    watch_the_stories(judge);
    const AT_ONCE: usize = 64;
    let mut events = [Event::default(); AT_ONCE];
    // Its list holds 256 of them.
    for _ in 0..4 {
        // SAFETY: `events` lives through the call, with its size.
        let count = unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, events.as_mut_ptr() as u64, AT_ONCE as u64, 0) };
        let count = usize::try_from(count).unwrap_or(0).min(AT_ONCE);
        for event in &events[..count] {
            hear(judge, event);
        }
        if count < AT_ONCE {
            break;
        }
    }
}

fn piece_of(bytes: &[u8], piece: usize, number: i64) -> Reply {
    let Some(piece) = bytes.chunks(syscall::PIECE).nth(piece) else { return Reply::new(syscall::EINVAL) };
    let mut reply = Reply::new(number);
    reply.data[..piece.len()].copy_from_slice(piece);
    reply
}

fn decision_name(judge: &Judge, pid: u32) -> [u8; decisions::NAME] {
    let name = judge.last_about(pid).map_or([0; NAME], |alert| alert.name);
    core::array::from_fn(|i| name[i])
}

fn answer(judge: &mut Judge, request: &Request) -> Reply {
    let number = u32::from_le_bytes([request.payload[0], request.payload[1], request.payload[2], request.payload[3]]);
    let class = syscall::peer_service_class(request.sender_pid);
    let mut reply = Reply::new(0);
    match request.msg_type {
        SHIELD_STATUS | SHIELD_LINE | SHIELD_RULE | SHIELD_STORY if ![SVC_INIT_SERVER, SVC_EXOSH, SVC_EXO_COMPOSITOR].contains(&class) => Reply::new(syscall::EPERM),
        SHIELD_STATUS => {
            let (lines, confined) = judge.count();
            reply.data[..4].copy_from_slice(&lines.to_le_bytes());
            reply.data[4..8].copy_from_slice(&confined.to_le_bytes());
            reply.data[8..16].copy_from_slice(&judge.heard.to_le_bytes());
            reply.data[16..24].copy_from_slice(&order(LOST, 0).to_le_bytes());
            reply.data[24..32].copy_from_slice(&monotonic_ms().to_le_bytes());
            reply
        }
        SHIELD_LINE => match judge.line(number as usize) {
            Some(line) => {
                // SAFETY: `Alert` only has numbers, without any hole between them, and fits in the answer.
                let bytes = unsafe { core::slice::from_raw_parts((&raw const line).cast::<u8>(), size_of::<Alert>()) };
                reply.data[..bytes.len()].copy_from_slice(bytes);
                reply
            }
            None => Reply::new(syscall::ENOENT),
        },
        SHIELD_RULE => {
            reply.data[..NAME].copy_from_slice(&READER.lock().rules.name(number as usize));
            reply
        }
        // A person asks about a file that their shell has opened: 0, or one more than the number of the rule.
        SHIELD_LOOK if class != SVC_EXOSH => Reply::new(syscall::EPERM),
        SHIELD_LOOK => {
            // SAFETY: only numbers.
            let file = unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, 0, number.into(), FILE_OF << 32 | u64::from(request.sender_pid)) };
            let Ok(file @ 1..) = u32::try_from(file) else { return Reply::new(syscall::EINVAL) };
            let rule = look_into(file, u64::MAX).filter(|_| !is_accepted(file, u64::MAX, None));
            // SAFETY: only numbers.
            unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, 0, rule.is_some().into(), JUDGED_FILE << 32 | u64::from(file)) };
            reply.data[..4].copy_from_slice(&rule.map_or(0, |rule| rule as u32 + 1).to_le_bytes());
            reply
        }
        SHIELD_STORY => match judge.story(number as usize / 2) {
            // It does not fit in one answer.
            Some(story) if number % 2 == 0 => {
                reply.data[..4].copy_from_slice(&story.seen.pid.to_le_bytes());
                reply.data[4..8].copy_from_slice(&story.seen.folders.to_le_bytes());
                reply.data[8..16].copy_from_slice(&story.seen.age_ms.to_le_bytes());
                reply.data[16..24].copy_from_slice(&story.at_ms.to_le_bytes());
                reply.data[24..24 + NAME].copy_from_slice(&story.name);
                reply
            }
            Some(story) => {
                for (bytes, count) in reply.data.chunks_exact_mut(4).zip(story.seen.counts) {
                    bytes.copy_from_slice(&u32::try_from(count).unwrap_or(u32::MAX).to_le_bytes());
                }
                reply
            }
            None => Reply::new(syscall::ENOENT),
        },
        // Whoever is at the console or at the desktop may end what they have started, without a password.
        SHIELD_END if ![SVC_EXOSH, SVC_EXO_COMPOSITOR].contains(&class) => Reply::new(syscall::EPERM),
        SHIELD_END if judge.waits(number) => {
            // Two halves: how many files are back, and how many are not.
            let given = u32::try_from(order(END, number)).unwrap_or(0);
            if given & 0xFFFF == 0 {
                judge.end(number);
            }
            reply.data[..4].copy_from_slice(&(given >> 16).to_le_bytes());
            reply.data[4..8].copy_from_slice(&(given & 0xFFFF).to_le_bytes());
            reply
        }
        SHIELD_END => Reply::new(syscall::ESRCH),
        SHIELD_QUESTION | SHIELD_ANSWER | SHIELD_DECISION | SHIELD_FORGET if ![SVC_EXOSH, SVC_EXO_COMPOSITOR].contains(&class) => Reply::new(syscall::EPERM),
        SHIELD_QUESTION => {
            let question = questions().filter(|question| question.is(Question::FOR_A_PERSON)).nth(number as usize / 8);
            question.map_or(Reply::new(syscall::ENOENT), |question| {
                // SAFETY: only numbers, without any hole between them.
                let bytes = unsafe { core::slice::from_raw_parts((&raw const question).cast::<u8>(), size_of::<Question>()) };
                piece_of(bytes, number as usize % 8, question.number.into())
            })
        }
        SHIELD_ANSWER => Reply::new(answered(number, request.payload[4]).err().unwrap_or(0)),
        SHIELD_DECISION => match KEPT.lock().decisions.get(number as usize / 8) {
            Some(decision) => {
                // SAFETY: only numbers, without any hole between them.
                let bytes = unsafe { core::slice::from_raw_parts((&raw const *decision).cast::<u8>(), size_of::<Decision>()) };
                piece_of(bytes, number as usize % 8, (number / 8).into())
            }
            None => Reply::new(syscall::ENOENT),
        },
        SHIELD_FORGET => {
            let mut kept = KEPT.lock();
            let is_done = kept.decisions.forget(number as usize) && keep_the_decisions(&mut kept);
            Reply::new(if is_done { 0 } else { syscall::ENOENT })
        }
        // `init` has asked for the password of the administrator.
        SHIELD_RELEASE if class != SVC_INIT_SERVER => Reply::new(syscall::EPERM),
        SHIELD_RELEASE => {
            let why = judge.last_about(number).map_or(0, |alert| alert.why);
            match judge.release(number) {
                Some(Verdict::Pause) => {
                    let is_for_ever = request.payload[4] == 1;
                    let decision = Decision { code: code_of(number), why: why.into(), name: decision_name(judge, number), ..Decision::NONE };
                    if is_for_ever && add_decision(decision).is_err() {
                        syscall::boot_log(b"exo_shield: this answer cannot be kept\n");
                    }
                    order(ALLOW, number);
                }
                Some(_) => {
                    order(RELEASE, number);
                }
                None => {}
            }
            reply
        }
        _ => Reply::new(syscall::EINVAL),
    }
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // Too big for the stack.
    static JUDGE: spin::Mutex<Judge> = spin::Mutex::new(Judge::new());
    let mut judge = JUDGE.lock();
    if !syscall::register_endpoint(b"exo_shield", SHIELD_ENDPOINT) {
        syscall::boot_log(b"exo_shield: register failed\n");
        loop {
            // SAFETY: ends this program.
            unsafe { syscall::syscall1(syscall::SYS_EXIT_GROUP, 1) };
        }
    }
    syscall::boot_log(b"exo_shield: registered\n");

    read_the_rules();
    read_the_decisions();
    find_those_held(&mut judge);

    let mut next = monotonic_ms();
    loop {
        let now = monotonic_ms();
        if now >= next {
            hear_the_kernel(&mut judge);
            let has_more = look_at_files(&mut judge);
            next = if has_more { now } else { now + PERIOD_MS };
        }
        let mut request = Request { sender_pid: 0, msg_type: 0, payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE] };
        // The time is an even number: the first bit says that there is one.
        let wait = next.saturating_sub(monotonic_ms()).clamp(2, PERIOD_MS) & !1;
        if let Ok(true) = syscall::recv_ipc_timeout(SHIELD_ENDPOINT, &mut request, wait) {
            // The kernel asks nothing, and only says that a program waits. What people read is up to date.
            hear_the_kernel(&mut judge);
            if request.sender_pid == 0 && look_at_files(&mut judge) {
                next = monotonic_ms();
            }
            if request.sender_pid != 0 {
                let reply = answer(&mut judge, &request);
                if request.msg_type == SHIELD_RELEASE {
                    // `init` does not wait for anybody.
                    continue;
                }
                let flags = syscall::ipc_send_timeout_flags(REPLY_TIMEOUT_MS);
                let (to, size) = (u64::from(request.sender_pid), size_of::<Reply>() as u64);
                // SAFETY: `reply` lives through the call, with its size. Whoever does not listen gets no answer.
                unsafe { syscall::syscall6(syscall::SYS_IPC_SEND, to, &raw const reply as u64, size, flags, 0, 0) };
            }
        }
    }
}

exo_syscall_abi::ring1_nostd_panic_handler!(b"");
