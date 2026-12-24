//! Cuts a text into words and operators.

use crate::Error;

/// A part of a word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    /// Text; `quoted`: a `*` in it is only a star.
    Text { text: String, quoted: bool },
    /// Value of a variable; not `quoted`, its spaces separate words.
    Variable { name: String, quoted: bool },
}

pub type Word = Vec<Piece>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    Word(Word),
    /// `;`, `&`, `&&`, `|`, `||`, end of line, or a redirection such as `2>`.
    Operator(&'static str),
}

/// Longest first.
const OPERATORS: [&str; 15] = ["2>&1", "2>>", "<<", "&&", "||", ">>", "2>", "1>", ";;", ";", "&", "|", "<", ">", "\n"];

struct Lexer<'a> {
    rest: &'a str,
    word: Option<Word>,
    tokens: Vec<Token>,
}

pub fn tokens(text: &str) -> Result<Vec<Token>, Error> {
    let mut lexer = Lexer { rest: text, word: None, tokens: Vec::new() };
    lexer.run()?;
    Ok(lexer.tokens)
}

impl Lexer<'_> {
    fn run(&mut self) -> Result<(), Error> {
        while let Some(c) = self.rest.chars().next() {
            let in_word = self.word.is_some();
            // `a2>b` writes `a2` in `b`: the number only counts at the start of a word.
            let operator = OPERATORS.iter().find(|op| self.rest.starts_with(**op) && !(in_word && op.starts_with(['1', '2'])));
            if let Some(&operator) = operator {
                self.end_word();
                self.rest = &self.rest[operator.len()..];
                match operator {
                    "<<" => return Err(Error::Unsupported("'<<'")),
                    ";;" => return Err(Error::Unsupported("'case'")),
                    _ => self.tokens.push(Token::Operator(operator)),
                }
                continue;
            }
            match c {
                '#' if !in_word => {
                    let end = self.rest.find('\n').unwrap_or(self.rest.len());
                    self.rest = &self.rest[end..];
                    continue;
                }
                '(' | ')' => return Err(Error::Unsupported("'( )'")),
                '`' => return Err(Error::Unsupported("'`'")),
                _ => self.rest = &self.rest[c.len_utf8()..],
            }
            match c {
                '\'' => {
                    let end = self.rest.find('\'').ok_or(Error::Unfinished)?;
                    let text = self.rest[..end].to_string();
                    self.rest = &self.rest[end + 1..];
                    self.push(&text, true);
                }
                '"' => self.double_quotes()?,
                '\\' => match self.rest.chars().next() {
                    // The line goes on in the next one.
                    Some('\n') => self.rest = &self.rest[1..],
                    Some(next) => {
                        self.rest = &self.rest[next.len_utf8()..];
                        self.push(next.encode_utf8(&mut [0; 4]), true);
                    }
                    None => return Err(Error::Unfinished),
                },
                '$' => self.variable(false)?,
                c if c.is_whitespace() => self.end_word(),
                c => self.push(c.encode_utf8(&mut [0; 4]), false),
            }
        }
        self.end_word();
        Ok(())
    }

    fn double_quotes(&mut self) -> Result<(), Error> {
        // `""` is a word, although it is empty.
        self.push("", true);
        loop {
            let c = self.rest.chars().next().ok_or(Error::Unfinished)?;
            self.rest = &self.rest[c.len_utf8()..];
            match c {
                '"' => return Ok(()),
                '$' => self.variable(true)?,
                '`' => return Err(Error::Unsupported("'`'")),
                '\\' => {
                    let next = self.rest.chars().next().ok_or(Error::Unfinished)?;
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        self.rest = &self.rest[1..];
                        self.push(next.encode_utf8(&mut [0; 4]), true);
                    } else {
                        self.push("\\", true);
                    }
                }
                c => self.push(c.encode_utf8(&mut [0; 4]), true),
            }
        }
    }

    /// After a `$`.
    fn variable(&mut self, quoted: bool) -> Result<(), Error> {
        let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let name = match self.rest.chars().next() {
            Some('(') => return Err(Error::Unsupported("'$( )'")),
            Some('{') => {
                let end = self.rest.find('}').ok_or(Error::Unfinished)?;
                let name = &self.rest[1..end];
                if name.is_empty() || !(name.chars().all(is_name) || matches!(name, "?" | "#" | "@" | "*" | "$" | "!")) {
                    return Err(Error::Unsupported("this form of '${ }'"));
                }
                self.rest = &self.rest[end + 1..];
                name.to_string()
            }
            Some(c) if "?#@*$!0123456789".contains(c) => {
                self.rest = &self.rest[1..];
                c.to_string()
            }
            Some(c) if is_name(c) => {
                let end = self.rest.find(|c| !is_name(c)).unwrap_or(self.rest.len());
                let name = self.rest[..end].to_string();
                self.rest = &self.rest[end..];
                name
            }
            // A lone `$` is only a character.
            _ => {
                self.push("$", quoted);
                return Ok(());
            }
        };
        self.word.get_or_insert_default().push(Piece::Variable { name, quoted });
        Ok(())
    }

    fn push(&mut self, more: &str, is_quoted: bool) {
        let word = self.word.get_or_insert_default();
        match word.last_mut() {
            Some(Piece::Text { text, quoted }) if *quoted == is_quoted => text.push_str(more),
            _ => word.push(Piece::Text { text: more.to_string(), quoted: is_quoted }),
        }
    }

    fn end_word(&mut self) {
        self.tokens.extend(self.word.take().map(Token::Word));
    }
}
