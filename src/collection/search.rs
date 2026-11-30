//! Búsqueda (`diseno-vectorial.md` §7), índice plano.
//!
//! Por base, con una sola `ReadTxn` (una instantánea):
//!
//! 1. **Escaneo RaBitQ.** Cada código da una estimación `est` y una cota
//!    `b` (ε₀ = [`RERANK_EPS`]). Se lleva la k-ésima mayor cota inferior
//!    `est − b` vista hasta ahora, `τ`; un código cuya cota superior
//!    `est + b` no llega a `τ` no puede estar en el top-k y no se guarda.
//! 2. **Re-rank int8**, por orden de cota superior. En cuanto la siguiente
//!    cota superior queda por debajo de la k-ésima puntuación exacta ya
//!    calculada, ningún candidato restante puede entrar y se para. El número
//!    de lecturas de VECS lo decide la cota, no una constante.
//! 3. **Umbral** sobre la puntuación final, y lectura de PAYLOAD y SOURCES
//!    solo para los k que quedan.
//!
//! Sin re-rank, la puntuación es la estimación y el paso 2 no existe.
//!
//! La búsqueda sobre varias bases no es una instantánea atómica del
//! conjunto: cada base se lee con su propia transacción.

use std::vec::Vec;

use super::records::*;
use super::{Collection, Hit, SearchOpts};
use crate::quant::rabitq::{Code, Query};
use crate::quant::{int8::Int8, Metric};
use crate::tx::ReadTxn;
use crate::{Error, Result};

/// ε₀ de la cota usada para podar candidatos. Con 3 la cota se cumple en
/// más del 99,5 % de los pares (`quant::rabitq::EPSILON0`); con el 1,9 por
/// defecto, en ~94 %, y la poda perdería vecinos de verdad.
pub const RERANK_EPS: f32 = 3.0;

/// Los `k` valores más altos vistos, ordenados de mayor a menor.
struct TopK {
    k: usize,
    v: Vec<f32>,
}

impl TopK {
    fn new(k: usize) -> Self {
        Self { k, v: Vec::with_capacity(k + 1) }
    }

    fn push(&mut self, x: f32) {
        if self.v.len() == self.k && self.v.last().is_some_and(|&m| x <= m) {
            return;
        }
        let pos = self.v.partition_point(|&y| y >= x);
        self.v.insert(pos, x);
        self.v.truncate(self.k);
    }

    /// El k-ésimo, o −∞ si aún no hay k.
    fn kth(&self) -> f32 {
        if self.v.len() < self.k { f32::NEG_INFINITY } else { self.v[self.k - 1] }
    }
}

struct Candidate {
    id: u64,
    est: f32,
    bound: f32,
}

impl Collection {
    /// Búsqueda en esta base sola. Igual que [`search`] con una base.
    pub fn search(&self, query: &[f32], opts: &SearchOpts) -> Result<Vec<Hit>> {
        search(&[self], query, opts)
    }

    /// Top-k `(id, puntuación)` de esta base para una consulta ya
    /// preparada (rotada y, con coseno, normalizada), sin umbral.
    fn top_ids(&self, r: &ReadTxn<'_>, qv: &[f32], q: &Query, k: usize) -> Result<Vec<(u64, f32)>> {
        let dim = self.info.dim as usize;
        let l2 = self.info.metric == Metric::L2;
        // Para L2 la puntuación es −‖v−q‖² = 2⟨r,q⟩ − ‖r‖² − ‖q‖²: la cota
        // del producto escalar se dobla.
        let bound_scale = if l2 { 2.0 } else { 1.0 };
        let score_of = |c: &Code<'_>| if l2 { -q.estimate_l2(c) } else { q.estimate(c) };

        let mut lower = TopK::new(k);
        let mut cands: Vec<Candidate> = Vec::new();
        let mut cur = r.scan(NS_CODES, &[], &upper(10))?;
        while let Some((key, val)) = cur.next()? {
            let (_, id) = parse_code_key(&key)?;
            let code = Code::parse(&val, dim)?;
            let est = score_of(&code);
            if !self.info.rerank {
                cands.push(Candidate { id, est, bound: 0.0 });
                continue;
            }
            let bound = bound_scale * q.error_bound_eps(&code, RERANK_EPS);
            lower.push(est - bound);
            if est + bound >= lower.kth() {
                cands.push(Candidate { id, est, bound });
            }
        }

        if !self.info.rerank {
            cands.sort_by(|a, b| b.est.total_cmp(&a.est));
            cands.truncate(k);
            return Ok(cands.into_iter().map(|c| (c.id, c.est)).collect());
        }

        let tau = lower.kth();
        cands.retain(|c| c.est + c.bound >= tau);
        cands.sort_by(|a, b| (b.est + b.bound).total_cmp(&(a.est + a.bound)));

        let q_norm_sq = crate::quant::dot(qv, qv);
        let int8_len = self.int8_len();
        let mut exact = TopK::new(k);
        let mut scored: Vec<(u64, f32)> = Vec::new();
        for c in &cands {
            if c.est + c.bound < exact.kth() {
                break;
            }
            let vec = r.get(NS_VECS, &id_key(c.id))?.ok_or(Error::CorruptRecord { ns: NS_VECS })?;
            let (_, bytes) = decode_vec(&vec, int8_len)?;
            let v = Int8::parse(bytes, qv.len())?;
            let s = if l2 { -v.l2_sq(qv, q_norm_sq) } else { v.dot(qv) };
            exact.push(s);
            scored.push((c.id, s));
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored.truncate(k);
        Ok(scored)
    }

    fn hit(&self, r: &ReadTxn<'_>, base: usize, id: u64, score: f32) -> Result<Hit> {
        let p = r.get(NS_PAYLOAD, &id_key(id))?.ok_or(Error::CorruptRecord { ns: NS_PAYLOAD })?;
        let p = decode_payload(&p)?;
        let s = r.get(NS_SOURCES, &source_key(p.source))?.ok_or(Error::CorruptRecord { ns: NS_SOURCES })?;
        let s = decode_source(&s)?;
        Ok(Hit {
            base,
            id,
            score,
            uri: s.uri,
            chunk: p.chunk,
            span: p.span,
            text: p.text,
            content_hash: s.content_hash,
            indexed_at: s.indexed_at,
        })
    }
}

/// Busca en varias bases a la vez y mezcla por puntuación.
///
/// Todas tienen que compartir modelo, dimensión y métrica (`ModelMismatch`
/// si no): sus puntuaciones solo son comparables entonces. El umbral se
/// aplica por base —`opts.min_score`, o el de cada base si es `None`— antes
/// de mezclar. Vacío significa «nada supera el umbral».
pub fn search(bases: &[&Collection], query: &[f32], opts: &SearchOpts) -> Result<Vec<Hit>> {
    let Some(first) = bases.first() else {
        return Ok(Vec::new());
    };
    for (i, b) in bases.iter().enumerate().skip(1) {
        let (x, y) = (&first.info, &b.info);
        if x.model != y.model || x.dim != y.dim || x.metric != y.metric {
            return Err(Error::ModelMismatch { a: 0, b: i as u32 });
        }
    }
    if opts.k == 0 {
        return Ok(Vec::new());
    }

    // Con la misma semilla (la de por defecto), la consulta se prepara una
    // sola vez para todas las bases.
    let mut prepared: Option<(u64, Vec<f32>, Query)> = None;
    let mut hits = Vec::new();
    for (i, base) in bases.iter().enumerate() {
        if prepared.as_ref().is_none_or(|(seed, _, _)| *seed != base.info.seed) {
            let qv = base.prepare(query)?;
            let norm_sq = crate::quant::norm_sq_f64(&qv);
            let q = Query::from_rotated(qv.clone(), norm_sq);
            prepared = Some((base.info.seed, qv, q));
        }
        let Some((_, qv, q)) = prepared.as_ref() else {
            continue;
        };
        let min = match opts.min_score {
            Some(m) => Some(m),
            None => base.default_min_score()?,
        };
        let r = base.db.begin_read();
        for (id, score) in base.top_ids(&r, qv, q, opts.k)? {
            if min.is_some_and(|m| score < m) {
                continue;
            }
            hits.push(base.hit(&r, i, id, score)?);
        }
    }
    // Orden estable: a igual puntuación, gana la base que va antes en la
    // lista, y dentro de una base, el orden de `top_ids`.
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits.truncate(opts.k);
    Ok(hits)
}
