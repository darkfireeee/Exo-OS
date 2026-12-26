//! What `exo_shield` holds and has found, for whoever is at the desktop, and the password that opens the screen.
//!
//! Nothing here decides: `exo_shield` ends a program, and `init` checks the password.

use crate::i18n::Lang;

/// A program that waits for a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub pid: u32,
    pub name: String,
    why: u8,
    /// It has ended on its own: only its files are left to give back.
    pub has_ended: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shield {
    /// The server answers.
    pub is_there: bool,
    pub held: Vec<Held>,
    /// The last alerts, the newest first: a name and what was seen.
    pub alerts: Vec<(String, u8)>,
}

/// A program that was started from the desktop wants a file that it was not given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asked {
    pub number: u32,
    pub name: String,
    pub path: String,
    wanted: u32,
    pub is_folder: bool,
    pub may_be_kept: bool,
}

impl Asked {
    #[cfg(any(target_os = "exo", test))]
    fn new(question: &exo_syscall_abi::Question) -> Self {
        Self {
            number: question.number,
            name: name_in(&question.name),
            path: name_in(&question.path),
            wanted: question.wanted,
            is_folder: question.is(exo_syscall_abi::Question::IS_FOLDER),
            may_be_kept: question.may_be_kept(),
        }
    }

    pub fn what(&self, lang: Lang) -> &'static str {
        let has = |right: u64| u64::from(self.wanted) & right != 0;
        match (has(exo_syscall_abi::EXO_FILES_READ), has(exo_syscall_abi::EXO_FILES_CHANGE)) {
            (true, true) => lang.pick("veut lire et modifier", "wants to read and change"),
            // To read a folder is to see what is in it, and not to read that.
            (true, false) if self.is_folder => lang.pick("veut voir les noms de", "wants to see the names in"),
            (true, false) => lang.pick("veut lire", "wants to read"),
            (false, true) => lang.pick("veut modifier ou effacer", "wants to change or remove"),
            (false, false) => lang.pick("veut créer", "wants to make"),
        }
    }

    /// The folder that an answer may be about.
    pub fn folder(&self) -> &str {
        match self.path.rfind('/') {
            _ if self.is_folder => &self.path,
            Some(0) | None => "/",
            Some(at) => &self.path[..at],
        }
    }
}

/// Whether the screen opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Password {
    Right,
    Wrong,
    /// Too many wrong ones: not even a right one is looked at for a while.
    TooSoon,
    /// Nobody has chosen one on this machine.
    None,
}

pub const LONGEST_PASSWORD: usize = 64;

/// A password does not stay in the memory of the desktop.
pub fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: a valid reference.
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
}

/// What is typed on the closed screen. The console reads the letters of an American keyboard, whatever the one of the desktop:
/// a password that was chosen there is tried as it was typed there too.
#[derive(Default)]
pub struct Lock {
    typed: Vec<u8>,
    typed_as_on_the_console: Vec<u8>,
    pub is_protected: bool,
    pub last: Option<Password>,
}

impl Drop for Lock {
    fn drop(&mut self) {
        self.forget();
    }
}

impl Lock {
    pub fn close() -> Self {
        // Never enlarged: no copy stays behind.
        let empty = || Vec::with_capacity(LONGEST_PASSWORD);
        Self { typed: empty(), typed_as_on_the_console: empty(), is_protected: try_password(b"") != Password::None, last: None }
    }

    pub fn letters(&self) -> usize {
        self.typed_as_on_the_console.len()
    }

    pub fn add(&mut self, letter: Option<char>, on_the_console: u8) {
        let letter = letter.filter(char::is_ascii).map_or(on_the_console, |letter| letter as u8);
        if self.letters() < LONGEST_PASSWORD && (0x20..0x7F).contains(&on_the_console) {
            self.typed.push(letter);
            self.typed_as_on_the_console.push(on_the_console);
        }
    }

    pub fn remove_last(&mut self) {
        for typed in [&mut self.typed, &mut self.typed_as_on_the_console] {
            if let Some(last) = typed.last_mut() {
                wipe(core::slice::from_mut(last));
            }
            typed.pop();
        }
    }

    fn forget(&mut self) {
        for typed in [&mut self.typed, &mut self.typed_as_on_the_console] {
            wipe(typed);
            typed.clear();
        }
    }

    /// `true`: the screen opens.
    pub fn try_it(&mut self) -> bool {
        if !self.is_protected {
            return true;
        }
        if self.letters() == 0 {
            return false;
        }
        let mut found = try_password(&self.typed_as_on_the_console);
        if found == Password::Wrong && self.typed != self.typed_as_on_the_console {
            found = try_password(&self.typed);
        }
        self.forget();
        self.last = Some(found);
        matches!(found, Password::Right | Password::None)
    }
}

/// `judge::Verdict::Pause`, `judge::HAS_ENDED` and `judge::Why::DangerousFile`.
const PAUSE: u8 = 4;
const HAS_ENDED: u8 = 1;
const DANGEROUS_FILE: u8 = 14;

pub fn reason(why: u8, lang: Lang) -> &'static str {
    if lang != Lang::Fr {
        return if why == DANGEROUS_FILE { "is a dangerous file, closed to everybody" } else { exo_syscall_abi::shield_reason(why) };
    }
    match why {
        1 => "voulait changer le système",
        2 => "voulait un fichier qui n'est pas à lui",
        3 => "a lancé un programme non signé",
        4 => "a utilisé un appel auquel il avait renoncé",
        5 => "a écrit à un serveur qui ne l'écoute pas",
        6 => "voulait exécuter des données",
        7 => "a montré une clé ou un jeton qui n'est pas à lui",
        8 => "a planté",
        9 => "lance des programmes qui plantent en série",
        10 => "essaie toutes les portes du réseau",
        11 => "donne son clavier et son écran au réseau",
        12 => "transformait des fichiers en bruit, comme pour demander une rançon",
        13 => "envoyait beaucoup de fichiers dehors",
        DANGEROUS_FILE => "est un fichier dangereux, fermé à tout le monde",
        15 => "vidait les fichiers un par un",
        16 => "faisait un peu de tout ce que font les attaques",
        17 => "modifiait des fichiers quand la machine s'est arrêtée",
        _ => "a fait quelque chose d'inconnu",
    }
}

impl Held {
    pub fn reason(&self, lang: Lang) -> &'static str {
        reason(self.why, lang)
    }
}

/// A name that a program has chosen: only what can be drawn.
#[cfg(any(target_os = "exo", test))]
fn name_in(bytes: &[u8]) -> String {
    let name = bytes.split(|&byte| byte == 0).next().unwrap_or_default();
    String::from_utf8_lossy(name).chars().map(|letter| if letter.is_control() { '?' } else { letter }).collect()
}

/// One line of `judge::Alert`.
#[cfg(any(target_os = "exo", test))]
fn take_in(shield: &mut Shield, line: &[u8; 56]) {
    let pid = u32::from_le_bytes([line[0], line[1], line[2], line[3]]);
    let [why, verdict, is_over] = [line[16], line[17], line[18]];
    let name = name_in(&line[24..48]);
    if verdict == PAUSE && is_over <= HAS_ENDED {
        shield.held.push(Held { pid, name: name.clone(), why, has_ended: is_over == HAS_ENDED });
    }
    shield.alerts.push((name, why));
}

#[cfg(target_os = "exo")]
mod system {
    use super::{take_in, Password, Shield};
    use exo_syscall_abi as syscall;

    const SHORT_MS: u64 = 200;

    fn ask(kind: u32, number: u32, patience_ms: u64) -> Result<syscall::Answer, i64> {
        syscall::ask(syscall::SHIELD_ENDPOINT, kind, &number.to_le_bytes(), patience_ms)
    }

    pub fn poll() -> Shield {
        const LINES: u32 = 8;
        let Ok(status) = ask(syscall::SHIELD_STATUS, 0, SHORT_MS) else { return Shield::default() };
        let mut shield = Shield { is_there: true, ..Shield::default() };
        for rank in 0..status.u32(0).min(LINES) {
            let Ok(line) = ask(syscall::SHIELD_LINE, rank, SHORT_MS) else { break };
            take_in(&mut shield, &line.data);
        }
        shield
    }

    /// The oldest question of a program of the desktop. The shell shows those of its own.
    pub fn question() -> Option<super::Asked> {
        (0..16).map_while(|rank| syscall::question_for_a_person(rank).ok()).find(|question| question.is(syscall::Question::FROM_THE_DESKTOP)).map(|question| super::Asked::new(&question))
    }

    pub fn answer(number: u32, answer: u8) -> Result<(), i64> {
        let mut content = [0u8; 5];
        content[..4].copy_from_slice(&number.to_le_bytes());
        content[4] = answer;
        syscall::ask(syscall::SHIELD_ENDPOINT, syscall::SHIELD_ANSWER, &content, 2000).map(|_| ())
    }

    pub fn end(pid: u32) -> Result<(u32, u32), i64> {
        /// Large files may take long to write.
        const PATIENCE_MS: u64 = 15_000;
        ask(syscall::SHIELD_END, pid, PATIENCE_MS).map(|given| (given.u32(0), given.u32(4)))
    }

    pub fn try_password(password: &[u8]) -> Password {
        const INIT_ENDPOINT: u64 = 1;
        const UNLOCK: u32 = 13;
        /// A password takes a while to check, on purpose.
        const PATIENCE_MS: u64 = 20_000;
        /// Whether there is one at all: nothing to check.
        const SHORT_PATIENCE_MS: u64 = 1000;
        let mut content = [0u8; 1 + super::LONGEST_PASSWORD];
        let Some(place) = content.get_mut(1..=password.len()) else { return Password::Wrong };
        place.copy_from_slice(password);
        content[0] = password.len() as u8;
        let answer = syscall::ask(INIT_ENDPOINT, UNLOCK, &content[..=password.len()], if password.is_empty() { SHORT_PATIENCE_MS } else { PATIENCE_MS });
        super::wipe(&mut content);
        match answer {
            Ok(_) => Password::Right,
            Err(syscall::ENOENT) => Password::None,
            Err(syscall::EAGAIN) => Password::TooSoon,
            // Nobody opens because `init` does not answer.
            Err(_) => Password::Wrong,
        }
    }
}

#[cfg(not(target_os = "exo"))]
mod system {
    use super::{Password, Shield};

    pub fn poll() -> Shield {
        Shield::default()
    }

    pub fn question() -> Option<super::Asked> {
        None
    }

    pub fn answer(_number: u32, _answer: u8) -> Result<(), i64> {
        Err(exo_syscall_abi::ESRCH)
    }

    pub fn end(_pid: u32) -> Result<(u32, u32), i64> {
        Err(exo_syscall_abi::ESRCH)
    }

    pub fn try_password(password: &[u8]) -> Password {
        match password {
            b"right" => Password::Right,
            b"too soon" => Password::TooSoon,
            _ => Password::Wrong,
        }
    }
}

pub use system::{answer, end, poll, question, try_password};

#[cfg(test)]
mod tests {
    use super::*;

    fn line(pid: u32, why: u8, verdict: u8, is_over: u8, name: &[u8]) -> [u8; 56] {
        let mut line = [0; 56];
        line[..4].copy_from_slice(&pid.to_le_bytes());
        line[16..19].copy_from_slice(&[why, verdict, is_over]);
        line[24..24 + name.len()].copy_from_slice(name);
        line
    }

    #[test]
    fn only_what_waits_for_a_person_is_held() {
        let mut shield = Shield::default();
        for line in [line(70, 12, 4, 0, b"ransom"), line(71, 13, 4, 1, b"thief"), line(72, 12, 4, 2, b"let go"), line(73, 12, 4, 3, b"ended"), line(74, 1, 1, 0, b"told")] {
            take_in(&mut shield, &line);
        }
        assert_eq!(shield.held.iter().map(|held| (held.pid, held.has_ended)).collect::<Vec<_>>(), [(70, false), (71, true)]);
        assert_eq!(shield.alerts.len(), 5);
    }

    #[test]
    fn a_question_says_which_folder() {
        let mut question = exo_syscall_abi::Question::NONE;
        question.path[..12].copy_from_slice(b"/home/user/a");
        let asked = |question: &exo_syscall_abi::Question| (Asked::new(question).folder().to_string(), Asked::new(question).may_be_kept);
        assert_eq!(asked(&question), ("/home/user".into(), false));
        (question.flags, question.code[0]) = (exo_syscall_abi::Question::IS_FOLDER, 1);
        assert_eq!(asked(&question), ("/home/user/a".into(), true));
        question.path = [0; 192];
        question.path[..2].copy_from_slice(b"/a");
        question.flags = 0;
        assert_eq!(asked(&question).0, "/");
    }

    #[test]
    fn only_the_password_opens_the_screen() {
        let mut lock = Lock::close();
        assert!(lock.is_protected && !lock.try_it());
        let type_in = |lock: &mut Lock, text: &[u8]| text.iter().for_each(|&letter| lock.add(Some(char::from(letter)), letter));
        type_in(&mut lock, b"wrong");
        assert!(!lock.try_it() && lock.last == Some(Password::Wrong) && lock.letters() == 0);
        type_in(&mut lock, b"rightt");
        lock.remove_last();
        assert!(lock.try_it());
        type_in(&mut lock, b"too soon");
        assert!(!lock.try_it() && lock.last == Some(Password::TooSoon));
        // Chosen on the console, typed on the keyboard of the desktop.
        for (letter, on_the_console) in [('e', b'r'), ('o', b'i'), ('f', b'g'), ('g', b'h'), ('r', b't')] {
            lock.add(Some(letter), on_the_console);
        }
        assert!(lock.try_it());
        // Keys without a letter, and too many letters.
        lock.add(None, 0);
        assert_eq!(lock.letters(), 0);
        (0..200).for_each(|_| lock.add(Some('a'), b'a'));
        assert!(lock.letters() == LONGEST_PASSWORD && !lock.try_it());
    }

    #[test]
    fn a_name_does_not_write_on_the_screen() {
        assert_eq!(name_in(b"a\x1b[2J\nb\0hidden"), "a?[2J?b");
        for why in 0..=u8::MAX {
            assert!(!reason(why, Lang::Fr).is_empty() && !reason(why, Lang::En).is_empty());
        }
    }
}
