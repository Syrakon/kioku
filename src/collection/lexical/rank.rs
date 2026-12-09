//! Top-k BM25 documento a documento, con poda MaxScore
//! (Turtle y Flood, 1995; `diseno-vectorial.md` §13).
//!
//! Cada término de la consulta tiene una cota de lo que puede aportar a un
//! fragmento, `w·(k1 + 1)`, porque `tf / (tf + norma) < 1`. Con los
//! términos ordenados por cota, los primeros cuya suma no supera la
//! puntuación del k-ésimo resultado (`θ`) no pueden meter por sí solos a
//! nadie en el top-k: no se recorren, solo se consultan para los
//! candidatos que traen los demás. Saltar hasta un candidato no decodifica
//! los bloques intermedios: la clave de cada bloque es su último id.
//!
//! El resultado es el mismo que puntuar todas las apariciones: cada
//! puntuación se suma en el mismo orden (el de los términos), y solo se
//! descarta lo que no puede entrar. A igual puntuación gana la base que va
//! antes y luego el id menor; como los fragmentos se recorren en ese orden,
//! un empate con el k-ésimo nunca entra.

use core::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::vec::Vec;

use super::block::{self, Posting};
use super::{analyze, decode_term, meta_u64, B, K1, M_LEX_DOCS, M_LEX_TOKENS};
use crate::collection::records::*;
use crate::tree::Cursor;
use crate::tx::ReadTxn;
use crate::Result;

/// Holgura relativa de las cotas: cubre que las sumas de la poda no van en
/// el mismo orden que la puntuación final, y el redondeo de cada término.
const SLACK: f32 = 1e-5;

/// `true` si una cota no puede superar `theta`.
fn below(bound: f32, theta: Option<f32>) -> bool {
    theta.is_some_and(|t| bound * (1.0 + SLACK) <= t)
}

/// Aportación BM25 de una aparición. La misma expresión en todas partes:
/// las puntuaciones no dependen del camino.
fn score(p: &Posting, w: f32, avgdl: f32) -> f32 {
    let tf = p.tf as f32;
    let norm = K1 * (1.0 - B + B * p.dl as f32 / avgdl);
    w * tf * (K1 + 1.0) / (tf + norm)
}

/// Un resultado. Mayor es mejor: más puntuación y, a igualdad, base e id
/// menores.
#[derive(Clone, Copy, PartialEq)]
struct Entry {
    score: f32,
    base: usize,
    id: u64,
}

impl Eq for Entry {}

impl Ord for Entry {
    fn cmp(&self, o: &Self) -> Ordering {
        self.score.total_cmp(&o.score).then((o.base, o.id).cmp(&(self.base, self.id)))
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// Los k mejores, con el peor arriba.
struct Top {
    k: usize,
    heap: BinaryHeap<Reverse<Entry>>,
}

impl Top {
    /// Puntuación del k-ésimo, o `None` mientras no hay k.
    fn theta(&self) -> Option<f32> {
        if self.heap.len() < self.k { None } else { self.heap.peek().map(|e| e.0.score) }
    }

    fn push(&mut self, e: Entry) {
        if self.heap.len() < self.k {
            self.heap.push(Reverse(e));
        } else if self.heap.peek().is_some_and(|w| e > w.0) {
            self.heap.pop();
            self.heap.push(Reverse(e));
        }
    }
}

/// Las apariciones de un término en una base, bloque a bloque.
struct TermCur<'a, 'db> {
    /// Posición del término en la consulta: fija el orden de la suma.
    ix: usize,
    w: f32,
    cur: Cursor<'a, ReadTxn<'db>>,
    /// Bloque actual; vacío cuando se acabaron.
    buf: Vec<Posting>,
    pos: usize,
}

impl TermCur<'_, '_> {
    fn id(&self) -> Option<u64> {
        self.buf.get(self.pos).map(|p| p.id)
    }

    fn load_next(&mut self) -> Result<()> {
        self.pos = 0;
        match self.cur.next()? {
            Some((_, v)) => block::decode_into(&v, &mut self.buf),
            None => {
                self.buf.clear();
                Ok(())
            }
        }
    }

    fn advance(&mut self) -> Result<()> {
        self.pos += 1;
        if self.pos >= self.buf.len() && !self.buf.is_empty() {
            self.load_next()?;
        }
        Ok(())
    }

    /// Hasta la primera aparición con id ≥ `target`. Los bloques que acaban
    /// antes se saltan por su clave, sin decodificarlos.
    fn seek(&mut self, target: u64) -> Result<()> {
        if self.buf.last().is_some_and(|p| p.id >= target) {
            self.pos += self.buf[self.pos..].partition_point(|p| p.id < target);
            return Ok(());
        }
        while let Some((k, v)) = self.cur.next()? {
            if parse_posting_key(&k)?.1 >= target {
                block::decode_into(&v, &mut self.buf)?;
                self.pos = self.buf.partition_point(|p| p.id < target);
                return Ok(());
            }
        }
        self.buf.clear();
        self.pos = 0;
        Ok(())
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
    // Peso de cada término (idf por su frecuencia en la consulta), en el
    // orden de la consulta; los que no salen en ninguna base, fuera.
    let mut weights: Vec<(usize, &str, f32)> = Vec::new();
    for (j, (t, &qtf)) in q.terms.iter().enumerate() {
        if df[j] > 0 {
            let d = df[j] as f64;
            let idf = (1.0 + (n - d + 0.5) / (d + 0.5)).ln() as f32;
            weights.push((j, t.as_str(), idf * qtf as f32));
        }
    }
    // Por cota creciente: los primeros son los que se dejan de recorrer.
    weights.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)));
    let ub: Vec<f32> = weights.iter().map(|w| w.2 * (K1 + 1.0)).collect();
    let prefix: Vec<f32> = ub.iter().scan(0.0, |s, &u| {
        *s += u;
        Some(*s)
    }).collect();

    let mut top = Top { k, heap: BinaryHeap::with_capacity(k + 1) };
    let mut contrib = vec![0.0f32; q.terms.len()];
    for (base, r) in readers.iter().enumerate() {
        let mut terms = Vec::with_capacity(weights.len());
        for &(ix, t, w) in &weights {
            let mut c = TermCur { ix, w, cur: r.scan(NS_POSTINGS, &posting_key(t, 0), &posting_upper(t))?, buf: Vec::new(), pos: 0 };
            c.load_next()?;
            terms.push(c);
        }
        // `terms[first..]` son los esenciales: los que se recorren.
        let mut first = 0;
        loop {
            let theta = top.theta();
            while first < terms.len() && below(prefix[first], theta) {
                first += 1;
            }
            let Some(cand) = terms[first..].iter().filter_map(TermCur::id).min() else {
                break;
            };
            let mut partial = 0.0f32;
            for t in &mut terms[first..] {
                if t.id() == Some(cand) {
                    let c = score(&t.buf[t.pos], t.w, avgdl);
                    contrib[t.ix] = c;
                    partial += c;
                    t.advance()?;
                }
            }
            let mut pruned = false;
            for j in (0..first).rev() {
                if below(partial + prefix[j], theta) {
                    pruned = true;
                    break;
                }
                let t = &mut terms[j];
                t.seek(cand)?;
                if t.id() == Some(cand) {
                    let c = score(&t.buf[t.pos], t.w, avgdl);
                    contrib[t.ix] = c;
                    partial += c;
                }
            }
            if !pruned {
                // En el orden de la consulta, empezando en 0: la misma suma
                // que si se puntuara todo.
                let s = contrib.iter().fold(0.0f32, |a, &c| a + c);
                top.push(Entry { score: s, base, id: cand });
            }
            contrib.iter_mut().for_each(|c| *c = 0.0);
        }
    }

    let mut out: Vec<Entry> = top.heap.into_iter().map(|e| e.0).collect();
    out.sort_by(|a, b| b.cmp(a));
    Ok(out.into_iter().map(|e| (e.base, e.id, e.score)).collect())
}

/// Lo mismo puntuando todas las apariciones, sin poda: la referencia de
/// las pruebas.
#[cfg(test)]
pub(crate) fn ranked_exhaustive(readers: &[ReadTxn<'_>], query: &str, k: usize) -> Result<Vec<(usize, u64, f32)>> {
    use std::collections::HashMap;
    let q = analyze(query);
    if k == 0 || q.terms.is_empty() {
        return Ok(Vec::new());
    }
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
            let w = (1.0 + (n - d + 0.5) / (d + 0.5)).ln() as f32 * qtf as f32;
            let mut cur = r.scan(NS_POSTINGS, &posting_key(t, 0), &posting_upper(t))?;
            while let Some((_, v)) = cur.next()? {
                for p in block::decode(&v)? {
                    *scores.entry((i, p.id)).or_insert(0.0) += score(&p, w, avgdl);
                }
            }
        }
    }
    let mut out: Vec<(usize, u64, f32)> = scores.into_iter().map(|((i, id), s)| (i, id, s)).collect();
    out.sort_by(|a, b| b.2.total_cmp(&a.2).then((a.0, a.1).cmp(&(b.0, b.1))));
    out.truncate(k);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{ranked, ranked_exhaustive};
    use crate::collection::{Chunk, Collection, CollectionOpts, SourceRef};
    use crate::quant::Metric;
    use crate::storage::MemStorage;
    use std::string::String;
    use std::vec::Vec;

    /// Generador congruencial: textos reproducibles sin dependencias.
    fn next(s: &mut u64) -> u64 {
        *s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *s >> 33
    }

    /// Palabras con frecuencias de Zipf aproximadas: unas pocas comunes,
    /// muchas raras, y fragmentos de longitud variable.
    fn corpus(seed: u64, n: usize) -> Vec<String> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                let len = 3 + next(&mut s) % 40;
                (0..len)
                    .map(|_| {
                        let r = next(&mut s) % 1000 + 1;
                        std::format!("w{}", 2000 / r)
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    fn base(texts: &[String]) -> Collection {
        let o = CollectionOpts { lexical: true, ..CollectionOpts::new("m", 4, Metric::Cosine) };
        let c = Collection::create(std::boxed::Box::new(MemStorage::new()), o).unwrap();
        let e = [1.0f32, 0.5, 0.25, 0.125];
        // Varias fuentes, y un borrado, para bloques a medio llenar.
        for (s, part) in texts.chunks(150).enumerate() {
            let chunks: Vec<Chunk<'_>> = part.iter().map(|t| Chunk { embedding: &e, text: t, span: (0, 0) }).collect();
            let uri = std::format!("s{s}");
            c.insert(&SourceRef { uri: &uri, content_hash: [0; 32], indexed_at: 0 }, &chunks).unwrap();
        }
        c.delete_source("s1").unwrap();
        c
    }

    #[test]
    fn pruning_gives_the_exhaustive_result() {
        let bases = [base(&corpus(1, 700)), base(&corpus(2, 300)), base(&corpus(3, 1))];
        let readers: Vec<_> = bases.iter().map(|b| b.db.begin_read()).collect();
        let queries = ["w2", "w2 w3", "w1 w2000 w7", "w40 w40 w2 w9", "w5 w66 w100 w2 w1 w13", "w999999", "w2000 w1000"];
        for q in queries {
            for k in [1, 3, 8, 20, 100, 5000] {
                for n in 1..=3 {
                    let a = ranked(&readers[..n], q, k).unwrap();
                    let b = ranked_exhaustive(&readers[..n], q, k).unwrap();
                    assert_eq!(a, b, "{q} k={k} bases={n}");
                }
            }
        }
    }
}
