//! Running compiled statements against a transaction.

use alloc::vec::Vec;
use core::cmp::Ordering;

use super::query::{CmpOp, Filter, Operand, Plan, Range, Statement};
use super::schema::{self, Index, Table, Type};
use super::{Error, Result, Value};
use crate::tree::Cursor;
use crate::{ReadTxn, WriteTxn};

/// A transaction to read through: a [`ReadTxn`] or a [`WriteTxn`], which
/// also sees its own uncommitted writes. Built with `From`, so `query` takes
/// `&rtx` or `&wtx` directly.
#[derive(Clone, Copy)]
pub struct TxRef<'t, 'db>(Inner<'t, 'db>);

#[derive(Clone, Copy)]
enum Inner<'t, 'db> {
    R(&'t ReadTxn<'db>),
    W(&'t WriteTxn<'db>),
}

impl<'t, 'db> From<&'t ReadTxn<'db>> for TxRef<'t, 'db> {
    fn from(t: &'t ReadTxn<'db>) -> Self {
        TxRef(Inner::R(t))
    }
}

impl<'t, 'db> From<&'t WriteTxn<'db>> for TxRef<'t, 'db> {
    fn from(t: &'t WriteTxn<'db>) -> Self {
        TxRef(Inner::W(t))
    }
}

enum Cur<'t, 'db> {
    R(Cursor<'t, ReadTxn<'db>>),
    W(Cursor<'t, WriteTxn<'db>>),
}

impl Cur<'_, '_> {
    fn next(&mut self) -> crate::Result<Option<(Vec<u8>, Vec<u8>)>> {
        match self {
            Cur::R(c) => c.next(),
            Cur::W(c) => c.next(),
        }
    }
}

impl<'t, 'db> Inner<'t, 'db> {
    fn db(self) -> &'db crate::Db {
        match self {
            Inner::R(t) => t.db(),
            Inner::W(t) => t.db(),
        }
    }

    fn get(self, ns: u8, key: &[u8]) -> crate::Result<Option<Vec<u8>>> {
        match self {
            Inner::R(t) => t.get(ns, key),
            Inner::W(t) => t.get(ns, key),
        }
    }

    fn scan(self, ns: u8, from: &[u8], to: Option<&[u8]>) -> crate::Result<Cur<'t, 'db>> {
        Ok(match self {
            Inner::R(t) => Cur::R(t.scan_open(ns, from, to)?),
            Inner::W(t) => Cur::W(t.scan_open(ns, from, to)?),
        })
    }
}

/// One row of a result. Columns are decoded on access, straight from the
/// stored bytes; a column that is never read is never decoded.
#[derive(Debug, Clone)]
pub struct Row<'s> {
    table: &'s Table,
    key: Vec<u8>,
    value: Vec<u8>,
}

impl<'s> Row<'s> {
    /// The bytes of column `i`, its type, and whether it is the last key
    /// column. Starts from the offset `prepare` worked out for the column
    /// (see `Table::starts`), so only variable-width columns before it are
    /// skipped.
    #[inline]
    fn locate(&self, i: usize) -> Result<(&[u8], Type, Option<bool>)> {
        let t = self.table;
        let Some(col) = t.columns.get(i) else {
            return Err(Error::Invalid(alloc::format!("`{}` has no column {i}", t.name)));
        };
        let (from, mut off) = t.starts[i];
        if i < t.key_len {
            for k in from..i {
                off += schema::key_part_len(self.key.get(off..).unwrap_or_default(), t.columns[k].ty, t.is_last_key(k))?;
            }
            let last = t.is_last_key(i);
            let rest = self.key.get(off..).ok_or(Error::Decode("truncated key"))?;
            let len = schema::key_part_len(rest, col.ty, last)?;
            Ok((&rest[..len], col.ty, Some(last)))
        } else {
            for c in &t.columns[from..i] {
                off += schema::value_len(self.value.get(off..).unwrap_or_default(), c.ty)?;
            }
            let rest = self.value.get(off..).ok_or(Error::Decode("truncated value"))?;
            let len = schema::value_len(rest, col.ty)?;
            Ok((&rest[..len], col.ty, None))
        }
    }

    /// Column `i`, in [`Table::columns`] order.
    pub fn get(&self, i: usize) -> Result<Value<'_>> {
        match self.locate(i)? {
            (b, ty, Some(last)) => schema::decode_key_part(b, ty, last),
            (b, ty, None) => schema::decode_value(b, ty),
        }
    }

    fn wrong_type(&self, i: usize, want: &str) -> Error {
        let c = &self.table.columns[i];
        Error::Invalid(alloc::format!("column `{}` is {}, not {want}", c.name, c.ty.name()))
    }

    /// Column `i` of an unsigned type, without building a [`Value`].
    #[inline]
    pub fn u64(&self, i: usize) -> Result<u64> {
        let t = self.table;
        if i >= t.key_len
            && let Some(col) = t.columns.get(i)
        {
            // Value column: one varint read gives both the number and its
            // end, where `locate` + `decode_uint` would read it twice.
            let (from, mut off) = t.starts[i];
            for c in &t.columns[from..i] {
                off += schema::value_len(self.value.get(off..).unwrap_or_default(), c.ty)?;
            }
            let rest = self.value.get(off..).unwrap_or_default();
            return match col.ty {
                Type::U8 => rest.first().map(|&b| b as u64).ok_or(Error::Decode("truncated value column")),
                Type::U16 | Type::U32 | Type::U64 => schema::decode_uint(rest, col.ty),
                _ => Err(self.wrong_type(i, "an unsigned integer")),
            };
        }
        self.u64_in_key(i)
    }

    /// `u64` for a key column, or for an `i` out of range. Out of line so
    /// that the value-column path above stays small enough to inline.
    #[inline(never)]
    fn u64_in_key(&self, i: usize) -> Result<u64> {
        let (b, ty, key) = self.locate(i)?;
        match (ty, key) {
            (Type::U8 | Type::U16 | Type::U32 | Type::U64, Some(_)) => {
                Ok(b.iter().fold(0u64, |acc, &x| (acc << 8) | x as u64))
            }
            (Type::U8, None) => Ok(b[0] as u64),
            (Type::U16 | Type::U32 | Type::U64, None) => schema::decode_uint(b, ty),
            _ => Err(self.wrong_type(i, "an unsigned integer")),
        }
    }

    /// Column `i` of type `i64`.
    pub fn i64(&self, i: usize) -> Result<i64> {
        match self.get(i)? {
            Value::Int(v) => Ok(v),
            _ => Err(self.wrong_type(i, "i64")),
        }
    }

    /// Column `i` of type `bool`.
    pub fn bool(&self, i: usize) -> Result<bool> {
        match self.get(i)? {
            Value::Bool(v) => Ok(v),
            _ => Err(self.wrong_type(i, "bool")),
        }
    }

    /// Column `i` of type `str`. Borrowed unless the string sits in the
    /// middle of the key and contains a `0x00`, which is stored escaped.
    pub fn str(&self, i: usize) -> Result<alloc::borrow::Cow<'_, str>> {
        match self.get(i)? {
            Value::Str(v) => Ok(v),
            _ => Err(self.wrong_type(i, "str")),
        }
    }

    /// Column `i` of type `bytes`, borrowed on the same terms as `str`.
    pub fn bytes(&self, i: usize) -> Result<alloc::borrow::Cow<'_, [u8]>> {
        match self.get(i)? {
            Value::Bytes(v) => Ok(v),
            _ => Err(self.wrong_type(i, "bytes")),
        }
    }

    /// The stored key, as the core sees it.
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// The stored value, as the core sees it.
    pub fn value(&self) -> &[u8] {
        &self.value
    }
}

enum State<'t, 'db> {
    Done,
    One(Option<(Vec<u8>, Vec<u8>)>),
    Scan(Cur<'t, 'db>),
    Index(Cur<'t, 'db>, usize),
}

/// The rows of a query, in key order (index order with `<table>.<index>`).
pub struct Rows<'t, 'db, 's> {
    stmt: &'s Statement,
    tx: Inner<'t, 'db>,
    state: State<'t, 'db>,
    args: Vec<Value<'static>>,
    left: Option<u64>,
    /// Looked up once here rather than in the plan on every row.
    filter: Option<&'s Filter>,
    /// The error that ended the iteration, handed out once by `next`.
    /// Kept aside so the per-row path moves a plain `Option<Row>` instead
    /// of a `Result<Option<Row>>`, which measured slower.
    err: Option<Error>,
}

impl<'s> Rows<'_, '_, 's> {
    /// Ends the iteration with `e`, which `next` hands out once. Kept out
    /// of line so the per-row path below never builds or moves a `Result`:
    /// reshaping `crate::Result<Option<(Vec, Vec)>>` into `Result<Option<Row>>`
    /// made the compiler copy the payload through the stack in overlapping
    /// pieces, and the reloads stalled on store forwarding.
    #[cold]
    #[inline(never)]
    fn fail(&mut self, e: impl Into<Error>) {
        self.state = State::Done;
        self.err = Some(e.into());
    }

    /// The next stored pair of the plan, or `None` at the end or on error
    /// (then in `self.err`).
    #[inline]
    fn fetch(&mut self) -> Option<(Vec<u8>, Vec<u8>)> {
        let next = match &mut self.state {
            State::Done => return None,
            State::One(one) => return one.take(),
            State::Scan(c) => c.next(),
            State::Index(c, i) => {
                let i = *i;
                return match c.next() {
                    Ok(Some((entry, _))) => self.through_index(i, &entry),
                    Ok(None) => None,
                    Err(e) => {
                        self.fail(e);
                        None
                    }
                };
            }
        };
        match next {
            Ok(r) => r,
            Err(e) => {
                self.fail(e);
                None
            }
        }
    }

    /// The row an index entry points to.
    fn through_index(&mut self, i: usize, entry: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        let table: &'s Table = &self.stmt.table;
        let found = primary_of_entry(table, &table.indexes[i], entry).and_then(|pk| {
            let value = self.tx.get(table.ns, pk)?.ok_or(Error::Decode("index entry points to a missing row"))?;
            Ok((pk.to_vec(), value))
        });
        match found {
            Ok(r) => Some(r),
            Err(e) => {
                self.fail(e);
                None
            }
        }
    }

    /// The next row that passes the filter, or `None` at the end or on
    /// error (then in `self.err`).
    #[inline]
    fn advance(&mut self) -> Option<Row<'s>> {
        let table: &'s Table = &self.stmt.table;
        loop {
            if self.left == Some(0) {
                self.state = State::Done;
                return None;
            }
            // The plain scan is matched here rather than in `fetch`, so the
            // cursor's result goes straight into the row: passing it back
            // through `fetch` cost a copy per row that measured ~10 ns.
            let next = match &mut self.state {
                State::Scan(c) => match c.next() {
                    Ok(next) => next,
                    Err(e) => {
                        self.fail(e);
                        return None;
                    }
                },
                _ => self.fetch(),
            };
            let Some((key, value)) = next else {
                self.state = State::Done;
                return None;
            };
            let row = Row { table, key, value };
            if let Some(f) = self.filter {
                match eval(f, &row, &self.args) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        self.fail(e);
                        return None;
                    }
                }
            }
            if let Some(n) = &mut self.left {
                *n -= 1;
            }
            return Some(row);
        }
    }
}

impl<'s> Iterator for Rows<'_, '_, 's> {
    type Item = Result<Row<'s>>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self.advance() {
            Some(row) => Some(Ok(row)),
            None => self.err.take().map(Err),
        }
    }
}

/// What a write statement did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Affected {
    /// Rows written or deleted.
    Rows(u64),
    /// A whole range was unlinked; the rows are not counted, because counting
    /// them would mean reading the range that `delete_range` avoids reading.
    Range,
}

impl Statement {
    fn check_args<'p>(&self, params: &[Value<'p>]) -> Result<Vec<Value<'p>>> {
        if params.len() != self.params.len() {
            return Err(Error::Param {
                index: params.len().min(self.params.len()),
                msg: alloc::format!("expected {} parameters, got {}", self.params.len(), params.len()),
            });
        }
        self.params
            .iter()
            .zip(params)
            .enumerate()
            .map(|(i, (ty, v))| ty.check(v).map_err(|msg| Error::Param { index: i, msg }))
            .collect()
    }

    /// Fails unless [`Schema::attach`](super::Schema::attach) checked this
    /// table against `db`. Once per statement run, never per row.
    fn check_attached(&self, db: &crate::Db) -> Result<()> {
        let t = &*self.table;
        if db.ql_tables().iter().any(|(ns, record)| *ns == t.ns && *record == t.record) {
            return Ok(());
        }
        Err(Error::Schema(alloc::format!(
            "table `{}` is not attached to this database with this schema; \
             call `Schema::attach` once after opening it",
            t.name
        )))
    }

    /// Runs a `from` statement.
    pub fn query<'t, 'db, 's>(
        &'s self,
        tx: impl Into<TxRef<'t, 'db>>,
        params: &[Value<'_>],
    ) -> Result<Rows<'t, 'db, 's>> {
        let tx = tx.into().0;
        self.check_attached(tx.db())?;
        let args: Vec<Value<'static>> = self.check_args(params)?.into_iter().map(Value::into_owned).collect();
        let t = &self.table;
        let (state, limit) = match &self.plan {
            Plan::Get { key, limit, .. } => {
                let mut k = Vec::with_capacity(16);
                for (i, op) in key.iter().enumerate() {
                    schema::encode_key_part(&mut k, t.columns[i].ty, arg(op, &args), t.is_last_key(i));
                }
                let one = tx.get(t.ns, &k)?.map(|v| (k, v));
                (State::One(one), *limit)
            }
            Plan::Scan { range, index, limit, .. } => {
                let state = match bounds(range, &args) {
                    None => State::Done,
                    Some((from, to)) => {
                        let c = tx.scan(range.ns, &from, to.as_deref())?;
                        match index {
                            Some(i) => State::Index(c, *i),
                            None => State::Scan(c),
                        }
                    }
                };
                (state, *limit)
            }
            _ => {
                return Err(Error::Invalid(alloc::string::String::from(
                    "this statement writes; run it with `execute`",
                )));
            }
        };
        let filter = match &self.plan {
            Plan::Get { filter, .. } | Plan::Scan { filter, .. } => filter.as_ref(),
            _ => None,
        };
        Ok(Rows { stmt: self, tx, state, args, left: limit, filter, err: None })
    }

    /// Runs a `from` statement and calls `f` with each row, by reference.
    /// Same rows as [`query`](Self::query), without moving each one out
    /// through an iterator; `limit` in the statement stops it early, and an
    /// error from `f` stops it and is returned.
    pub fn for_each<'t, 'db: 't>(
        &self,
        tx: impl Into<TxRef<'t, 'db>>,
        params: &[Value<'_>],
        mut f: impl FnMut(&Row<'_>) -> Result<()>,
    ) -> Result<()> {
        let mut rows = self.query(tx, params)?;
        while let Some(row) = rows.advance() {
            f(&row)?;
        }
        match rows.err.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Runs an `insert` or `delete` statement inside `tx`.
    pub fn execute(&self, tx: &mut WriteTxn<'_>, params: &[Value<'_>]) -> Result<Affected> {
        self.check_attached(tx.db())?;
        let args = self.check_args(params)?;
        let t = &*self.table;
        match &self.plan {
            Plan::Insert { vals } => {
                let row: Vec<Value<'_>> = vals.iter().map(|op| arg(op, &args).clone()).collect();
                let (key, value) = t.encode_row(&row);
                if !t.indexes.is_empty() {
                    let old = tx.get(t.ns, &key)?;
                    let old = old.map(|v| Row { table: t, key: key.clone(), value: v });
                    for ix in &t.indexes {
                        let mut new_entry = Vec::with_capacity(16 + key.len());
                        for &c in &ix.columns {
                            schema::encode_key_part(&mut new_entry, t.columns[c].ty, &row[c], false);
                        }
                        new_entry.extend_from_slice(&key);
                        if let Some(old) = &old {
                            let old_entry = entry_of_row(ix, old)?;
                            if old_entry == new_entry {
                                continue;
                            }
                            tx.delete_owned(ix.ns, &old_entry)?;
                        }
                        tx.put_owned(ix.ns, &new_entry, &[])?;
                    }
                }
                tx.put_owned(t.ns, &key, &value)?;
                Ok(Affected::Rows(1))
            }
            Plan::DeleteKey { key } => {
                let mut k = Vec::with_capacity(16);
                for (i, op) in key.iter().enumerate() {
                    schema::encode_key_part(&mut k, t.columns[i].ty, arg(op, &args), t.is_last_key(i));
                }
                if !t.indexes.is_empty()
                    && let Some(v) = tx.get(t.ns, &k)?
                {
                    let old = Row { table: t, key: k.clone(), value: v };
                    for ix in &t.indexes {
                        tx.delete_owned(ix.ns, &entry_of_row(ix, &old)?)?;
                    }
                }
                Ok(Affected::Rows(tx.delete_owned(t.ns, &k)? as u64))
            }
            Plan::DeleteRange { range } => {
                if let Some((from, to)) = bounds(range, &args) {
                    tx.delete_range_open(range.ns, &from, to.as_deref())?;
                }
                Ok(Affected::Range)
            }
            Plan::Get { .. } | Plan::Scan { .. } => Err(Error::Invalid(alloc::string::String::from(
                "this statement reads; run it with `query`",
            ))),
        }
    }
}

fn arg<'x, 'p>(op: &'x Operand, args: &'x [Value<'p>]) -> &'x Value<'p> {
    match op {
        Operand::Lit(v) => v,
        Operand::Param(i) => &args[*i],
    }
}

/// Index entry of an existing row.
fn entry_of_row(ix: &Index, row: &Row<'_>) -> Result<Vec<u8>> {
    let t = row.table;
    let mut e = Vec::with_capacity(16 + row.key.len());
    for &c in &ix.columns {
        schema::encode_key_part(&mut e, t.columns[c].ty, &row.get(c)?, false);
    }
    e.extend_from_slice(&row.key);
    Ok(e)
}

/// The primary key at the end of an index entry.
fn primary_of_entry<'e>(t: &Table, ix: &Index, entry: &'e [u8]) -> Result<&'e [u8]> {
    let mut off = 0;
    for &c in &ix.columns {
        off += schema::key_part_len(&entry[off..], t.columns[c].ty, false)?;
    }
    Ok(&entry[off..])
}

/// Smallest byte string greater than every string that starts with `b`, or
/// `None` if there is none (all `0xFF`, or empty).
fn successor(b: &[u8]) -> Option<Vec<u8>> {
    let mut v = b.to_vec();
    while v.last() == Some(&0xFF) {
        v.pop();
    }
    let last = v.last_mut()?;
    *last += 1;
    Some(v)
}

/// `[from, to)` inside the range's namespace; `to: None` is the end of the
/// namespace. `None` overall means the range is empty.
fn bounds(r: &Range, args: &[Value<'_>]) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let mut prefix = Vec::with_capacity(16);
    for (op, &(ty, last)) in r.eq.iter().zip(&r.parts) {
        schema::encode_key_part(&mut prefix, ty, arg(op, args), last);
    }
    let Some(&(ty, last)) = r.parts.get(r.eq.len()) else {
        // Every part fixed: an index scan of one value (the primary key
        // varies after it), or `all` on an empty key list, which cannot
        // happen because a key has at least one column.
        let to = successor(&prefix);
        return Some((prefix, to));
    };
    // A raw string in the last key part is the only encoding that is not
    // self-delimiting: the keys equal to `v` are exactly `prefix ++ v`.
    let raw = last && matches!(ty, Type::Str | Type::Bytes);
    let with = |v: &Value<'_>| {
        let mut b = prefix.clone();
        schema::encode_key_part(&mut b, ty, v, last);
        b
    };
    let from = match &r.lo {
        None => prefix.clone(),
        Some((op, true)) => with(arg(op, args)),
        Some((op, false)) if raw => {
            let mut b = with(arg(op, args));
            b.push(0);
            b
        }
        Some((op, false)) => successor(&with(arg(op, args)))?,
    };
    let to = match &r.hi {
        None => successor(&prefix),
        Some((op, false)) => Some(with(arg(op, args))),
        Some((op, true)) if raw => {
            let mut b = with(arg(op, args));
            b.push(0);
            Some(b)
        }
        Some((op, true)) => successor(&with(arg(op, args))),
    };
    if let Some(to) = &to
        && from >= *to
    {
        return None;
    }
    Some((from, to))
}

fn compare(a: &Value<'_>, b: &Value<'_>) -> Result<Ordering> {
    Ok(match (a, b) {
        (Value::Uint(x), Value::Uint(y)) => x.cmp(y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        _ => return Err(Error::Decode("column and operand types differ")),
    })
}

fn eval(f: &Filter, row: &Row<'_>, args: &[Value<'_>]) -> Result<bool> {
    Ok(match f {
        Filter::Cmp { col, op, rhs } => {
            let o = compare(&row.get(*col)?, arg(rhs, args))?;
            match op {
                CmpOp::Eq => o == Ordering::Equal,
                CmpOp::Ne => o != Ordering::Equal,
                CmpOp::Lt => o == Ordering::Less,
                CmpOp::Le => o != Ordering::Greater,
                CmpOp::Gt => o == Ordering::Greater,
                CmpOp::Ge => o != Ordering::Less,
            }
        }
        Filter::And(a, b) => eval(a, row, args)? && eval(b, row, args)?,
        Filter::Or(a, b) => eval(a, row, args)? || eval(b, row, args)?,
        Filter::Not(a) => !eval(a, row, args)?,
    })
}

#[cfg(test)]
pub(crate) fn compare_for_tests(a: &Value<'_>, b: &Value<'_>) -> Ordering {
    match compare(a, b) {
        Ok(o) => o,
        Err(e) => panic!("{e}"),
    }
}
