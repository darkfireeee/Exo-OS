//! The language of the shell: a part of the POSIX one, with the same meaning.
//!
//! Known: quotes, `\`, `#`, `$NAME`, `${NAME}`, `$?`, `$1`, `$#`, `$@`, `*`, `?`, `[a-z]`, `|`, `&&`, `||`, `;`,
//! `&`, `<`, `>`, `>>`, `2>`, `2>&1`, `NAME=value`, `if`, `while`, `until`, `for`, `{ }`.
//! Not known, and refused rather than misunderstood: `$(…)`, `` `…` ``, `<<`, functions, `case`, `( )`.

pub mod expand;
mod lexer;
mod parser;

pub use lexer::{Piece, Word};
pub use parser::{parse, Command, Link, Node, Redirection, Step, Target};

/// Why a line cannot be run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A quote, an `if` or a loop goes on in the next line.
    Unfinished,
    Unexpected(String),
    /// Known by other shells, not by this one.
    Unsupported(&'static str),
    TooDeep,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unfinished => write!(f, "syntax error: unexpected end"),
            Self::Unexpected(what) => write!(f, "syntax error near '{what}'"),
            Self::Unsupported(what) => write!(f, "{what} is not supported"),
            Self::TooDeep => write!(f, "too many nested blocks"),
        }
    }
}
