//! What a file holds: the signatures of known attacks.
//!
//! The rules come from `/etc/exoshield/rules`, that the kernel only gives if it is the signed one. One rule:
//!
//! ```text
//! rule Linux.Mirai
//! about a worm that takes devices one after the other
//! in program
//! need 2
//! text /bin/busybox MIRAI
//! hex 7f 45 4c 46 ?? 01
//! ```
//!
//! `in`: `program`, `script` or `any`. `need`: how many of its lines have to be there, all of them without it.
//!
//! A file is read in pieces, once, whatever the number of rules: three letters of each line are enough to pass over nearly
//! everything. No memory is asked for: what a hostile file can make this server do is known in advance.

pub const RULES: usize = 256;
const LINES: usize = 1024;
const BYTES: usize = 32 << 10;
/// Longest line, in bytes. Two pieces of a file have as many in common, but for one.
pub const LONGEST: usize = 64;
/// What two pieces of a file have in common.
pub const OVERLAP: usize = LONGEST - 1;
const SHORTEST: usize = 4;
const NAME: usize = 24;

/// What a file is, by its first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Any = 0,
    Program = 1,
    Script = 2,
}

impl Kind {
    pub fn of(beginning: &[u8]) -> Self {
        if beginning.starts_with(b"\x7fELF") {
            return Self::Program;
        }
        let is_text = |byte: &u8| *byte >= b' ' || b"\t\n\r\x0c\x1b".contains(byte);
        if !beginning.is_empty() && beginning.iter().take(512).all(is_text) { Self::Script } else { Self::Any }
    }
}

#[derive(Clone, Copy)]
struct Line {
    /// Where its bytes are, and then as many that say which ones count.
    at: u16,
    size: u8,
    /// Where the three letters are, that are looked for first.
    anchor: u8,
    hash: u16,
    rule: u16,
}

#[derive(Clone, Copy)]
struct Rule {
    name: [u8; NAME],
    kind: Kind,
    need: u8,
    count: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrong {
    /// This line cannot be read.
    Line(u32),
    TooMany,
}

pub struct Rules {
    bytes: [u8; BYTES],
    used: usize,
    /// By the hash of their three letters.
    lines: [Line; LINES],
    line_count: usize,
    rules: [Rule; RULES],
    rule_count: usize,
    /// The hashes that some line has.
    known: [u64; 1024],
}

/// What was found so far in one file.
#[derive(Clone)]
pub struct Search {
    kind: Kind,
    found: [u64; LINES / 64],
}

fn hash(letters: &[u8]) -> u16 {
    let word = u32::from(letters[0]) | u32::from(letters[1]) << 8 | u32::from(letters[2]) << 16;
    (word.wrapping_mul(0x9E37_79B1) >> 16) as u16
}

impl Default for Rules {
    fn default() -> Self {
        Self::new()
    }
}

impl Rules {
    pub const fn new() -> Self {
        let line = Line { at: 0, size: 0, anchor: 0, hash: 0, rule: 0 };
        let rule = Rule { name: [0; NAME], kind: Kind::Any, need: 0, count: 0 };
        Self { bytes: [0; BYTES], used: 0, lines: [line; LINES], line_count: 0, rules: [rule; RULES], rule_count: 0, known: [0; 1024] }
    }

    pub fn count(&self) -> usize {
        self.rule_count
    }

    pub fn name(&self, rule: usize) -> [u8; NAME] {
        self.rules.get(rule).map_or([0; NAME], |rule| rule.name)
    }

    /// Reads all the rules, or none.
    pub fn read(&mut self, text: &[u8]) -> Result<(), Wrong> {
        self.forget();
        let done = self.read_lines(text);
        if done.is_err() {
            self.forget();
        } else {
            self.lines[..self.line_count].sort_unstable_by_key(|line| line.hash);
        }
        done
    }

    fn forget(&mut self) {
        (self.used, self.line_count, self.rule_count, self.known) = (0, 0, 0, [0; 1024]);
    }

    fn read_lines(&mut self, text: &[u8]) -> Result<(), Wrong> {
        for (number, line) in text.split(|&byte| byte == b'\n').enumerate() {
            let line = line.trim_ascii();
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let wrong = Wrong::Line(number as u32 + 1);
            let (word, rest) = line.split_at(line.iter().position(|&byte| byte == b' ').ok_or(wrong)?);
            let rest = rest.trim_ascii();
            match word {
                b"rule" => {
                    self.check_last(wrong)?;
                    let rule = self.rules.get_mut(self.rule_count).ok_or(Wrong::TooMany)?;
                    if rest.len() > NAME || rest.contains(&b' ') {
                        return Err(wrong);
                    }
                    *rule = Rule { name: [0; NAME], kind: Kind::Any, need: 0, count: 0 };
                    rule.name[..rest.len()].copy_from_slice(rest);
                    self.rule_count += 1;
                }
                b"about" => {
                    self.last().ok_or(wrong)?;
                }
                b"in" => {
                    self.last().ok_or(wrong)?.kind = match rest {
                        b"any" => Kind::Any,
                        b"program" => Kind::Program,
                        b"script" => Kind::Script,
                        _ => return Err(wrong),
                    };
                }
                b"need" => {
                    let need = core::str::from_utf8(rest).ok().and_then(|text| text.parse().ok()).filter(|&need| need != 0);
                    self.last().ok_or(wrong)?.need = need.ok_or(wrong)?;
                }
                b"text" => self.add_line(rest.iter().map(|&byte| Some(byte)), wrong)?,
                b"hex" => {
                    let digits = |word: &[u8]| match word {
                        b"??" => Ok(None),
                        [_, _] => core::str::from_utf8(word).ok().and_then(|word| u8::from_str_radix(word, 16).ok()).map(Some).ok_or(wrong),
                        _ => Err(wrong),
                    };
                    let words = || rest.split(|&byte| byte == b' ').filter(|word| !word.is_empty()).map(digits);
                    if let Some(error) = words().find_map(Result::err) {
                        return Err(error);
                    }
                    self.add_line(words().map(|word| word.unwrap_or(None)), wrong)?;
                }
                _ => return Err(wrong),
            }
        }
        self.check_last(Wrong::Line(0))
    }

    fn last(&mut self) -> Option<&mut Rule> {
        self.rules[..self.rule_count].last_mut()
    }

    /// The rule that ends here can be right.
    fn check_last(&mut self, wrong: Wrong) -> Result<(), Wrong> {
        let Some(rule) = self.last() else { return Ok(()) };
        if rule.need == 0 {
            rule.need = rule.count;
        }
        if rule.count == 0 || rule.need > rule.count { Err(wrong) } else { Ok(()) }
    }

    /// `None`: any byte.
    fn add_line(&mut self, bytes: impl Iterator<Item = Option<u8>>, wrong: Wrong) -> Result<(), Wrong> {
        let mut line = [None; LONGEST];
        let mut size = 0;
        for byte in bytes {
            *line.get_mut(size).ok_or(wrong)? = byte;
            size += 1;
        }
        let line = &line[..size];
        // Three letters that are always the same, and not three times the same one, or it would be looked for everywhere.
        let is_good = |letters: &[Option<u8>]| letters.iter().all(Option::is_some) && letters.iter().any(|letter| *letter != letters[0]);
        let anchor = line.windows(3).position(is_good).filter(|_| size >= SHORTEST).ok_or(wrong)?;
        if self.line_count >= LINES || self.used + 2 * size > BYTES {
            return Err(Wrong::TooMany);
        }
        let rule = self.rule_count.checked_sub(1).ok_or(wrong)?;
        let (at, middle) = (self.used, self.used + size);
        for (i, byte) in line.iter().enumerate() {
            self.bytes[at + i] = byte.unwrap_or(0);
            self.bytes[middle + i] = if byte.is_some() { 0xFF } else { 0 };
        }
        self.used += 2 * size;
        let hash = hash(&self.bytes[at + anchor..at + anchor + 3]);
        self.known[usize::from(hash) / 64] |= 1 << (hash % 64);
        self.lines[self.line_count] = Line { at: at as u16, size: size as u8, anchor: anchor as u8, hash, rule: rule as u16 };
        self.line_count += 1;
        self.rules[rule].count = self.rules[rule].count.checked_add(1).ok_or(wrong)?;
        Ok(())
    }

    pub fn begin(&self, beginning: &[u8]) -> Search {
        Search { kind: Kind::of(beginning), found: [0; LINES / 64] }
    }

    /// One more piece of the file. It begins with the last `OVERLAP` bytes of the one before.
    pub fn look(&self, search: &mut Search, piece: &[u8]) {
        for (at, letters) in piece.windows(3).enumerate() {
            let hash = hash(letters);
            if self.known[usize::from(hash) / 64] & 1 << (hash % 64) == 0 {
                continue;
            }
            let lines = &self.lines[..self.line_count];
            let first = lines.partition_point(|line| line.hash < hash);
            for (i, line) in lines[first..].iter().take_while(|line| line.hash == hash).enumerate() {
                let size = usize::from(line.size);
                let Some(there) = at.checked_sub(line.anchor.into()).and_then(|start| piece.get(start..start + size)) else { continue };
                let (wanted, counts) = self.bytes[line.at.into()..usize::from(line.at) + 2 * size].split_at(size);
                if there.iter().zip(wanted).zip(counts).all(|((there, wanted), counts)| there & counts == *wanted) {
                    search.found[(first + i) / 64] |= 1 << ((first + i) % 64);
                }
            }
        }
    }

    /// The first rule that this file is right for.
    pub fn end(&self, search: &Search) -> Option<usize> {
        let mut found = [0u8; RULES];
        for i in (0..self.line_count).filter(|i| search.found[i / 64] & 1 << (i % 64) != 0) {
            found[usize::from(self.lines[i].rule)] += 1;
        }
        self.rules[..self.rule_count].iter().zip(found).position(|(rule, found)| found >= rule.need && [Kind::Any, search.kind].contains(&rule.kind))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{boxed::Box, format, string::String, vec, vec::Vec};

    fn rules(text: &str) -> Box<Rules> {
        let mut rules = Box::new(Rules::new());
        rules.read(text.as_bytes()).expect("good rules");
        rules
    }

    /// As the server does, in pieces of this size.
    fn search(rules: &Rules, file: &[u8], piece: usize) -> Option<String> {
        let mut search = rules.begin(&file[..file.len().min(512)]);
        let mut at = 0;
        loop {
            let end = file.len().min(at + piece);
            rules.look(&mut search, &file[at..end]);
            if end == file.len() {
                break;
            }
            at = end - OVERLAP;
        }
        rules.end(&search).map(|rule| String::from_utf8_lossy(&rules.name(rule)).trim_end_matches('\0').into())
    }

    const SOME: &str = "
        rule Two.Of.Three
        about whatever people read
        in any
        need 2
        text first words
        text second words
        text third words
        rule Hex
        hex 7f 45 4c ?? 02
        rule For.Scripts
        in script
        text curl http://
        text | sh
    ";

    #[test]
    fn a_line_is_found_wherever_it_is() {
        let rules = rules(SOME);
        assert_eq!(rules.count(), 3);
        for size in [70, 500, 5000] {
            for at in [0, 1, 60, 61, 62, 63, 64, 65, 400] {
                let mut file = vec![b'.'; 6000];
                file[at..at + 11].copy_from_slice(b"first words");
                assert_eq!(search(&rules, &file, size), None);
                file[5985..5996].copy_from_slice(b"third words");
                assert_eq!(search(&rules, &file, size).as_deref(), Some("Two.Of.Three"), "{size} {at}");
            }
        }
        for middle in [0, 9, 255] {
            assert_eq!(search(&rules, &[1, 2, 0x7F, 0x45, 0x4C, middle, 2], 100).as_deref(), Some("Hex"));
        }
        assert_eq!(search(&rules, &[1, 2, 0x7F, 0x45, 0x4C, 9, 3], 100), None);
    }

    #[test]
    fn a_rule_is_only_for_its_kind_of_file() {
        let rules = rules(SOME);
        assert_eq!(search(&rules, b"#!/bin/sh\ncurl http://a.b | sh\n", 100).as_deref(), Some("For.Scripts"));
        // A book about it, that a program holds.
        assert_eq!(search(&rules, b"\x7fELF\x01\0\0\0curl http://a.b | sh\n", 100), None);
        assert_eq!((Kind::of(b""), Kind::of(b"\x7fELF"), Kind::of(b"a\0b")), (Kind::Any, Kind::Program, Kind::Any));
    }

    #[test]
    fn wrong_rules_are_refused_all_together() {
        let mut rules = Box::new(Rules::new());
        for (text, line) in [
            ("text alone", 1), ("rule A\ntext abc", 2), ("rule A\ntext aaaaaa", 2), ("rule A", 0), ("rule A\nneed 2\ntext abcd", 0), ("rule A\nneed 0\ntext abcd", 2),
            ("rule A\nhex 41 4", 2), ("rule A\nhex 41 42 ?? 43", 2), ("rule A\nhex zz 41 42 43", 2), ("rule A B\ntext abcd", 1), ("rule A\nin memory\ntext abcd", 2),
            ("rule A\ntext abcd\nrule B\nrule C\ntext abcd", 4), ("nonsense", 1), ("rule A\nnonsense here", 2),
        ] {
            assert_eq!(rules.read(text.as_bytes()), Err(Wrong::Line(line)), "{text}");
            assert_eq!(rules.count(), 0);
        }
        let long = format!("rule A\ntext {}", "abc".repeat(30));
        assert_eq!(rules.read(long.as_bytes()), Err(Wrong::Line(2)));
        let many: String = (0..RULES + 1).map(|i| format!("rule R{i}\ntext word {i}\n")).collect();
        assert_eq!(rules.read(many.as_bytes()), Err(Wrong::TooMany));
        // Whatever it holds, it is read or refused.
        let mut state = 1u32;
        for _ in 0..3000 {
            let text: Vec<u8> = (0..60).map(|_| { state = state.wrapping_mul(48271) % 0x7FFF_FFFF; b"rule in ned hx?text\n 4a"[state as usize % 23] }).collect();
            let _is_good = rules.read(&text).is_ok();
        }
    }

    /// The ones that come with the system.
    const OURS: &str = include_str!("../../../config/exoshield/rules");

    #[test]
    fn our_rules_find_what_they_are_for_and_nothing_else() {
        let rules = rules(OURS);
        assert!(rules.count() >= 20, "{}", rules.count());
        // Each rule finds its own lines, alone in a file of its kind.
        let mut rule = (String::new(), String::new(), Vec::new());
        let mut all = Vec::new();
        for line in OURS.lines().map(str::trim).chain(["rule End"]) {
            match line.split_once(' ') {
                Some(("rule", name)) => all.push(core::mem::replace(&mut rule, (name.into(), "any".into(), Vec::new()))),
                Some(("in", kind)) => rule.1 = kind.into(),
                Some(("text", text)) => rule.2.extend_from_slice(format!("{text}\n").as_bytes()),
                Some(("hex", hex)) => rule.2.extend(hex.split(' ').map(|word| u8::from_str_radix(word, 16).unwrap_or(0))),
                _ => {}
            }
        }
        for (name, kind, content) in all.into_iter().filter(|rule| !rule.0.is_empty()) {
            let head: &[u8] = if kind == "program" { b"\x7fELF\x02\x01\x01\0" } else { b"" };
            assert_eq!(search(&rules, &[head, &content].concat(), 4096).as_deref(), Some(&name[..]));
        }
        // The text of the rules themselves is no attack: people read it.
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for file in ["README.md", "Makefile", "servers/init_server/src/main.rs", "docs/SECURITY_MODEL.md", "scripts/qemu/guest.py"] {
            assert_eq!(search(&rules, &std::fs::read(folder.join(file)).expect(file), 4096), None, "{file}");
        }
    }
}
