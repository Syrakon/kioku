//! Lexer of the schema and query language. Hand-written, like every other
//! parser in the crate, and run once per `Schema::parse` or `prepare`: no
//! token ever reaches the execution path.

use alloc::string::String;
use alloc::vec::Vec;

use super::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tok {
    Ident(String),
    /// Integer literal with its sign already applied.
    Int(i128),
    Str(String),
    Bytes(Vec<u8>),
    /// `$n`, 1-based in the text and 0-based here.
    Param(usize),
    LParen,
    RParen,
    LBrace,
    RBrace,
    Comma,
    Dot,
    DotDot,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// A token and the byte offset where it starts, for error messages.
#[derive(Debug, Clone)]
pub(crate) struct Spanned {
    pub tok: Tok,
    pub pos: usize,
}

pub(crate) fn lex(src: &str) -> Result<Vec<Spanned>, Error> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let pos = i;
        match c {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'(' | b')' | b'{' | b'}' | b',' | b'=' => {
                let tok = match c {
                    b'(' => Tok::LParen,
                    b')' => Tok::RParen,
                    b'{' => Tok::LBrace,
                    b'}' => Tok::RBrace,
                    b',' => Tok::Comma,
                    _ => Tok::Eq,
                };
                out.push(Spanned { tok, pos });
                i += 1;
            }
            b'.' => {
                if b.get(i + 1) == Some(&b'.') {
                    out.push(Spanned { tok: Tok::DotDot, pos });
                    i += 2;
                } else {
                    out.push(Spanned { tok: Tok::Dot, pos });
                    i += 1;
                }
            }
            b'!' if b.get(i + 1) == Some(&b'=') => {
                out.push(Spanned { tok: Tok::Ne, pos });
                i += 2;
            }
            b'<' | b'>' => {
                let eq = b.get(i + 1) == Some(&b'=');
                let tok = match (c, eq) {
                    (b'<', false) => Tok::Lt,
                    (b'<', true) => Tok::Le,
                    (_, false) => Tok::Gt,
                    (_, true) => Tok::Ge,
                };
                out.push(Spanned { tok, pos });
                i += 1 + eq as usize;
            }
            b'$' => {
                i += 1;
                let start = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                let n: usize = src[start..i]
                    .parse()
                    .map_err(|_| Error::syntax(pos, "expected a parameter number after `$`"))?;
                if n == 0 {
                    return Err(Error::syntax(pos, "parameters start at $1"));
                }
                out.push(Spanned { tok: Tok::Param(n - 1), pos });
            }
            b'"' => {
                let (s, next) = string(src, i + 1, pos)?;
                out.push(Spanned { tok: Tok::Str(s), pos });
                i = next;
            }
            b'x' if b.get(i + 1) == Some(&b'"') => {
                let (s, next) = string(src, i + 2, pos)?;
                out.push(Spanned { tok: Tok::Bytes(hex(&s, pos)?), pos });
                i = next;
            }
            b'-' | b'0'..=b'9' => {
                let neg = c == b'-';
                if neg {
                    i += 1;
                }
                let start = i;
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                    i += 1;
                }
                let digits: String = src[start..i].chars().filter(|&c| c != '_').collect();
                let v: i128 = digits
                    .parse()
                    .map_err(|_| Error::syntax(pos, "malformed integer literal"))?;
                out.push(Spanned { tok: Tok::Int(if neg { -v } else { v }), pos });
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push(Spanned { tok: Tok::Ident(String::from(&src[pos..i])), pos });
            }
            _ => return Err(Error::syntax(pos, "unexpected character")),
        }
    }
    Ok(out)
}

/// Reads a string body starting after the opening quote. Returns the
/// unescaped text and the offset just past the closing quote.
fn string(src: &str, mut i: usize, pos: usize) -> Result<(String, usize), Error> {
    let b = src.as_bytes();
    let mut out = String::new();
    loop {
        let Some(&c) = b.get(i) else {
            return Err(Error::syntax(pos, "unterminated string"));
        };
        match c {
            b'"' => return Ok((out, i + 1)),
            b'\\' => {
                let esc = *b.get(i + 1).ok_or_else(|| Error::syntax(pos, "unterminated string"))?;
                out.push(match esc {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'n' => '\n',
                    b't' => '\t',
                    b'0' => '\0',
                    _ => return Err(Error::syntax(i, "unknown escape")),
                });
                i += 2;
            }
            _ => {
                // Copy one whole UTF-8 character; `src` is a `&str`, so the
                // boundaries are valid.
                let ch = src[i..].chars().next().ok_or_else(|| Error::syntax(pos, "unterminated string"))?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
}

fn hex(s: &str, pos: usize) -> Result<Vec<u8>, Error> {
    let digits: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    if !digits.len().is_multiple_of(2) {
        return Err(Error::syntax(pos, "odd number of hex digits"));
    }
    let nib = |c: u8| -> Result<u8, Error> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err(Error::syntax(pos, "invalid hex digit")),
        }
    };
    digits.chunks(2).map(|p| Ok((nib(p[0])? << 4) | nib(p[1])?)).collect()
}

/// Token cursor shared by the schema and the statement parsers.
pub(crate) struct Parser {
    toks: Vec<Spanned>,
    i: usize,
    /// Offset reported for errors at the end of the input.
    end: usize,
}

impl Parser {
    pub fn new(src: &str) -> Result<Self, Error> {
        Ok(Self { toks: lex(src)?, i: 0, end: src.len() })
    }

    pub fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.i).map(|s| &s.tok)
    }

    pub fn pos(&self) -> usize {
        self.toks.get(self.i).map_or(self.end, |s| s.pos)
    }

    pub fn done(&self) -> bool {
        self.i >= self.toks.len()
    }

    pub fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.i).map(|s| s.tok.clone());
        self.i += t.is_some() as usize;
        t
    }

    pub fn err(&self, msg: &str) -> Error {
        Error::syntax(self.pos(), msg)
    }

    pub fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == Some(t) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    pub fn need(&mut self, t: &Tok, msg: &str) -> Result<(), Error> {
        if self.eat(t) { Ok(()) } else { Err(self.err(msg)) }
    }

    /// Consumes `kw` if it is the next token.
    pub fn keyword(&mut self, kw: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Ident(s)) if s == kw) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    pub fn is_keyword(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(s)) if s == kw)
    }

    pub fn expect_keyword(&mut self, kw: &str, msg: &str) -> Result<(), Error> {
        if self.keyword(kw) { Ok(()) } else { Err(self.err(msg)) }
    }

    pub fn ident(&mut self, msg: &str) -> Result<String, Error> {
        match self.peek() {
            Some(Tok::Ident(_)) => match self.next() {
                Some(Tok::Ident(s)) => Ok(s),
                _ => Err(self.err(msg)),
            },
            _ => Err(self.err(msg)),
        }
    }

    pub fn int(&mut self, msg: &str) -> Result<i128, Error> {
        match self.peek() {
            Some(&Tok::Int(v)) => {
                self.i += 1;
                Ok(v)
            }
            _ => Err(self.err(msg)),
        }
    }
}
