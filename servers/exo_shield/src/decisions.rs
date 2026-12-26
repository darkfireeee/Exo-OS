//! Answers that a person has given for ever, to one program and to no other.
//!
//! A program is known by the hash of its file, or of its script: the same name with another content asks again. A command of
//! the system has none: nothing is given to it for ever.
//!
//! They are kept in a file that only this server reads and writes, one on each line: `hash what name folder`.

use crate::judge::Why;

pub const PATH: usize = 192;
pub const NAME: usize = 16;
pub const MOST: usize = 64;
/// Of the file, at most.
pub const TEXT: usize = MOST * (64 + 1 + 4 + 1 + NAME + 1 + PATH + 1);

/// `security/capability/files.rs`, in the kernel.
pub const READ: u32 = 1 << 0;
pub const CHANGE: u32 = 1 << 1;
pub const MAKE: u32 = 1 << 20;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub code: [u8; 32],
    /// The rights on `folder`, or 0.
    pub rights: u32,
    /// What it is no longer held for (`Why`), or 0.
    pub why: u32,
    pub name: [u8; NAME],
    /// A folder and all that is in it, or one file.
    pub folder: [u8; PATH],
}

const _: () = assert!(size_of::<Decision>() == 248);

impl Decision {
    pub const NONE: Self = Self { code: [0; 32], rights: 0, why: 0, name: [0; NAME], folder: [0; PATH] };

    fn is_there(&self) -> bool {
        self.code != [0; 32]
    }
}

pub fn text_of(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().position(|&byte| byte == 0).unwrap_or(bytes.len())]
}

fn is_in(path: &[u8], folder: &[u8]) -> bool {
    folder == b"/" || path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
}

pub struct Decisions([Decision; MOST]);

/// A right, and the letter of a line of the file.
const LETTERS: [(u32, u8); 3] = [(READ, b'r'), (CHANGE, b'w'), (MAKE, b'n')];

impl Decisions {
    pub const fn new() -> Self {
        Self([Decision::NONE; MOST])
    }

    fn all(&self) -> impl Iterator<Item = &Decision> {
        self.0.iter().filter(|decision| decision.is_there())
    }

    pub fn get(&self, rank: usize) -> Option<&Decision> {
        self.all().nth(rank)
    }

    /// Whether this program was told yes for ever, for all of these rights.
    pub fn allows(&self, code: &[u8; 32], path: &[u8], wanted: u32) -> bool {
        let rights = self.all().filter(|decision| decision.code == *code && decision.rights != 0 && is_in(path, text_of(&decision.folder)));
        let given = rights.fold(0, |given, decision| given | decision.rights);
        // Whoever may change a folder may add to it.
        let given = if given & CHANGE != 0 { given | MAKE } else { given };
        *code != [0; 32] && wanted != 0 && given & wanted == wanted
    }

    /// Whether this program is no longer held for this.
    pub fn accepts(&self, code: &[u8; 32], why: Why) -> bool {
        self.all().any(|decision| decision.code == *code && decision.why == why as u32)
    }

    /// `false`: nobody has a code of zeros, a name with letters that a line cannot hold is refused, and there is no room for ever.
    pub fn add(&mut self, mut decision: Decision) -> bool {
        let folder = text_of(&decision.folder);
        let is_good = decision.is_there() && (decision.rights != 0) != (decision.why != 0) && !folder.contains(&b'\n') && (decision.rights == 0 || folder.first() == Some(&b'/'));
        if !is_good {
            return false;
        }
        for letter in &mut decision.name {
            if *letter != 0 && !letter.is_ascii_graphic() {
                *letter = b'?';
            }
        }
        if self.all().any(|known| *known == decision) {
            return true;
        }
        let place = self.0.iter_mut().find(|place| !place.is_there());
        place.map(|place| *place = decision).is_some()
    }

    pub fn forget(&mut self, rank: usize) -> bool {
        let Some(at) = self.0.iter().enumerate().filter(|(_, decision)| decision.is_there()).nth(rank).map(|(at, _)| at) else { return false };
        // The others keep their order.
        self.0.copy_within(at + 1.., at);
        self.0[MOST - 1] = Decision::NONE;
        true
    }

    /// The lines of the file. A line that is wrong is left out: it gives nothing.
    pub fn read(&mut self, text: &[u8]) {
        *self = Self::new();
        for line in text.split(|&byte| byte == b'\n') {
            if let Some(decision) = parse(line) {
                self.add(decision);
            }
        }
    }

    /// How many bytes of `out` are the file.
    pub fn write(&self, out: &mut [u8; TEXT]) -> usize {
        let mut size = 0;
        let mut put = |bytes: &[u8]| {
            out[size..size + bytes.len()].copy_from_slice(bytes);
            size += bytes.len();
        };
        for decision in self.all() {
            for byte in decision.code {
                const DIGITS: &[u8; 16] = b"0123456789abcdef";
                put(&[DIGITS[usize::from(byte >> 4)], DIGITS[usize::from(byte & 15)]]);
            }
            put(b" ");
            if decision.why != 0 {
                put(&[b'0' + (decision.why / 10 % 10) as u8, b'0' + (decision.why % 10) as u8]);
            }
            LETTERS.iter().filter(|(right, _)| decision.rights & right != 0).for_each(|(_, letter)| put(&[*letter]));
            put(b" ");
            put(text_of(&decision.name));
            put(b" ");
            put(text_of(&decision.folder));
            put(b"\n");
        }
        size
    }
}

impl Default for Decisions {
    fn default() -> Self {
        Self::new()
    }
}

fn parse(line: &[u8]) -> Option<Decision> {
    let mut parts = line.splitn(4, |&byte| byte == b' ');
    let (code, what, name, folder) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let mut decision = Decision::NONE;
    if code.len() != 64 || name.len() > NAME || folder.len() > PATH || folder.contains(&0) || name.contains(&0) {
        return None;
    }
    let digit = |byte: u8| char::from(byte).to_digit(16).map(|digit| digit as u8);
    for (byte, pair) in decision.code.iter_mut().zip(code.chunks_exact(2)) {
        *byte = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    if what.iter().all(u8::is_ascii_digit) {
        decision.why = what.iter().fold(0, |number, digit| number * 10 + u32::from(digit - b'0'));
    } else {
        for letter in what {
            decision.rights |= LETTERS.iter().find(|(_, known)| known == letter)?.0;
        }
    }
    decision.name[..name.len()].copy_from_slice(name);
    decision.folder[..folder.len()].copy_from_slice(folder);
    Some(decision)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(code: u8, rights: u32, why: u32, folder: &[u8]) -> Decision {
        let mut decision = Decision { code: [code; 32], rights, why, ..Decision::NONE };
        decision.name[..4].copy_from_slice(b"tool");
        decision.folder[..folder.len()].copy_from_slice(folder);
        decision
    }

    #[test]
    fn a_program_has_what_it_was_told_and_another_one_has_nothing() {
        let mut all = Decisions::new();
        assert!(all.add(decision(7, READ, 0, b"/home/u/d")) && all.add(decision(7, CHANGE, 0, b"/home/u/d/e")));
        assert!(all.allows(&[7; 32], b"/home/u/d/x", READ) && all.allows(&[7; 32], b"/home/u/d/e/y", READ | CHANGE | MAKE));
        for (code, path, wanted) in [(7, &b"/home/u/d/x"[..], CHANGE), (7, b"/home/u/dd", READ), (7, b"/home/u", READ), (8, b"/home/u/d/x", READ), (0, b"/home/u/d/x", READ), (7, b"/home/u/d/x", 0)] {
            assert!(!all.allows(&[code; 32], path, wanted), "{code} {wanted}");
        }
        assert!(all.add(decision(9, 0, Why::SendsFilesAway as u32, b"")));
        assert!(all.accepts(&[9; 32], Why::SendsFilesAway) && !all.accepts(&[9; 32], Why::TakesHostages) && !all.accepts(&[7; 32], Why::SendsFilesAway));
        assert!(!all.allows(&[9; 32], b"/home/u/d", READ));
    }

    #[test]
    fn nothing_is_given_to_nobody() {
        let mut all = Decisions::new();
        for wrong in [decision(0, READ, 0, b"/"), decision(1, 0, 0, b"/"), decision(1, READ, 13, b"/"), decision(1, READ, 0, b""), decision(1, READ, 0, b"home"), decision(1, READ, 0, b"/a\nb")] {
            assert!(!all.add(wrong));
        }
        assert!(all.get(0).is_none());
    }

    #[test]
    fn they_are_the_same_after_a_restart() {
        let mut all = Decisions::new();
        for i in 1..=MOST as u8 {
            let mut one = decision(i, [READ, CHANGE | READ, MAKE][usize::from(i % 3)], 0, b"/home/u/a folder with spaces");
            one.folder[10] = b'0' + i % 10;
            one.name[3] = [b' ', 0x1B, b'x'][usize::from(i % 3)];
            assert!(all.add(one));
        }
        assert!(!all.add(decision(200, READ, 0, b"/x")), "full");
        assert!(all.forget(3) && !all.forget(MOST - 1) && all.add(decision(201, 0, 13, b"")));
        let mut text = [0; TEXT];
        let size = all.write(&mut text);
        let mut again = Decisions::new();
        again.read(&text[..size]);
        assert!((0..=MOST).all(|rank| again.get(rank) == all.get(rank)));
    }

    #[test]
    fn a_file_that_is_wrong_gives_nothing() {
        let mut all = Decisions::new();
        let code = [b'a'; 64];
        for line in [&b""[..], b"x", b"r tool /", &[&code[..63], b" r tool /"].concat(), &[&code[..], b" q tool /"].concat(), &[&code[..], b" r tool"].concat(), &[&code[..], b"  tool /"].concat(), &[&code[..], b" r a_name_that_is_too_long /"].concat()] {
            all.read(line);
            assert!(all.get(0).is_none(), "{line:?}");
        }
        for byte in 0..=255u8 {
            all.read(&[byte; 700]);
        }
        all.read(&[&code[..], b" rw tool /home/u\n"].concat());
        assert!(all.allows(&[0xAA; 32], b"/home/u/x", READ | CHANGE));
    }
}
