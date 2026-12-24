//! Builds what has to be run from the words and the operators.

use std::iter::Peekable;
use std::vec::IntoIter;

use crate::lexer::{tokens, Piece, Token, Word};
use crate::Error;

/// Blocks inside each other. A script cannot exhaust the stack.
const MAX_DEPTH: u32 = 64;

/// When a step runs, after the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Always,
    /// `&&`
    IfOk,
    /// `||`
    IfFailed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub link: Link,
    /// One command, or several that give their output to the next one.
    pub pipeline: Vec<Node>,
    /// `&`
    pub background: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Command(Command),
    Block(Vec<Step>),
    /// Conditions and what they lead to, then the `else`.
    If(Vec<(Vec<Step>, Vec<Step>)>, Vec<Step>),
    While { condition: Vec<Step>, until: bool, body: Vec<Step> },
    For { name: String, values: Vec<Word>, body: Vec<Step> },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    /// `NAME=value` before the command, or alone.
    pub assignments: Vec<(String, Word)>,
    pub words: Vec<Word>,
    pub redirections: Vec<Redirection>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redirection {
    pub descriptor: u32,
    pub target: Target,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Read(Word),
    Write(Word),
    Append(Word),
    /// The same place as another descriptor.
    Same(u32),
}

pub fn parse(text: &str) -> Result<Vec<Step>, Error> {
    let mut parser = Parser { tokens: tokens(text)?.into_iter().peekable(), depth: 0 };
    let steps = parser.steps(&[])?;
    match parser.tokens.next() {
        None => Ok(steps),
        Some(token) => Err(unexpected(&token)),
    }
}

struct Parser {
    tokens: Peekable<IntoIter<Token>>,
    depth: u32,
}

/// The word, if it is a single text without quotes: only then can it be a keyword.
fn plain(word: &Word) -> Option<&str> {
    match &word[..] {
        [Piece::Text { text, quoted: false }] => Some(text),
        _ => None,
    }
}

fn unexpected(token: &Token) -> Error {
    Error::Unexpected(match token {
        Token::Operator("\n") => "end of line".into(),
        Token::Operator(operator) => (*operator).into(),
        Token::Word(word) => plain(word).unwrap_or("a word").into(),
    })
}

fn is_name(text: &str) -> bool {
    !text.is_empty() && !text.starts_with(|c: char| c.is_ascii_digit()) && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

const KEYWORDS: [&str; 13] = ["if", "then", "elif", "else", "fi", "while", "until", "for", "do", "done", "{", "}", "!"];

impl Parser {
    fn keyword(&mut self) -> Option<&'static str> {
        match self.tokens.peek() {
            Some(Token::Word(word)) => plain(word).and_then(|text| KEYWORDS.into_iter().find(|k| *k == text)),
            _ => None,
        }
    }

    fn expect(&mut self, wanted: &str) -> Result<(), Error> {
        self.skip_lines();
        if self.keyword() == Some(wanted) {
            self.tokens.next();
            return Ok(());
        }
        Err(self.tokens.peek().map_or(Error::Unfinished, unexpected))
    }

    fn operator(&mut self) -> Option<&'static str> {
        match self.tokens.peek() {
            Some(Token::Operator(operator)) => Some(operator),
            _ => None,
        }
    }

    fn skip_lines(&mut self) {
        while self.operator() == Some("\n") {
            self.tokens.next();
        }
    }

    /// Steps up to one of the keywords `ends`, which stays, or to the end.
    fn steps(&mut self, ends: &[&str]) -> Result<Vec<Step>, Error> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let mut steps = Vec::new();
        let mut link = Link::Always;
        loop {
            self.skip_lines();
            let at_end = self.keyword().is_some_and(|k| ends.contains(&k));
            if at_end || self.tokens.peek().is_none() {
                if link != Link::Always {
                    return Err(self.tokens.peek().map_or(Error::Unfinished, unexpected));
                }
                break;
            }
            let pipeline = self.pipeline()?;
            steps.push(Step { link, pipeline, background: false });
            link = match self.operator() {
                Some("&&") => Link::IfOk,
                Some("||") => Link::IfFailed,
                Some("&") => {
                    steps.last_mut().expect("just pushed").background = true;
                    Link::Always
                }
                Some(";" | "\n") => Link::Always,
                None if self.tokens.peek().is_none() => continue,
                _ => return Err(self.tokens.peek().map_or(Error::Unfinished, unexpected)),
            };
            self.tokens.next();
        }
        self.depth -= 1;
        Ok(steps)
    }

    /// Steps that cannot be empty, then the keyword after them.
    fn block(&mut self, ends: &[&str]) -> Result<Vec<Step>, Error> {
        let steps = self.steps(ends)?;
        match self.tokens.peek() {
            None => Err(Error::Unfinished),
            Some(token) if steps.is_empty() => Err(unexpected(token)),
            _ => Ok(steps),
        }
    }

    fn pipeline(&mut self) -> Result<Vec<Node>, Error> {
        let mut nodes = vec![self.node()?];
        while self.operator() == Some("|") {
            self.tokens.next();
            self.skip_lines();
            nodes.push(self.node()?);
        }
        Ok(nodes)
    }

    fn node(&mut self) -> Result<Node, Error> {
        let Some(keyword) = self.keyword() else { return self.command().map(Node::Command) };
        self.tokens.next();
        let node = match keyword {
            "{" => {
                let steps = self.block(&["}"])?;
                self.expect("}")?;
                Node::Block(steps)
            }
            "if" => {
                let mut branches = Vec::new();
                let mut otherwise = Vec::new();
                loop {
                    let condition = self.block(&["then"])?;
                    self.expect("then")?;
                    branches.push((condition, self.block(&["elif", "else", "fi"])?));
                    match self.keyword() {
                        Some("elif") => drop(self.tokens.next()),
                        Some("else") => {
                            self.tokens.next();
                            otherwise = self.block(&["fi"])?;
                            break;
                        }
                        _ => break,
                    }
                }
                self.expect("fi")?;
                Node::If(branches, otherwise)
            }
            "while" | "until" => {
                let condition = self.block(&["do"])?;
                self.expect("do")?;
                let body = self.block(&["done"])?;
                self.expect("done")?;
                Node::While { condition, until: keyword == "until", body }
            }
            "for" => self.for_loop()?,
            "!" => return Err(Error::Unsupported("'!'")),
            other => return Err(Error::Unexpected(other.into())),
        };
        Ok(node)
    }

    fn for_loop(&mut self) -> Result<Node, Error> {
        let name = match self.tokens.next().ok_or(Error::Unfinished)? {
            Token::Word(word) if plain(&word).is_some_and(is_name) => plain(&word).unwrap_or_default().to_string(),
            token => return Err(unexpected(&token)),
        };
        match self.tokens.next().ok_or(Error::Unfinished)? {
            Token::Word(word) if plain(&word) == Some("in") => {}
            token => return Err(unexpected(&token)),
        }
        let mut values = Vec::new();
        loop {
            match self.tokens.next().ok_or(Error::Unfinished)? {
                Token::Word(word) => values.push(word),
                Token::Operator(";" | "\n") => break,
                token => return Err(unexpected(&token)),
            }
        }
        self.expect("do")?;
        let body = self.block(&["done"])?;
        self.expect("done")?;
        Ok(Node::For { name, values, body })
    }

    fn command(&mut self) -> Result<Command, Error> {
        let mut command = Command::default();
        loop {
            match self.tokens.peek() {
                Some(Token::Word(_)) => {
                    let Some(Token::Word(word)) = self.tokens.next() else { break };
                    match assignment(&word).filter(|_| command.words.is_empty()) {
                        Some(assignment) => command.assignments.push(assignment),
                        None => command.words.push(word),
                    }
                }
                Some(Token::Operator("2>&1")) => {
                    self.tokens.next();
                    command.redirections.push(Redirection { descriptor: 2, target: Target::Same(1) });
                }
                Some(Token::Operator(operator @ ("<" | ">" | "1>" | ">>" | "2>" | "2>>"))) => {
                    let operator = *operator;
                    self.tokens.next();
                    let file = match self.tokens.next().ok_or(Error::Unfinished)? {
                        Token::Word(word) => word,
                        token => return Err(unexpected(&token)),
                    };
                    let (descriptor, target) = match operator {
                        "<" => (0, Target::Read(file)),
                        ">>" => (1, Target::Append(file)),
                        "2>" => (2, Target::Write(file)),
                        "2>>" => (2, Target::Append(file)),
                        _ => (1, Target::Write(file)),
                    };
                    command.redirections.push(Redirection { descriptor, target });
                }
                _ => break,
            }
        }
        if command == Command::default() {
            return Err(self.tokens.peek().map_or(Error::Unfinished, unexpected));
        }
        Ok(command)
    }
}

/// `NAME=value`, if the word starts like that without quotes.
fn assignment(word: &Word) -> Option<(String, Word)> {
    let Some(Piece::Text { text, quoted: false }) = word.first() else { return None };
    let (name, value) = text.split_once('=').filter(|(name, _)| is_name(name))?;
    let mut rest = word[1..].to_vec();
    if !value.is_empty() {
        rest.insert(0, Piece::Text { text: value.to_string(), quoted: false });
    }
    Some((name.to_string(), rest))
}
