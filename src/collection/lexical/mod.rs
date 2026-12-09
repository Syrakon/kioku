//! Búsqueda léxica BM25 en la misma base que los vectores (esquema 3,
//! `diseno-vectorial.md` §13).
//!
//! Se activa al crear la colección con `CollectionOpts::lexical`. Desde
//! entonces cada escritura mantiene el índice invertido **en la misma
//! transacción** que los vectores, así que un lector nunca ve uno sin el
//! otro. Se indexa `Chunk::text`, el mismo texto que guarda PAYLOAD; al
//! borrar, los términos se recalculan desde ese texto.
//!
//! Disposición:
//!
//! - TERMS: término → `[df][último id]`. `df` es el número de fragmentos con
//!   el término; el último id apunta al bloque al que se anexa.
//! - POSTINGS: `término ++ 0x00 ++ último id del bloque` → bloque de hasta
//!   128 apariciones (`block.rs`). Los ids solo crecen, así que insertar
//!   anexa al último bloque de cada término. Borrar deja bloques a medio
//!   llenar, que no se fusionan.
//! - META: `lex_docs` (fragmentos indexados) y `lex_tokens` (suma de sus
//!   longitudes), para la longitud media de BM25.

mod block;
mod porter;
mod tokenize;

use std::collections::{BTreeMap, HashMap};
use std::string::String;
use std::vec::Vec;

use super::records::*;
use super::{meta_u64, Collection, Hit};
use crate::tx::{ReadTxn, WriteTxn};
use crate::{Error, Result};
pub(crate) use block::Posting;
use block::BLOCK_MAX;
pub use tokenize::{tokens, MAX_TERM};

pub(crate) const M_LEX_DOCS: &[u8] = b"lex_docs";
pub(crate) const M_LEX_TOKENS: &[u8] = b"lex_tokens";

/// Parámetros de BM25, los habituales (Robertson; los de Lucene).
const K1: f32 = 1.2;
const B: f32 = 0.75;

/// Términos distintos de un texto con su frecuencia, y su longitud en
/// términos.
pub(crate) struct Analyzed {
    pub terms: BTreeMap<String, u32>,
    pub len: u32,
}

pub(crate) fn analyze(text: &str) -> Analyzed {
    let toks = tokens(text);
    let len = u32::try_from(toks.len()).unwrap_or(u32::MAX);
    let mut terms: BTreeMap<String, u32> = BTreeMap::new();
    for t in toks {
        let n = terms.entry(t).or_insert(0);
        *n = n.saturating_add(1);
    }
    Analyzed { terms, len }
}

/// Cambios pendientes del índice léxico dentro de una transacción. Se
/// acumulan por término para tocar cada bloque una sola vez aunque una
/// fuente tenga cientos de fragmentos.
#[derive(Default)]
pub(crate) struct Delta {
    add: BTreeMap<String, Vec<Posting>>,
    remove: BTreeMap<String, Vec<u64>>,
    docs: i64,
    tokens: i64,
}

impl Delta {
    /// Un fragmento nuevo. Hay que añadirlos en orden de id.
    pub(crate) fn add(&mut self, id: u64, a: &Analyzed) {
        for (t, &tf) in &a.terms {
            self.add.entry(t.clone()).or_default().push(Posting { id, tf, dl: a.len });
        }
        self.docs += 1;
        self.tokens += i64::from(a.len);
    }

    pub(crate) fn remove(&mut self, id: u64, text: &str) {
        let a = analyze(text);
        for t in a.terms.into_keys() {
            self.remove.entry(t).or_default().push(id);
        }
        self.docs -= 1;
        self.tokens -= i64::from(a.len);
    }

    /// Escribe los cambios: primero las bajas y luego las altas, que
    /// siempre llevan ids mayores que todo lo que hay.
    pub(crate) fn apply(self, tx: &mut WriteTxn<'_>) -> Result<()> {
        if self.docs == 0 && self.add.is_empty() && self.remove.is_empty() {
            return Ok(());
        }
        for (term, mut ids) in self.remove {
            ids.sort_unstable();
            remove_term(tx, &term, &ids)?;
        }
        for (term, posts) in self.add {
            add_term(tx, &term, &posts)?;
        }
        for (key, d) in [(M_LEX_DOCS, self.docs), (M_LEX_TOKENS, self.tokens)] {
            let v = meta_u64(tx.get(NS_META, key)?)?;
            let v = v.checked_add_signed(d).ok_or(Error::CorruptRecord { ns: NS_META })?;
            tx.put(NS_META, key, &v.to_le_bytes())?;
        }
        Ok(())
    }
}

fn corrupt(ns: u8) -> Error {
    Error::CorruptRecord { ns }
}

fn write_block(tx: &mut WriteTxn<'_>, term: &str, block: &[Posting]) -> Result<()> {
    let last = block.last().ok_or(corrupt(NS_POSTINGS))?.id;
    tx.put(NS_POSTINGS, &posting_key(term, last), &block::encode(block))
}

/// Anexa `posts` (ids crecientes, todos mayores que los del término) al
/// último bloque del término, y abre bloques nuevos al llenarse.
fn add_term(tx: &mut WriteTxn<'_>, term: &str, posts: &[Posting]) -> Result<()> {
    let Some(newest) = posts.last() else {
        return Ok(());
    };
    let (mut df, mut block) = match tx.get(NS_TERMS, term.as_bytes())? {
        None => (0u32, Vec::new()),
        Some(v) => {
            let (df, last) = decode_term(&v)?;
            if posts[0].id <= last {
                return Err(corrupt(NS_TERMS));
            }
            let key = posting_key(term, last);
            let b = block::decode(&tx.get(NS_POSTINGS, &key)?.ok_or(corrupt(NS_POSTINGS))?)?;
            if b.len() < BLOCK_MAX {
                // Cambia de clave: la clave lleva el último id del bloque.
                tx.delete(NS_POSTINGS, &key)?;
                (df, b)
            } else {
                (df, Vec::new())
            }
        }
    };
    for p in posts {
        block.push(*p);
        if block.len() == BLOCK_MAX {
            write_block(tx, term, &block)?;
            block.clear();
        }
    }
    if !block.is_empty() {
        write_block(tx, term, &block)?;
    }
    df = df.checked_add(u32::try_from(posts.len()).map_err(|_| Error::Full)?).ok_or(Error::Full)?;
    tx.put(NS_TERMS, term.as_bytes(), &encode_term(df, newest.id))
}

/// Quita `ids` (ordenados, todos presentes) de las apariciones del término.
fn remove_term(tx: &mut WriteTxn<'_>, term: &str, ids: &[u64]) -> Result<()> {
    let (df, mut last) = decode_term(&tx.get(NS_TERMS, term.as_bytes())?.ok_or(corrupt(NS_TERMS))?)?;
    let mut removed = 0u32;
    let mut lost_last = false;
    let mut i = 0;
    while let Some(&first) = ids.get(i) {
        // El bloque que contiene `first` es el primero cuyo último id es ≥.
        let (key, val) = {
            let mut cur = tx.scan(NS_POSTINGS, &posting_key(term, first), &posting_upper(term))?;
            cur.next()?.ok_or(corrupt(NS_POSTINGS))?
        };
        let (_, block_last) = parse_posting_key(&key)?;
        let mut b = block::decode(&val)?;
        if b.last().map(|p| p.id) != Some(block_last) {
            return Err(corrupt(NS_POSTINGS));
        }
        while let Some(&id) = ids.get(i).filter(|&&id| id <= block_last) {
            let at = b.binary_search_by_key(&id, |p| p.id).map_err(|_| corrupt(NS_POSTINGS))?;
            b.remove(at);
            removed += 1;
            i += 1;
        }
        tx.delete(NS_POSTINGS, &key)?;
        if !b.is_empty() {
            write_block(tx, term, &b)?;
        }
        if block_last == last {
            match b.last() {
                Some(p) => last = p.id,
                None => lost_last = true,
            }
        }
    }
    let df = df.checked_sub(removed).ok_or(corrupt(NS_TERMS))?;
    if df == 0 {
        tx.delete(NS_TERMS, term.as_bytes())?;
        return Ok(());
    }
    if lost_last {
        // Se vació el último bloque: el nuevo último es el de mayor clave.
        let mut cur = tx.scan(NS_POSTINGS, &posting_key(term, 0), &posting_upper(term))?;
        let mut newest = None;
        while let Some((k, _)) = cur.next()? {
            newest = Some(parse_posting_key(&k)?.1);
        }
        last = newest.ok_or(corrupt(NS_TERMS))?;
    }
    tx.put(NS_TERMS, term.as_bytes(), &encode_term(df, last))
}

impl Collection {
    /// Búsqueda léxica en esta base sola. Igual que [`search_text`] con una
    /// base.
    pub fn search_text(&self, query: &str, k: usize) -> Result<Vec<Hit>> {
        search_text(&[self], query, k)
    }
}

/// Busca `query` con BM25 en varias bases y mezcla por puntuación.
///
/// Las estadísticas del corpus (número de fragmentos, longitud media y en
/// cuántos fragmentos sale cada término) se suman entre todas las bases, así
/// que las puntuaciones son comparables entre ellas, como si fueran una
/// sola. Solo se devuelven fragmentos que contienen al menos un término de
/// la consulta; vacío si ninguno. No hay umbral: BM25 no tiene una escala
/// absoluta.
///
/// Todas las bases tienen que tener el índice léxico (`LexicalDisabled` si
/// no). No hace falta que compartan modelo de embedding.
pub fn search_text(bases: &[&Collection], query: &str, k: usize) -> Result<Vec<Hit>> {
    check_lexical(bases)?;
    if bases.is_empty() || k == 0 {
        return Ok(Vec::new());
    }
    let stamp = super::budget::tick();
    let _in_use: Vec<_> = bases.iter().filter_map(|b| b.enter_budget(stamp)).collect();
    let readers: Vec<_> = bases.iter().map(|b| b.db.begin_read()).collect();
    ranked(&readers, query, k)?.into_iter().map(|(i, id, s)| bases[i].hit(&readers[i], i, id, s)).collect()
}

/// `LexicalDisabled` si alguna base no tiene índice léxico.
pub(crate) fn check_lexical(bases: &[&Collection]) -> Result<()> {
    match bases.iter().position(|b| !b.info.lexical) {
        Some(i) => Err(Error::LexicalDisabled { base: i as u32 }),
        None => Ok(()),
    }
}

/// El top-k BM25 del conjunto como `(base, id, puntuación)`, de mayor a
/// menor. Una `ReadTxn` por base, todas con índice léxico; sin leer PAYLOAD
/// ni SOURCES.
pub(crate) fn ranked(readers: &[ReadTxn<'_>], query: &str, k: usize) -> Result<Vec<(usize, u64, f32)>> {
    let q = analyze(query);
    if k == 0 || q.terms.is_empty() {
        return Ok(Vec::new());
    }

    // Estadísticas del conjunto.
    let (mut docs, mut toks) = (0u64, 0u64);
    let mut df: Vec<u64> = vec![0; q.terms.len()];
    for r in readers {
        docs += meta_u64(r.get(NS_META, M_LEX_DOCS)?)?;
        toks += meta_u64(r.get(NS_META, M_LEX_TOKENS)?)?;
        for (j, t) in q.terms.keys().enumerate() {
            if let Some(v) = r.get(NS_TERMS, t.as_bytes())? {
                df[j] += u64::from(decode_term(&v)?.0);
            }
        }
    }
    if docs == 0 {
        return Ok(Vec::new());
    }
    let avgdl = (toks as f64 / docs as f64).max(1.0) as f32;
    let n = docs as f64;

    let mut scores: HashMap<(usize, u64), f32> = HashMap::new();
    for (i, r) in readers.iter().enumerate() {
        for (j, (t, &qtf)) in q.terms.iter().enumerate() {
            if df[j] == 0 {
                continue;
            }
            let d = df[j] as f64;
            let idf = (1.0 + (n - d + 0.5) / (d + 0.5)).ln() as f32;
            let w = idf * qtf as f32;
            let mut cur = r.scan(NS_POSTINGS, &posting_key(t, 0), &posting_upper(t))?;
            while let Some((_, v)) = cur.next()? {
                for p in block::decode(&v)? {
                    let tf = p.tf as f32;
                    let norm = K1 * (1.0 - B + B * p.dl as f32 / avgdl);
                    *scores.entry((i, p.id)).or_insert(0.0) += w * tf * (K1 + 1.0) / (tf + norm);
                }
            }
        }
    }

    let mut ranked: Vec<(usize, u64, f32)> = scores.into_iter().map(|((i, id), s)| (i, id, s)).collect();
    // A igual puntuación, la base que va antes y luego el id menor: el
    // resultado no depende del orden de un `HashMap`.
    ranked.sort_by(|a, b| b.2.total_cmp(&a.2).then((a.0, a.1).cmp(&(b.0, b.1))));
    ranked.truncate(k);
    Ok(ranked)
}

/// Para `check`: el índice léxico que tendría que haber según los PAYLOAD,
/// frente al que hay. `true` si coinciden exactamente.
pub(crate) fn check(r: &crate::tx::ReadTxn<'_>, texts: &BTreeMap<u64, String>) -> Result<bool> {
    let mut want: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
    let mut tokens_sum = 0u64;
    for (&id, text) in texts {
        let a = analyze(text);
        tokens_sum += u64::from(a.len);
        for (t, tf) in a.terms {
            want.entry(t).or_default().push(Posting { id, tf, dl: a.len });
        }
    }
    if meta_u64(r.get(NS_META, M_LEX_DOCS)?)? != texts.len() as u64 || meta_u64(r.get(NS_META, M_LEX_TOKENS)?)? != tokens_sum {
        return Ok(false);
    }

    // POSTINGS, reagrupado por término; cada bloque bajo la clave de su
    // último id y en orden.
    let mut have: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
    let mut cur = r.scan(NS_POSTINGS, &[], &upper(MAX_TERM + 9))?;
    while let Some((k, v)) = cur.next()? {
        let (term, last) = parse_posting_key(&k)?;
        let b = block::decode(&v)?;
        if b.last().map(|p| p.id) != Some(last) {
            return Ok(false);
        }
        have.entry(term.into()).or_default().extend(b);
    }
    if have != want {
        return Ok(false);
    }

    // TERMS: uno por término, con su df y el último id.
    let mut n = 0usize;
    let mut cur = r.scan(NS_TERMS, &[], &upper(MAX_TERM))?;
    while let Some((k, v)) = cur.next()? {
        let (df, last) = decode_term(&v)?;
        let term = core::str::from_utf8(&k).map_err(|_| corrupt(NS_TERMS))?;
        match want.get(term) {
            Some(p) if p.len() as u64 == u64::from(df) && p.last().map(|x| x.id) == Some(last) => n += 1,
            _ => return Ok(false),
        }
    }
    Ok(n == want.len())
}
