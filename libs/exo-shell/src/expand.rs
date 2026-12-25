//! Replaces variables and patterns: what the command really gets.

use crate::lexer::{Piece, Word};

/// What the words depend on.
pub trait World {
    /// Value of a variable, `None` if it has none. `@` and `*`: all the arguments.
    fn variable(&self, name: &str) -> Option<String>;
    /// Names in a directory, `None` if it cannot be read.
    fn names(&self, directory: &str) -> Option<Vec<String>>;
    /// Whether this path is a directory, `None` if there is nothing there. The directory itself may
    /// be closed to this user.
    fn is_directory(&self, path: &str) -> Option<bool>;
}

/// The value of a word that stays in one piece: a file name after `>`, or a value after `=`.
pub fn one(word: &Word, world: &impl World) -> String {
    word.iter()
        .map(|piece| match piece {
            Piece::Text { text, .. } => text.clone(),
            Piece::Variable { name, .. } => world.variable(name).unwrap_or_default(),
        })
        .collect()
}

/// All the arguments that these words give.
pub fn many(words: &[Word], world: &impl World) -> Vec<String> {
    words.iter().flat_map(|word| fields(word, world)).flat_map(|field| field.files(world)).collect()
}

/// A word being built. In `pattern`, the characters that only stand for themselves have a `\`.
#[derive(Default)]
struct Field {
    text: String,
    pattern: String,
    is_pattern: bool,
    /// Exists even if it is empty.
    quoted: bool,
}

impl Field {
    fn push(&mut self, text: &str, quoted: bool) {
        self.quoted |= quoted;
        self.text.push_str(text);
        for c in text.chars() {
            if quoted || c == '\\' {
                self.pattern.push('\\');
            } else if matches!(c, '*' | '?' | '[') {
                self.is_pattern = true;
            }
            self.pattern.push(c);
        }
    }

    /// The files that the pattern matches, or the word itself if there are none.
    fn files(self, world: &impl World) -> Vec<String> {
        if !self.is_pattern {
            return vec![self.text];
        }
        let found = matching_files(&self.pattern, world);
        if found.is_empty() { vec![self.text] } else { found }
    }
}

fn fields(word: &Word, world: &impl World) -> Vec<Field> {
    let mut done = Vec::new();
    let mut now = Field::default();
    for piece in word {
        match piece {
            Piece::Text { text, quoted } => now.push(text, *quoted),
            Piece::Variable { name, quoted: true } => now.push(&world.variable(name).unwrap_or_default(), true),
            Piece::Variable { name, quoted: false } => {
                // The spaces of the value separate words.
                let value = world.variable(name).unwrap_or_default();
                let mut parts = value.split_whitespace();
                if value.starts_with(char::is_whitespace) && !now.text.is_empty() {
                    done.push(std::mem::take(&mut now));
                }
                if let Some(first) = parts.next() {
                    now.push(first, false);
                }
                for part in parts {
                    done.push(std::mem::take(&mut now));
                    now.push(part, false);
                }
                if value.ends_with(char::is_whitespace) && !now.text.is_empty() {
                    done.push(std::mem::take(&mut now));
                }
            }
        }
    }
    if !now.text.is_empty() || now.quoted {
        done.push(now);
    }
    done
}

fn matching_files(pattern: &str, world: &impl World) -> Vec<String> {
    let absolute = pattern.starts_with('/');
    let mut found = vec![if absolute { "/".to_string() } else { String::new() }];
    let mut is_plain = false;
    for part in pattern.split('/').filter(|part| !part.is_empty()) {
        let mut next = Vec::new();
        is_plain = !part.contains(['*', '?', '[', '\\']);
        for directory in &found {
            let separator = if directory.is_empty() || directory.ends_with('/') { "" } else { "/" };
            if is_plain {
                // A name that is known needs no list, that this user may not be allowed to read.
                next.push(format!("{directory}{separator}{part}"));
                continue;
            }
            let mut names = world.names(if directory.is_empty() { "." } else { directory }).unwrap_or_default();
            // Hidden files have to be asked for.
            names.retain(|name| matches(part, name) && (part.starts_with('.') || !name.starts_with('.')));
            names.sort();
            next.extend(names.iter().map(|name| format!("{directory}{separator}{name}")));
        }
        found = next;
    }
    // Only folders have something after them.
    let has_end = pattern.ends_with('/');
    found.retain(|path| match (has_end, is_plain) {
        (true, _) => path != "/" && world.is_directory(path) == Some(true),
        (false, true) => world.is_directory(path).is_some(),
        // Found in a list: a link to nothing is there too.
        (false, false) => path != "/",
    });
    if has_end {
        found.iter_mut().for_each(|path| path.push('/'));
    }
    found
}

/// True if a name matches a pattern with `*`, `?`, `[…]` and `\`.
pub fn matches(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n) = (0, 0);
    // Where to start again: after the last `*`, one character further.
    let mut star = None;
    while n < name.len() {
        match one_character(&pattern[p..], name[n]) {
            _ if pattern.get(p) == Some(&'*') => {
                star = Some((p + 1, n));
                p += 1;
            }
            Some(length) => (p, n) = (p + length, n + 1),
            None => match star {
                Some((after, from)) => {
                    star = Some((after, from + 1));
                    (p, n) = (after, from + 1);
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// Length of the start of the pattern that matches this character.
fn one_character(pattern: &[char], c: char) -> Option<usize> {
    match *pattern.first()? {
        '?' => Some(1),
        '\\' => (pattern.get(1) == Some(&c)).then_some(2),
        '[' => {
            // A `]` just after the start is an ordinary character.
            let Some(end) = pattern.iter().skip(2).position(|&p| p == ']').map(|i| i + 2) else {
                return (c == '[').then_some(1);
            };
            let (negated, set) = match pattern[1] {
                '!' | '^' => (true, &pattern[2..end]),
                _ => (false, &pattern[1..end]),
            };
            let mut inside = false;
            let mut i = 0;
            while i < set.len() {
                if set.get(i + 1) == Some(&'-') && i + 2 < set.len() {
                    inside |= (set[i]..=set[i + 2]).contains(&c);
                    i += 3;
                } else {
                    inside |= set[i] == c;
                    i += 1;
                }
            }
            (inside != negated).then_some(end + 1)
        }
        other => (other == c).then_some(1),
    }
}
