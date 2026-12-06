//! Statements: parsing and compilation to a [`Plan`].
//!
//! ```text
//! from <table>[.<index>] (all | where <conds>) [filter <expr>] [limit <n>]
//! insert <table> (<operand>, ...)
//! delete <table> (all | where <conds>)
//!
//! conds   := cond (and cond)*
//! cond    := <col> (= | < | <= | > | >=) <operand> | <col> in <operand>..<operand>
//! expr    := term (or term)*
//! term    := factor (and factor)*
//! factor  := not factor | ( expr ) | <col> (= | != | < | <= | > | >=) <operand>
//! operand := <int> | "<str>" | x"<hex>" | true | false | $<n>
//! ```
//!
//! **What `where` accepts** is exactly what one contiguous range of the
//! scanned key can answer: equalities on a prefix of the key columns (or of
//! the index columns, with `<table>.<index>`) and, optionally, bounds on the
//! next column. Anything else is rejected at prepare time with a message
//! that points at `filter`, which evaluates its predicate on every row of
//! the range, so the extra reads are written in the statement.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

use super::lex::{Parser, Tok};
use super::schema::{Schema, Table, Type};
use super::{Error, Result, Value};

#[derive(Debug, Clone)]
pub(crate) enum Operand {
    Lit(Value<'static>),
    Param(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone)]
pub(crate) enum Filter {
    Cmp { col: usize, op: CmpOp, rhs: Operand },
    And(Box<Filter>, Box<Filter>),
    Or(Box<Filter>, Box<Filter>),
    Not(Box<Filter>),
}

/// A contiguous range of one namespace, described by the parts of its key.
#[derive(Debug, Clone)]
pub(crate) struct Range {
    pub ns: u8,
    /// Type of each key part and whether it is the last one (raw strings).
    pub parts: Vec<(Type, bool)>,
    pub eq: Vec<Operand>,
    /// Bound on part `eq.len()`, with `true` for inclusive.
    pub lo: Option<(Operand, bool)>,
    pub hi: Option<(Operand, bool)>,
}

#[derive(Debug, Clone)]
pub(crate) enum Plan {
    Get { key: Vec<Operand>, filter: Option<Filter>, limit: Option<u64> },
    Scan { range: Range, index: Option<usize>, filter: Option<Filter>, limit: Option<u64> },
    Insert { vals: Vec<Operand> },
    DeleteKey { key: Vec<Operand> },
    DeleteRange { range: Range },
}

/// A compiled statement. Cheap to keep around and to run many times.
#[derive(Debug, Clone)]
pub struct Statement {
    pub(crate) table: Arc<Table>,
    pub(crate) plan: Plan,
    /// Type of each parameter, `$1` first.
    pub(crate) params: Vec<Type>,
}

impl Statement {
    pub fn table(&self) -> &Table {
        &self.table
    }

    /// Position of a column, for [`Row::get`](super::Row::get).
    pub fn column(&self, name: &str) -> Option<usize> {
        self.table.column(name)
    }

    /// Number of parameters the statement takes.
    pub fn param_count(&self) -> usize {
        self.params.len()
    }

    /// Whether the statement reads (`query`) rather than writes (`execute`).
    pub fn is_query(&self) -> bool {
        matches!(self.plan, Plan::Get { .. } | Plan::Scan { .. })
    }

    /// The primitive the statement runs, in one line.
    pub fn explain(&self) -> String {
        let t = &self.table;
        let mut s = String::new();
        let range = |s: &mut String, r: &Range| {
            let _ = write!(s, "scan ns {}", r.ns);
            if !r.eq.is_empty() {
                let _ = write!(s, ", {} key part(s) fixed", r.eq.len());
            }
            if r.lo.is_some() || r.hi.is_some() {
                s.push_str(", bounded");
            }
        };
        match &self.plan {
            Plan::Get { filter, .. } => {
                let _ = write!(s, "get ns {}", t.ns);
                if filter.is_some() {
                    s.push_str(" + filter");
                }
            }
            Plan::Scan { range: r, index, filter, limit } => {
                range(&mut s, r);
                if let Some(i) = index {
                    let _ = write!(s, " (index {}) + get ns {} per entry", t.indexes[*i].name, t.ns);
                }
                if filter.is_some() {
                    s.push_str(" + filter on every row");
                }
                if let Some(n) = limit {
                    let _ = write!(s, ", limit {n}");
                }
            }
            Plan::Insert { .. } => {
                let _ = write!(s, "put ns {}", t.ns);
                if !t.indexes.is_empty() {
                    let _ = write!(s, " + get ns {} + {} index entr(y/ies)", t.ns, t.indexes.len());
                }
            }
            Plan::DeleteKey { .. } => {
                let _ = write!(s, "delete ns {}", t.ns);
                if !t.indexes.is_empty() {
                    let _ = write!(s, " + get ns {} + {} index entr(y/ies)", t.ns, t.indexes.len());
                }
            }
            Plan::DeleteRange { range: r } => {
                let _ = write!(s, "delete_range ns {}", r.ns);
                if !r.eq.is_empty() {
                    let _ = write!(s, ", {} key part(s) fixed", r.eq.len());
                }
                if r.lo.is_some() || r.hi.is_some() {
                    s.push_str(", bounded");
                }
            }
        }
        s
    }
}

/// Parameter types gathered while compiling.
struct Params(Vec<Option<Type>>);

impl Params {
    fn bind(&mut self, i: usize, ty: Type) -> Result<()> {
        if self.0.len() <= i {
            self.0.resize(i + 1, None);
        }
        match self.0[i] {
            Some(t) if t != ty => Err(Error::Invalid(format!(
                "${} is used both as {} and as {}",
                i + 1,
                t.name(),
                ty.name()
            ))),
            _ => {
                self.0[i] = Some(ty);
                Ok(())
            }
        }
    }

    fn finish(self) -> Result<Vec<Type>> {
        self.0
            .into_iter()
            .enumerate()
            .map(|(i, t)| t.ok_or_else(|| Error::Invalid(format!("${} is never used", i + 1))))
            .collect()
    }
}

/// An operand as written, before it is checked against a column.
enum RawOperand {
    Lit(Value<'static>),
    Param(usize),
}

fn raw_operand(p: &mut Parser) -> Result<RawOperand> {
    let pos = p.pos();
    let v = match p.next() {
        Some(Tok::Param(i)) => return Ok(RawOperand::Param(i)),
        Some(Tok::Int(n)) => {
            if let Ok(u) = u64::try_from(n) {
                Value::Uint(u)
            } else if let Ok(i) = i64::try_from(n) {
                Value::Int(i)
            } else {
                return Err(Error::syntax(pos, "integer out of range"));
            }
        }
        Some(Tok::Str(s)) => Value::Str(s.into()),
        Some(Tok::Bytes(b)) => Value::Bytes(b.into()),
        Some(Tok::Ident(s)) if s == "true" => Value::Bool(true),
        Some(Tok::Ident(s)) if s == "false" => Value::Bool(false),
        _ => return Err(Error::syntax(pos, "expected a value or a $parameter")),
    };
    Ok(RawOperand::Lit(v))
}

fn typed(raw: RawOperand, ty: Type, col: &str, params: &mut Params) -> Result<Operand> {
    match raw {
        RawOperand::Param(i) => {
            params.bind(i, ty)?;
            Ok(Operand::Param(i))
        }
        RawOperand::Lit(v) => ty
            .check(&v)
            .map(|v| Operand::Lit(v.into_owned()))
            .map_err(|m| Error::Invalid(format!("`{col}`: {m}"))),
    }
}

fn cmp_op(p: &mut Parser) -> Option<CmpOp> {
    let op = match p.peek()? {
        Tok::Eq => CmpOp::Eq,
        Tok::Ne => CmpOp::Ne,
        Tok::Lt => CmpOp::Lt,
        Tok::Le => CmpOp::Le,
        Tok::Gt => CmpOp::Gt,
        Tok::Ge => CmpOp::Ge,
        _ => return None,
    };
    p.next();
    Some(op)
}

fn column_of(t: &Table, name: &str) -> Result<usize> {
    t.column(name)
        .ok_or_else(|| Error::Invalid(format!("`{}` has no column `{name}`", t.name)))
}

pub(crate) fn prepare(schema: &Schema, src: &str) -> Result<Statement> {
    let mut p = Parser::new(src)?;
    let mut params = Params(Vec::new());
    let (table, plan) = if p.keyword("from") {
        select(schema, &mut p, &mut params)?
    } else if p.keyword("insert") {
        insert(schema, &mut p, &mut params)?
    } else if p.keyword("delete") {
        delete(schema, &mut p, &mut params)?
    } else {
        return Err(p.err("expected `from`, `insert` or `delete`"));
    };
    if !p.done() {
        return Err(p.err("unexpected text after the end of the statement"));
    }
    Ok(Statement { table, plan, params: params.finish()? })
}

fn table_of(schema: &Schema, p: &mut Parser) -> Result<Arc<Table>> {
    let name = p.ident("expected a table name")?;
    schema
        .table(&name)
        .cloned()
        .ok_or_else(|| Error::Invalid(format!("no table named `{name}`")))
}

fn select(schema: &Schema, p: &mut Parser, params: &mut Params) -> Result<(Arc<Table>, Plan)> {
    let table = table_of(schema, p)?;
    let index = if p.eat(&Tok::Dot) {
        let name = p.ident("expected an index name after `.`")?;
        Some(table.index(&name).ok_or_else(|| {
            Error::Invalid(format!("`{}` has no index `{name}`", table.name))
        })?)
    } else {
        None
    };
    let range = target_range(&table, index, p, params)?;
    let filter = if p.keyword("filter") { Some(expr(&table, p, params)?) } else { None };
    let limit = if p.keyword("limit") {
        let pos = p.pos();
        let n = p.int("expected a number after `limit`")?;
        Some(u64::try_from(n).map_err(|_| Error::syntax(pos, "limit must be zero or more"))?)
    } else {
        None
    };
    let full_key = index.is_none() && range.eq.len() == table.key_len;
    let plan = if full_key {
        Plan::Get { key: range.eq, filter, limit }
    } else {
        Plan::Scan { range, index, filter, limit }
    };
    Ok((table, plan))
}

fn insert(schema: &Schema, p: &mut Parser, params: &mut Params) -> Result<(Arc<Table>, Plan)> {
    let table = table_of(schema, p)?;
    p.need(&Tok::LParen, "expected `(` with one value per column")?;
    let mut vals = Vec::with_capacity(table.columns.len());
    loop {
        let pos = p.pos();
        let raw = raw_operand(p)?;
        let Some(col) = table.columns.get(vals.len()) else {
            return Err(Error::Syntax {
                pos,
                msg: format!("`{}` has only {} columns", table.name, table.columns.len()),
            });
        };
        vals.push(typed(raw, col.ty, &col.name, params)?);
        if !p.eat(&Tok::Comma) {
            break;
        }
    }
    p.need(&Tok::RParen, "expected `)`")?;
    if vals.len() != table.columns.len() {
        let names: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
        return Err(Error::Invalid(format!(
            "`insert {}` takes {} values, in this order: {}",
            table.name,
            table.columns.len(),
            names.join(", ")
        )));
    }
    Ok((table, Plan::Insert { vals }))
}

fn delete(schema: &Schema, p: &mut Parser, params: &mut Params) -> Result<(Arc<Table>, Plan)> {
    let table = table_of(schema, p)?;
    let range = target_range(&table, None, p, params)?;
    if range.eq.len() == table.key_len {
        return Ok((table, Plan::DeleteKey { key: range.eq }));
    }
    if !table.indexes.is_empty() {
        return Err(Error::Invalid(format!(
            "`{}` has indexes, so a range cannot be deleted at once: the index entries of the \
             deleted rows would stay behind. Delete row by row with every key column fixed",
            table.name
        )));
    }
    Ok((table, Plan::DeleteRange { range }))
}

/// Parses `all` or `where <conds>` against the key being scanned: the
/// table key, or the columns of `index`.
fn target_range(
    table: &Table,
    index: Option<usize>,
    p: &mut Parser,
    params: &mut Params,
) -> Result<Range> {
    let (ns, cols): (u8, Vec<usize>) = match index {
        Some(i) => (table.indexes[i].ns, table.indexes[i].columns.clone()),
        None => (table.ns, (0..table.key_len).collect()),
    };
    let parts: Vec<(Type, bool)> = cols
        .iter()
        .enumerate()
        .map(|(k, &c)| (table.columns[c].ty, index.is_none() && table.is_last_key(k)))
        .collect();
    let mut range = Range { ns, parts, eq: Vec::new(), lo: None, hi: None };
    if p.keyword("all") {
        return Ok(range);
    }
    if !p.keyword("where") {
        return Err(p.err("expected `where ...`, or `all` to read the whole table"));
    }

    let key_names = || {
        let names: Vec<&str> = cols.iter().map(|&c| table.columns[c].name.as_str()).collect();
        names.join(", ")
    };
    let what = match index {
        Some(i) => format!("index `{}.{}` ({})", table.name, table.indexes[i].name, key_names()),
        None => format!("the key of `{}` ({})", table.name, key_names()),
    };

    let mut eq: Vec<Option<Operand>> = vec![None; cols.len()];
    let mut lo: Vec<Option<(Operand, bool)>> = vec![None; cols.len()];
    let mut hi: Vec<Option<(Operand, bool)>> = vec![None; cols.len()];
    loop {
        let name = p.ident("expected a column name")?;
        let c = column_of(table, &name)?;
        let Some(k) = cols.iter().position(|&x| x == c) else {
            return Err(Error::Invalid(format!(
                "`{name}` is not in {what}, so `where` cannot narrow the range with it; \
                 move it to `filter`, which tests every row of the range"
            )));
        };
        let ty = table.columns[c].ty;
        let dup = || Error::Invalid(format!("`{name}` is constrained twice in `where`"));
        if p.keyword("in") {
            let a = typed(raw_operand(p)?, ty, &name, params)?;
            p.need(&Tok::DotDot, "expected `..` in `in a..b`")?;
            let b = typed(raw_operand(p)?, ty, &name, params)?;
            if lo[k].is_some() || hi[k].is_some() {
                return Err(dup());
            }
            lo[k] = Some((a, true));
            hi[k] = Some((b, false));
        } else {
            let op = cmp_op(p).ok_or_else(|| p.err("expected =, <, <=, >, >= or `in`"))?;
            let v = typed(raw_operand(p)?, ty, &name, params)?;
            let slot = match op {
                CmpOp::Eq => {
                    if eq[k].is_some() {
                        return Err(dup());
                    }
                    eq[k] = Some(v);
                    None
                }
                CmpOp::Ne => {
                    return Err(Error::Invalid(format!(
                        "`{name} != ...` does not narrow a range; move it to `filter`"
                    )));
                }
                CmpOp::Gt => Some((&mut lo[k], (v, false))),
                CmpOp::Ge => Some((&mut lo[k], (v, true))),
                CmpOp::Lt => Some((&mut hi[k], (v, false))),
                CmpOp::Le => Some((&mut hi[k], (v, true))),
            };
            if let Some((slot, bound)) = slot {
                if slot.is_some() {
                    return Err(dup());
                }
                *slot = Some(bound);
            }
        }
        if !p.keyword("and") {
            break;
        }
    }

    // `fixed` leading parts are pinned by `=`; part `fixed`, if any, is the
    // only one that may carry bounds.
    let fixed = eq.iter().take_while(|e| e.is_some()).count();
    for k in 0..cols.len() {
        let name = &table.columns[cols[k]].name;
        let bounded = lo[k].is_some() || hi[k].is_some();
        if eq[k].is_some() && bounded {
            return Err(Error::Invalid(format!("`{name}` has both `=` and a bound")));
        }
        if (eq[k].is_some() || bounded) && k > fixed {
            let missing = &table.columns[cols[fixed]].name;
            return Err(Error::Invalid(format!(
                "{what} is ordered column by column, so `{name}` can only narrow the range once \
                 `{missing}` is fixed with `=`; fix it, or move `{name}` to `filter`"
            )));
        }
    }
    range.eq = eq.into_iter().take(fixed).flatten().collect();
    if fixed < cols.len() {
        range.lo = lo[fixed].take();
        range.hi = hi[fixed].take();
    }
    Ok(range)
}

fn expr(t: &Table, p: &mut Parser, params: &mut Params) -> Result<Filter> {
    let mut left = term(t, p, params)?;
    while p.keyword("or") {
        let right = term(t, p, params)?;
        left = Filter::Or(Box::new(left), Box::new(right));
    }
    Ok(left)
}

fn term(t: &Table, p: &mut Parser, params: &mut Params) -> Result<Filter> {
    let mut left = factor(t, p, params)?;
    while p.keyword("and") {
        let right = factor(t, p, params)?;
        left = Filter::And(Box::new(left), Box::new(right));
    }
    Ok(left)
}

fn factor(t: &Table, p: &mut Parser, params: &mut Params) -> Result<Filter> {
    if p.keyword("not") {
        return Ok(Filter::Not(Box::new(factor(t, p, params)?)));
    }
    if p.eat(&Tok::LParen) {
        let e = expr(t, p, params)?;
        p.need(&Tok::RParen, "expected `)`")?;
        return Ok(e);
    }
    if p.is_keyword("limit") {
        return Err(p.err("expected a condition before `limit`"));
    }
    let name = p.ident("expected a column name")?;
    let col = column_of(t, &name)?;
    let op = cmp_op(p).ok_or_else(|| p.err("expected =, !=, <, <=, > or >="))?;
    let rhs = typed(raw_operand(p)?, t.columns[col].ty, &name, params)?;
    Ok(Filter::Cmp { col, op, rhs })
}
