//! `ojime`: a typed schema and a small query language over the key-value core.
//!
//! The design rule is that **the cost of a statement is visible in its text**.
//! Every statement compiles, once, to exactly one of the core primitives —
//! `get`, `scan`, an index scan followed by one `get` per row, `put` or
//! `delete_range` — and anything that would have to read rows outside a key
//! range does not compile unless it is written out: `filter` for a residual
//! predicate inside the range, `all` for the whole table. There is no
//! planner choosing behind the caller's back.
//!
//! - Parsing happens in [`Schema::parse`] and [`Schema::prepare`]. Running a
//!   [`Statement`] never touches the parser.
//! - Rows are stored with no per-row overhead: no header, no column count,
//!   no version byte. The key is an order-preserving encoding of the key
//!   columns, so a prefix of the key is a range of the tree; the value is
//!   the other columns back to back, integers as varints.
//! - [`Schema::attach`] checks the schema against the database, once per
//!   open, before any statement runs. Each table and index claims its
//!   namespace in the core catalog with a record that describes it; a schema
//!   that differs from the stored one fails with [`Error::Schema`]. Rows carry
//!   nothing extra.
//! - The core refuses raw `put`, `delete` and `delete_range` on a claimed
//!   namespace ([`crate::Error::NamespaceOwned`]), even in a process that
//!   never attached, so a table and its indexes only change together.
//! - Secondary indexes declared in the schema are maintained by `ojime` itself
//!   in their own namespace, inside the same write transaction. A table with
//!   indexes cannot be pruned with a range `delete`, for the same reason the
//!   core refuses `delete_range` on an indexed namespace: the index entries
//!   of the deleted rows would be left behind.
//!
//! ```text
//! table req ns 1 key (ts u64, shard u16) {
//!     status u8
//!     lat    u32
//!     path   str
//!     index by_path ns 2 (path, ts)
//! }
//!
//! from req where ts in $1..$2 limit 100        -- scan of ns 1
//! from req where ts >= $1 filter status = 2    -- scan, predicate on each row
//! from req.by_path where path = "/login"       -- scan of ns 2, get per row
//! insert req ($1, $2, $3, $4, $5)              -- put, plus index upkeep
//! delete req where ts < $1                     -- delete_range (no indexes)
//! ```

mod exec;
mod lex;
mod query;
mod schema;

#[cfg(test)]
mod tests;

use alloc::borrow::Cow;
use alloc::string::String;
use core::fmt;

pub use exec::{Affected, Row, Rows, TxRef};
pub use query::Statement;
pub use schema::{Column, Index, Schema, Table, Type};

/// A column value, as passed in parameters and returned by [`Row::get`].
///
/// Integer parameters are accepted as either `Uint` or `Int` as long as the
/// number fits the column type; rows always return `Uint` for unsigned
/// columns and `Int` for `i64`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value<'a> {
    Uint(u64),
    Int(i64),
    Bool(bool),
    Str(Cow<'a, str>),
    Bytes(Cow<'a, [u8]>),
}

impl Value<'_> {
    pub fn into_owned(self) -> Value<'static> {
        match self {
            Value::Uint(v) => Value::Uint(v),
            Value::Int(v) => Value::Int(v),
            Value::Bool(v) => Value::Bool(v),
            Value::Str(s) => Value::Str(Cow::Owned(s.into_owned())),
            Value::Bytes(b) => Value::Bytes(Cow::Owned(b.into_owned())),
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Value::Uint(v) => Some(v),
            Value::Int(v) => u64::try_from(v).ok(),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Value::Int(v) => Some(v),
            Value::Uint(v) => i64::try_from(v).ok(),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            Value::Str(s) => Some(s.as_bytes()),
            _ => None,
        }
    }
}

impl From<u64> for Value<'_> {
    fn from(v: u64) -> Self {
        Value::Uint(v)
    }
}
impl From<u32> for Value<'_> {
    fn from(v: u32) -> Self {
        Value::Uint(v as u64)
    }
}
impl From<u16> for Value<'_> {
    fn from(v: u16) -> Self {
        Value::Uint(v as u64)
    }
}
impl From<u8> for Value<'_> {
    fn from(v: u8) -> Self {
        Value::Uint(v as u64)
    }
}
impl From<i64> for Value<'_> {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}
impl From<bool> for Value<'_> {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}
impl<'a> From<&'a str> for Value<'a> {
    fn from(v: &'a str) -> Self {
        Value::Str(Cow::Borrowed(v))
    }
}
impl<'a> From<&'a [u8]> for Value<'a> {
    fn from(v: &'a [u8]) -> Self {
        Value::Bytes(Cow::Borrowed(v))
    }
}

/// Errors of the `ojime` layer. The core's own errors pass through as `Db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The text does not parse. `pos` is a byte offset into it.
    Syntax { pos: usize, msg: String },
    /// The text parses but is not valid against the schema: an unknown
    /// table or column, a type mismatch, or a `where` the key cannot serve.
    /// The message says what to write instead.
    Invalid(String),
    /// A parameter is missing, extra, or of the wrong type. `index` is
    /// 0-based (`$1` is 0).
    Param { index: usize, msg: String },
    /// Stored bytes do not decode with this schema: truncated, malformed,
    /// or an index entry whose row is missing.
    Decode(&'static str),
    /// The schema does not match the database: a table or index declared
    /// differently from how the database stores it, a namespace that holds
    /// rows `ojime` did not write, or a statement on a table that was never
    /// attached with [`Schema::attach`].
    Schema(String),
    Db(crate::Error),
}

impl Error {
    pub(crate) fn syntax(pos: usize, msg: &str) -> Self {
        Error::Syntax { pos, msg: String::from(msg) }
    }
}

impl From<crate::Error> for Error {
    fn from(e: crate::Error) -> Self {
        Error::Db(e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Syntax { pos, msg } => write!(f, "syntax error at byte {pos}: {msg}"),
            Error::Invalid(msg) => f.write_str(msg),
            Error::Param { index, msg } => write!(f, "parameter ${}: {msg}", index + 1),
            Error::Decode(msg) => write!(f, "stored row does not match the schema: {msg}"),
            Error::Schema(msg) => f.write_str(msg),
            Error::Db(e) => write!(f, "database error: {e:?}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = core::result::Result<T, Error>;
