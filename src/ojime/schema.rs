//! Schema declaration and the byte encoding of rows.
//!
//! ```text
//! table <name> ns <1..127> key (<col> <type>, ...) {
//!     <col> <type>
//!     index <name> ns <1..127> (<col>, ...)
//! }
//! ```
//!
//! **Key encoding**, order-preserving so that byte order is value order:
//! `u8`/`bool` one byte, `u16`/`u32`/`u64` big-endian at fixed width, `i64`
//! big-endian with the sign bit flipped, `str`/`bytes` with every `0x00`
//! escaped as `0x00 0xFF` and a `0x00 0x00` terminator — except in the last
//! key column, where they are stored raw because nothing follows them.
//!
//! **Value encoding**, compact: `u8`/`bool` one byte, `u16`/`u32`/`u64`
//! LEB128 varint, `i64` zigzag varint, `str`/`bytes` varint length followed
//! by the bytes. Columns are stored in declaration order with nothing
//! between them.
//!
//! **Index entries** live in the index namespace with an empty value. Their
//! key is the index columns, encoded as non-last key columns, followed by
//! the row's whole primary key, which is how a scan of the index finds the
//! row.

use alloc::borrow::Cow;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::lex::{Parser, Tok};
use super::query::{self, Statement};
use super::{Error, Result, Value};
use crate::index::{CATALOG_NS, OWNED_TAG};
use crate::varint;

/// Column type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
    U8,
    U16,
    U32,
    U64,
    I64,
    Bool,
    Str,
    Bytes,
}

impl Type {
    fn parse(s: &str) -> Option<Type> {
        Some(match s {
            "u8" => Type::U8,
            "u16" => Type::U16,
            "u32" => Type::U32,
            "u64" => Type::U64,
            "i64" => Type::I64,
            "bool" => Type::Bool,
            "str" => Type::Str,
            "bytes" => Type::Bytes,
            _ => return None,
        })
    }

    /// Tag stored in the catalog record. Fixed per type: changing one would
    /// make every database written so far refuse its own schema.
    fn tag(self) -> u8 {
        match self {
            Type::U8 => 1,
            Type::U16 => 2,
            Type::U32 => 3,
            Type::U64 => 4,
            Type::I64 => 5,
            Type::Bool => 6,
            Type::Str => 7,
            Type::Bytes => 8,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Type::U8 => "u8",
            Type::U16 => "u16",
            Type::U32 => "u32",
            Type::U64 => "u64",
            Type::I64 => "i64",
            Type::Bool => "bool",
            Type::Str => "str",
            Type::Bytes => "bytes",
        }
    }

    fn max_unsigned(self) -> Option<u64> {
        match self {
            Type::U8 => Some(u8::MAX as u64),
            Type::U16 => Some(u16::MAX as u64),
            Type::U32 => Some(u32::MAX as u64),
            Type::U64 => Some(u64::MAX),
            _ => None,
        }
    }

    /// Checks that `v` fits this type and returns it in the canonical form
    /// the encoder expects: `Uint` for unsigned columns, `Int` for `i64`.
    pub(crate) fn check<'a>(self, v: &Value<'a>) -> core::result::Result<Value<'a>, String> {
        let bad = || format!("expected a {} value, got {}", self.name(), describe(v));
        match self {
            Type::I64 => v.as_i64().map(Value::Int).ok_or_else(bad),
            Type::Bool => match v {
                Value::Bool(b) => Ok(Value::Bool(*b)),
                _ => Err(bad()),
            },
            Type::Str => match v {
                Value::Str(s) => Ok(Value::Str(s.clone())),
                _ => Err(bad()),
            },
            Type::Bytes => match v {
                Value::Bytes(b) => Ok(Value::Bytes(b.clone())),
                _ => Err(bad()),
            },
            _ => {
                let max = self.max_unsigned().unwrap_or(0);
                match v.as_u64() {
                    Some(n) if n <= max => Ok(Value::Uint(n)),
                    Some(n) => Err(format!("{n} does not fit in {}", self.name())),
                    None => Err(bad()),
                }
            }
        }
    }
}

fn describe(v: &Value<'_>) -> String {
    match v {
        Value::Uint(n) => format!("the integer {n}"),
        Value::Int(n) => format!("the integer {n}"),
        Value::Bool(_) => String::from("a bool"),
        Value::Str(_) => String::from("a string"),
        Value::Bytes(_) => String::from("bytes"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub name: String,
    pub ns: u8,
    /// Positions in [`Table::columns`].
    pub columns: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub name: String,
    pub ns: u8,
    /// Key columns first, in key order, then the value columns in
    /// declaration order. This is also the order `insert` takes.
    pub columns: Vec<Column>,
    /// How many of `columns` form the key.
    pub key_len: usize,
    pub indexes: Vec<Index>,
    /// For each column, where decoding it starts: the first column whose
    /// offset is not known in advance, and the byte offset of that column.
    /// Worked out once at parse time from the fixed-width columns in front,
    /// so a row only skips the variable-width columns before the one read.
    pub(crate) starts: Vec<(usize, usize)>,
    /// The catalog record that claims `ns` for this table: its name, its
    /// columns with their types, the key length and its indexes. See
    /// [`Schema::attach`].
    pub(crate) record: Vec<u8>,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    pub(crate) fn is_last_key(&self, i: usize) -> bool {
        i + 1 == self.key_len
    }

    pub(crate) fn index(&self, name: &str) -> Option<usize> {
        self.indexes.iter().position(|x| x.name == name)
    }

    /// Encodes a full row, already type-checked, as `(key, value)`.
    pub(crate) fn encode_row(&self, vals: &[Value<'_>]) -> (Vec<u8>, Vec<u8>) {
        let mut key = Vec::with_capacity(16);
        for (i, v) in vals[..self.key_len].iter().enumerate() {
            encode_key_part(&mut key, self.columns[i].ty, v, self.is_last_key(i));
        }
        let mut val = Vec::with_capacity(32);
        for (c, v) in self.columns[self.key_len..].iter().zip(&vals[self.key_len..]) {
            encode_value(&mut val, c.ty, v);
        }
        (key, val)
    }
}

/// Appends `v`, already checked against `ty`, as a key column. `last`
/// selects the raw encoding for strings and byte strings in the final key
/// column.
pub(crate) fn encode_key_part(out: &mut Vec<u8>, ty: Type, v: &Value<'_>, last: bool) {
    match (ty, v) {
        (Type::U8, Value::Uint(n)) => out.push(*n as u8),
        (Type::U16, Value::Uint(n)) => out.extend_from_slice(&(*n as u16).to_be_bytes()),
        (Type::U32, Value::Uint(n)) => out.extend_from_slice(&(*n as u32).to_be_bytes()),
        (_, Value::Uint(n)) => out.extend_from_slice(&n.to_be_bytes()),
        (_, Value::Int(n)) => out.extend_from_slice(&((*n as u64) ^ (1 << 63)).to_be_bytes()),
        (_, Value::Bool(b)) => out.push(*b as u8),
        (_, Value::Str(s)) => encode_key_bytes(out, s.as_bytes(), last),
        (_, Value::Bytes(b)) => encode_key_bytes(out, b, last),
    }
}

fn encode_key_bytes(out: &mut Vec<u8>, b: &[u8], last: bool) {
    if last {
        out.extend_from_slice(b);
        return;
    }
    for &c in b {
        out.push(c);
        if c == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
}

/// Appends `v` as a value column of type `ty`.
pub(crate) fn encode_value(out: &mut Vec<u8>, ty: Type, v: &Value<'_>) {
    let mut buf = [0u8; 10];
    match (ty, v) {
        (Type::U8, Value::Uint(n)) => out.push(*n as u8),
        (_, Value::Bool(b)) => out.push(*b as u8),
        (_, Value::Uint(n)) => {
            let len = varint::write(&mut buf, *n);
            out.extend_from_slice(&buf[..len]);
        }
        (_, Value::Int(n)) => {
            let z = ((*n << 1) ^ (*n >> 63)) as u64;
            let len = varint::write(&mut buf, z);
            out.extend_from_slice(&buf[..len]);
        }
        (_, Value::Str(s)) => encode_len_prefixed(out, s.as_bytes()),
        (_, Value::Bytes(b)) => encode_len_prefixed(out, b),
    }
}

fn encode_len_prefixed(out: &mut Vec<u8>, b: &[u8]) {
    let mut buf = [0u8; 10];
    let len = varint::write(&mut buf, b.len() as u64);
    out.extend_from_slice(&buf[..len]);
    out.extend_from_slice(b);
}

/// Length in bytes of the key column of type `ty` at the start of `b`.
pub(crate) fn key_part_len(b: &[u8], ty: Type, last: bool) -> Result<usize> {
    let fixed = match ty {
        Type::U8 | Type::Bool => 1,
        Type::U16 => 2,
        Type::U32 => 4,
        Type::U64 | Type::I64 => 8,
        Type::Str | Type::Bytes if last => return Ok(b.len()),
        Type::Str | Type::Bytes => {
            let mut i = 0;
            loop {
                match (b.get(i), b.get(i + 1)) {
                    (Some(0), Some(0)) => return Ok(i + 2),
                    (Some(0), Some(0xFF)) => i += 2,
                    (Some(0), _) => return Err(Error::Decode("bad escape in a key string")),
                    (Some(_), _) => i += 1,
                    (None, _) => return Err(Error::Decode("unterminated key string")),
                }
            }
        }
    };
    if b.len() < fixed {
        return Err(Error::Decode("truncated key column"));
    }
    Ok(fixed)
}

/// Decodes the key column of type `ty` that occupies exactly `b`.
pub(crate) fn decode_key_part(b: &[u8], ty: Type, last: bool) -> Result<Value<'_>> {
    let be = |n: usize| b[..n].iter().fold(0u64, |acc, &x| (acc << 8) | x as u64);
    Ok(match ty {
        Type::U8 | Type::U16 | Type::U32 | Type::U64 => Value::Uint(be(b.len())),
        Type::I64 => Value::Int((be(8) ^ (1 << 63)) as i64),
        Type::Bool => match b[0] {
            0 => Value::Bool(false),
            1 => Value::Bool(true),
            _ => return Err(Error::Decode("bool that is neither 0 nor 1")),
        },
        Type::Str | Type::Bytes => {
            let raw: Cow<'_, [u8]> = if last {
                Cow::Borrowed(b)
            } else {
                let body = &b[..b.len() - 2];
                if body.contains(&0) {
                    let mut v = Vec::with_capacity(body.len());
                    let mut i = 0;
                    while i < body.len() {
                        v.push(body[i]);
                        i += if body[i] == 0 { 2 } else { 1 };
                    }
                    Cow::Owned(v)
                } else {
                    Cow::Borrowed(body)
                }
            };
            if ty == Type::Bytes {
                Value::Bytes(raw)
            } else {
                match raw {
                    Cow::Borrowed(s) => Value::Str(Cow::Borrowed(
                        core::str::from_utf8(s).map_err(|_| Error::Decode("string is not UTF-8"))?,
                    )),
                    Cow::Owned(v) => Value::Str(Cow::Owned(
                        String::from_utf8(v).map_err(|_| Error::Decode("string is not UTF-8"))?,
                    )),
                }
            }
        }
    })
}

/// Length in bytes of the value column of type `ty` at the start of `b`.
pub(crate) fn value_len(b: &[u8], ty: Type) -> Result<usize> {
    match ty {
        Type::U8 | Type::Bool => {
            if b.is_empty() {
                Err(Error::Decode("truncated value column"))
            } else {
                Ok(1)
            }
        }
        Type::U16 | Type::U32 | Type::U64 | Type::I64 => {
            varint::read(b).map(|(_, n)| n).ok_or(Error::Decode("malformed varint"))
        }
        Type::Str | Type::Bytes => {
            let (len, n) = varint::read(b).ok_or(Error::Decode("malformed length"))?;
            let end = usize::try_from(len)
                .ok()
                .and_then(|l| n.checked_add(l))
                .filter(|&e| e <= b.len())
                .ok_or(Error::Decode("truncated value column"))?;
            Ok(end)
        }
    }
}

/// Decodes a varint value column of an unsigned type wider than `u8`.
#[inline]
pub(crate) fn decode_uint(b: &[u8], ty: Type) -> Result<u64> {
    let (n, _) = varint::read(b).ok_or(Error::Decode("malformed varint"))?;
    if n > ty.max_unsigned().unwrap_or(u64::MAX) {
        return Err(Error::Decode("integer out of range for its column"));
    }
    Ok(n)
}

/// Decodes the value column of type `ty` that occupies exactly `b`.
pub(crate) fn decode_value(b: &[u8], ty: Type) -> Result<Value<'_>> {
    Ok(match ty {
        Type::U8 => Value::Uint(b[0] as u64),
        Type::Bool => match b[0] {
            0 => Value::Bool(false),
            1 => Value::Bool(true),
            _ => return Err(Error::Decode("bool that is neither 0 nor 1")),
        },
        Type::U16 | Type::U32 | Type::U64 => Value::Uint(decode_uint(b, ty)?),
        Type::I64 => {
            let (z, _) = varint::read(b).ok_or(Error::Decode("malformed varint"))?;
            Value::Int(((z >> 1) as i64) ^ -((z & 1) as i64))
        }
        Type::Str | Type::Bytes => {
            let (_, n) = varint::read(b).ok_or(Error::Decode("malformed length"))?;
            let body = &b[n..];
            if ty == Type::Bytes {
                Value::Bytes(Cow::Borrowed(body))
            } else {
                Value::Str(Cow::Borrowed(
                    core::str::from_utf8(body).map_err(|_| Error::Decode("string is not UTF-8"))?,
                ))
            }
        }
    })
}

/// A set of tables. Parsed once; statements are prepared against it.
#[derive(Debug, Clone, Default)]
pub struct Schema {
    tables: Vec<Arc<Table>>,
}

impl Schema {
    /// Parses one or more `table` declarations.
    pub fn parse(src: &str) -> Result<Schema> {
        let mut p = Parser::new(src)?;
        let mut tables: Vec<Arc<Table>> = Vec::new();
        let mut used_ns: Vec<(u8, String)> = Vec::new();
        while !p.done() {
            let t = parse_table(&mut p)?;
            if tables.iter().any(|x| x.name == t.name) {
                return Err(Error::Invalid(format!("table `{}` is declared twice", t.name)));
            }
            let mut claim = |ns: u8, owner: String| -> Result<()> {
                if let Some((_, other)) = used_ns.iter().find(|(n, _)| *n == ns) {
                    return Err(Error::Invalid(format!("ns {ns} is used by both {other} and {owner}")));
                }
                used_ns.push((ns, owner));
                Ok(())
            };
            claim(t.ns, format!("table `{}`", t.name))?;
            for ix in &t.indexes {
                claim(ix.ns, format!("index `{}.{}`", t.name, ix.name))?;
            }
            tables.push(Arc::new(t));
        }
        if tables.is_empty() {
            return Err(Error::Invalid(String::from("the schema declares no table")));
        }
        Ok(Schema { tables })
    }

    pub fn table(&self, name: &str) -> Option<&Arc<Table>> {
        self.tables.iter().find(|t| t.name == name)
    }

    pub fn tables(&self) -> impl Iterator<Item = &Table> {
        self.tables.iter().map(|t| &**t)
    }

    /// Checks this schema against the one stored in `db` and records that it
    /// matched. Statements on a table run only after its schema is attached
    /// to the database they run on; call this once after opening it.
    ///
    /// Each table and each index claims its namespace in the core catalog,
    /// with a record that describes it: names, types, key and indexes. The
    /// first `attach` writes the claims, in one transaction, and only over
    /// empty namespaces, so the indexes cover every row from the start.
    /// Later ones compare them byte for byte and fail with
    /// [`Error::Schema`] on any difference: `ojime` does not migrate schemas,
    /// and reading rows with a schema that differs from the one they were
    /// written with returns wrong values without any error.
    ///
    /// A claimed namespace refuses the raw `put`, `delete` and
    /// `delete_range` with [`crate::Error::NamespaceOwned`], so the rows and
    /// the index entries can only change together, through `ojime`. Raw reads
    /// still work. Claims are never removed, and tables can be added to a
    /// schema later: an `attach` with a new table claims only that one.
    ///
    /// When every claim is already stored, `attach` only reads, so it also
    /// works on a database that cannot be written.
    pub fn attach(&self, db: &crate::Db) -> Result<()> {
        let claims = self.claims();
        let missing = {
            let r = db.begin_read();
            let mut missing = false;
            for (ns, record, owner) in &claims {
                match r.get(CATALOG_NS, &[OWNED_TAG, *ns])? {
                    Some(stored) => same_claim(*ns, owner, &stored, record)?,
                    None => missing = true,
                }
            }
            missing
        };
        if missing {
            // Checked again inside the write transaction: another writer may
            // have claimed something since the read.
            let mut tx = db.begin_write()?;
            for (ns, record, owner) in &claims {
                match tx.get(CATALOG_NS, &[OWNED_TAG, *ns])? {
                    Some(stored) => same_claim(*ns, owner, &stored, record)?,
                    None => {
                        if tx.scan_open(*ns, &[], None)?.next()?.is_some() {
                            return Err(Error::Schema(format!(
                                "ns {ns}, declared for {owner}, already holds rows that ojime did not write; \
                                 ojime only claims an empty namespace, so that its indexes cover every row"
                            )));
                        }
                        tx.put_raw(CATALOG_NS, &[OWNED_TAG, *ns], record)?;
                    }
                }
            }
            tx.commit()?;
            db.forget_catalog();
        }
        let mut attached = db.ql_tables();
        for t in &self.tables {
            match attached.iter_mut().find(|(ns, _)| *ns == t.ns) {
                Some(slot) => slot.1 = t.record.clone(),
                None => attached.push((t.ns, t.record.clone())),
            }
        }
        Ok(())
    }

    /// Every namespace this schema uses, with the record that claims it and
    /// a description for error messages.
    fn claims(&self) -> Vec<(u8, Vec<u8>, String)> {
        let mut out = Vec::new();
        for t in &self.tables {
            out.push((t.ns, t.record.clone(), format!("table `{}`", t.name)));
            for ix in &t.indexes {
                let mut record = alloc::vec![RECORD_INDEX, t.ns];
                put_str(&mut record, &ix.name);
                out.push((ix.ns, record, format!("index `{}.{}`", t.name, ix.name)));
            }
        }
        out
    }

    /// Parses and compiles one statement. The result can be run any number
    /// of times without parsing again.
    pub fn prepare(&self, src: &str) -> Result<Statement> {
        query::prepare(self, src)
    }
}

/// Width of a column whose size does not depend on its value.
fn fixed_width(ty: Type, in_key: bool) -> Option<usize> {
    match (ty, in_key) {
        (Type::U8 | Type::Bool, _) => Some(1),
        (Type::U16, true) => Some(2),
        (Type::U32, true) => Some(4),
        (Type::U64 | Type::I64, true) => Some(8),
        _ => None,
    }
}

/// See `Table::starts`. The key and the value are separate byte strings,
/// so each starts again at offset 0.
fn starts_of(columns: &[Column], key_len: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(columns.len());
    let mut anchor = (0, 0);
    for (i, c) in columns.iter().enumerate() {
        if i == key_len {
            anchor = (i, 0);
        }
        out.push(anchor);
        let in_key = i < key_len;
        if anchor.0 == i
            && let Some(w) = fixed_width(c.ty, in_key)
        {
            anchor = (i + 1, anchor.1 + w);
        }
    }
    out
}

fn namespace(p: &mut Parser) -> Result<u8> {
    let pos = p.pos();
    let n = p.int("expected a namespace number")?;
    match u8::try_from(n) {
        Ok(ns) if (1..crate::index::INDEX_NS_BASE).contains(&ns) => Ok(ns),
        _ => Err(Error::Syntax {
            pos,
            msg: format!("namespace must be between 1 and {}", crate::index::INDEX_NS_BASE - 1),
        }),
    }
}

fn column_def(p: &mut Parser) -> Result<Column> {
    let name = p.ident("expected a column name")?;
    let pos = p.pos();
    let ty_name = p.ident("expected a column type")?;
    let ty = Type::parse(&ty_name).ok_or_else(|| Error::Syntax {
        pos,
        msg: format!("unknown type `{ty_name}`; use u8, u16, u32, u64, i64, bool, str or bytes"),
    })?;
    Ok(Column { name, ty })
}

fn parse_table(p: &mut Parser) -> Result<Table> {
    p.expect_keyword("table", "expected `table`")?;
    let name = p.ident("expected a table name")?;
    p.expect_keyword("ns", "expected `ns` after the table name")?;
    let ns = namespace(p)?;
    p.expect_keyword("key", "expected `key (...)` after the namespace")?;
    p.need(&Tok::LParen, "expected `(` after `key`")?;
    let mut columns = Vec::new();
    loop {
        columns.push(column_def(p)?);
        if !p.eat(&Tok::Comma) {
            break;
        }
    }
    p.need(&Tok::RParen, "expected `)` closing the key")?;
    let key_len = columns.len();
    let mut pending_indexes: Vec<(usize, String, u8, Vec<String>)> = Vec::new();
    p.need(&Tok::LBrace, "expected `{`")?;
    loop {
        if p.eat(&Tok::RBrace) {
            break;
        }
        if p.eat(&Tok::Comma) {
            continue;
        }
        if p.done() {
            return Err(p.err("expected `}` closing the table"));
        }
        if p.keyword("index") {
            let pos = p.pos();
            let iname = p.ident("expected an index name")?;
            p.expect_keyword("ns", "expected `ns` after the index name")?;
            let ins = namespace(p)?;
            p.need(&Tok::LParen, "expected `(` with the indexed columns")?;
            let mut cols = Vec::new();
            loop {
                cols.push(p.ident("expected a column name")?);
                if !p.eat(&Tok::Comma) {
                    break;
                }
            }
            p.need(&Tok::RParen, "expected `)` closing the index columns")?;
            pending_indexes.push((pos, iname, ins, cols));
        } else {
            columns.push(column_def(p)?);
        }
    }
    for (i, c) in columns.iter().enumerate() {
        if columns[..i].iter().any(|o| o.name == c.name) {
            return Err(Error::Invalid(format!("column `{}` is declared twice in `{name}`", c.name)));
        }
        if matches!(c.name.as_str(), "key" | "index" | "all" | "where" | "filter" | "limit") {
            return Err(Error::Invalid(format!("`{}` is a keyword and cannot name a column", c.name)));
        }
    }
    let mut indexes: Vec<Index> = Vec::new();
    for (_pos, iname, ins, cols) in pending_indexes {
        if indexes.iter().any(|x| x.name == iname) {
            return Err(Error::Invalid(format!("index `{iname}` is declared twice in `{name}`")));
        }
        let mut positions = Vec::new();
        for c in cols {
            let at = columns.iter().position(|x| x.name == c).ok_or_else(|| {
                Error::Invalid(format!("index `{iname}` names `{c}`, which is not a column of `{name}`"))
            })?;
            if positions.contains(&at) {
                return Err(Error::Invalid(format!("index `{iname}` lists `{c}` twice")));
            }
            positions.push(at);
        }
        indexes.push(Index { name: iname, ns: ins, columns: positions });
    }
    let starts = starts_of(&columns, key_len);
    let record = table_record(&name, &columns, key_len, &indexes);
    Ok(Table { name, ns, columns, key_len, indexes, starts, record })
}

/// First byte of a catalog record: what claimed the namespace.
const RECORD_TABLE: u8 = 0;
const RECORD_INDEX: u8 = 1;

fn put_varint(out: &mut Vec<u8>, n: u64) {
    let mut buf = [0u8; 10];
    let len = varint::write(&mut buf, n);
    out.extend_from_slice(&buf[..len]);
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

/// The catalog record of a table. Everything that changes how its rows or
/// its index entries are encoded or read is in it, and the names too: a
/// renamed column reads the same bytes, but every query written against the
/// old name now means something else.
fn table_record(name: &str, columns: &[Column], key_len: usize, indexes: &[Index]) -> Vec<u8> {
    let mut r = alloc::vec![RECORD_TABLE];
    put_str(&mut r, name);
    put_varint(&mut r, key_len as u64);
    put_varint(&mut r, columns.len() as u64);
    for c in columns {
        r.push(c.ty.tag());
        put_str(&mut r, &c.name);
    }
    put_varint(&mut r, indexes.len() as u64);
    for ix in indexes {
        r.push(ix.ns);
        put_str(&mut r, &ix.name);
        put_varint(&mut r, ix.columns.len() as u64);
        for &c in &ix.columns {
            put_varint(&mut r, c as u64);
        }
    }
    r
}

/// What a stored record claims `ns` for, as far as it can be read.
fn describe_claim(record: &[u8]) -> String {
    let name = |b: &[u8]| {
        varint::read(b)
            .and_then(|(len, n)| b.get(n..n.checked_add(usize::try_from(len).ok()?)?))
            .and_then(|s| core::str::from_utf8(s).ok())
            .map(String::from)
    };
    match record {
        [RECORD_TABLE, rest @ ..] => match name(rest) {
            Some(t) => format!("table `{t}`, declared differently"),
            None => String::from("a table declared differently"),
        },
        [RECORD_INDEX, table_ns, rest @ ..] => match name(rest) {
            Some(ix) => format!("index `{ix}` of the table in ns {table_ns}"),
            None => format!("an index of the table in ns {table_ns}"),
        },
        _ => String::from("something that is not a ojime table or index"),
    }
}

fn same_claim(ns: u8, owner: &str, stored: &[u8], record: &[u8]) -> Result<()> {
    if stored == record {
        return Ok(());
    }
    Err(Error::Schema(format!(
        "ns {ns} is declared for {owner}, but the database holds it for {}; \
         ojime does not migrate schemas, so open it with the schema it was written with",
        describe_claim(stored)
    )))
}
