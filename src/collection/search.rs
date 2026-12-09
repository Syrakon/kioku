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

use super::hot::{self, List, Vecs};
use super::ivf::{default_nprobe, Centroids};
use super::records::*;
use super::{meta_u32, Collection, Hit, SearchOpts, M_NLIST};
use crate::quant::padded_dim;
use crate::quant::rabitq::{pack_block, Code, Query, BLOCK};
use crate::profile::{self, Clock, Count, Phase};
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

/// Un tramo de CODES a recorrer: una lista IVF, o todo el espacio con
/// índice plano. `query` es la consulta propia del tramo (L2 sobre `q − c`);
/// `None` usa la general y suma `add` (`⟨c, q⟩` en producto escalar).
struct Segment {
    /// Lista IVF, o [`hot::FLAT`]: la clave del tramo en el índice en RAM.
    key: u32,
    from: Vec<u8>,
    to: Vec<u8>,
    query: Option<Query>,
    add: f32,
}

struct Candidate {
    id: u64,
    est: f32,
    bound: f32,
}

/// Lee del árbol los códigos de un tramo, para el índice en RAM. Valida
/// cada clave y la longitud de cada código aquí, una vez, al cargar.
fn load_list(r: &ReadTxn<'_>, seg: &Segment, dim: usize) -> Result<List> {
    let mut list = List { ids: Vec::new(), blocks: Vec::new(), factors: Vec::new() };
    let mut bits: Vec<u8> = Vec::new();
    r.scan(NS_CODES, &seg.from, &seg.to)?.for_each(|key, val| {
        let (_, id) = parse_code_key(key)?;
        let code = Code::parse(val, dim)?;
        list.ids.push(id);
        bits.extend_from_slice(code.bit_bytes());
        list.factors.push(code.factors());
        Ok(())
    })?;
    let stride = padded_dim(dim) / 8;
    for group in bits.chunks(stride * BLOCK) {
        let codes: Vec<&[u8]> = group.chunks_exact(stride).collect();
        pack_block(&codes, stride, &mut list.blocks);
    }
    Ok(list)
}

/// Lee VECS entero, en orden de id, para el re-rank en RAM. Valida la
/// clave y la longitud de cada vector aquí, una vez.
fn load_vecs(r: &ReadTxn<'_>, len: usize) -> Result<Vecs> {
    let mut v = Vecs { ids: Vec::new(), data: Vec::new(), len };
    r.scan(NS_VECS, &[], &upper(8))?.for_each(|key, val| {
        v.ids.push(parse_id_key(key, NS_VECS)?);
        v.data.extend_from_slice(decode_vec(val, len)?);
        Ok(())
    })?;
    Ok(v)
}

impl Collection {
    /// Búsqueda en esta base sola. Igual que [`search`] con una base.
    pub fn search(&self, query: &[f32], opts: &SearchOpts) -> Result<Vec<Hit>> {
        search(&[self], query, opts)
    }

    /// Top-k `(id, puntuación)` de esta base para una consulta ya
    /// preparada (rotada y, con coseno, normalizada), sin umbral. De `opts`
    /// usa `k` y `nprobe`.
    ///
    /// `max_rerank` corta el re-rank tras ese número de candidatos aunque la
    /// cota no lo haya parado: más rápido y con algo menos de recall.
    ///
    /// Con IVF se recorren solo las `nprobe` listas más prometedoras. Cada
    /// código guarda su residuo respecto al centroide `c` de su lista, así
    /// que la estimación se corrige por lista: en producto escalar y coseno
    /// se suma `⟨c, q⟩`; en L2 se prepara la consulta sobre `q − c`.
    fn top_ids(
        &self,
        r: &ReadTxn<'_>,
        qv: &[f32],
        q: &Query,
        opts: &SearchOpts,
        max_rerank: Option<usize>,
        clk: &mut Clock,
    ) -> Result<Vec<(u64, f32)>> {
        let (k, nprobe) = (opts.k, opts.nprobe);
        let dim = self.info.dim as usize;
        let l2 = self.info.metric == Metric::L2;
        // Para L2 la puntuación es −‖v−q‖² = 2⟨r,q⟩ − ‖r‖² − ‖q‖²: la cota
        // del producto escalar se dobla.
        let bound_scale = if l2 { 2.0 } else { 1.0 };

        let nlist = meta_u32(r.get(NS_META, M_NLIST)?)?;
        let mut segments: Vec<Segment> = Vec::new();
        if nlist == 0 {
            segments.push(Segment { key: hot::FLAT, from: Vec::new(), to: upper(10), query: None, add: 0.0 });
        } else {
            let cs = self.hot.centroids(r.txn_id(), || {
                Centroids::from_cursor(r.scan(NS_CENTROIDS, &[], &upper(2))?, qv.len(), nlist)
            })?;
            let nprobe = nprobe.unwrap_or_else(|| default_nprobe(nlist)).clamp(1, nlist);
            for l in cs.probe(qv, self.info.metric, nprobe as usize) {
                let c = cs.get(usize::from(l));
                let key = u32::from(l);
                let from = l.to_be_bytes().to_vec();
                let to = (l + 1).to_be_bytes().to_vec();
                if l2 {
                    let shifted: Vec<f32> = qv.iter().zip(c).map(|(x, y)| x - y).collect();
                    let norm = crate::quant::norm_sq_f64(&shifted);
                    segments.push(Segment { key, from, to, query: Some(Query::from_rotated(shifted, norm)), add: 0.0 });
                } else {
                    segments.push(Segment { key, from, to, query: None, add: crate::quant::dot(c, qv) });
                }
            }
        }

        clk.lap(Phase::Probe);

        let mut lower = TopK::new(k);
        let mut cands: Vec<Candidate> = Vec::new();
        let mut codes = 0u64;
        for seg in &segments {
            let q = seg.query.as_ref().unwrap_or(q);
            let add = seg.add;
            let list = self.hot.list(r.txn_id(), seg.key, || load_list(r, seg, dim))?;
            clk.lap(Phase::Cursor);
            codes += list.ids.len() as u64;
            let stride = padded_dim(dim) / 8;
            // Por bloques de 32 códigos traspuestos (FastScan): una búsqueda
            // en registro por byte del código sirve para los 32.
            let blocks = list.blocks.chunks_exact(stride * BLOCK);
            for ((ids, fs), block) in list.ids.chunks(BLOCK).zip(list.factors.chunks(BLOCK)).zip(blocks) {
                let est = if l2 { q.estimate_l2_block(block, fs).map(|e| -e) } else { q.estimate_block(block, fs).map(|e| e + add) };
                if !self.info.rerank {
                    for (&id, est) in ids.iter().zip(est) {
                        cands.push(Candidate { id, est, bound: 0.0 });
                    }
                    continue;
                }
                let mut bound = [0.0f32; BLOCK];
                for (b, f) in bound.iter_mut().zip(fs) {
                    *b = bound_scale * q.error_bound_scan(f, RERANK_EPS);
                }
                // Casi ningún código cambia nada: con `lower` lleno, uno cuya
                // cota inferior no pasa de `τ` no entra en `lower`
                // (`TopK::push` lo descarta), y si además su cota superior
                // queda por debajo de `τ`, tampoco es candidato. `τ` solo
                // sube al avanzar, así que un código tranquilo con el `τ` de
                // ahora lo sigue estando con el de más adelante: basta con
                // recorrer, en orden, los que no lo son. Una cota inferior
                // NaN no es comparable, y `TopK::push` sí la guarda: cuenta
                // como no tranquilo.
                let tau = lower.kth();
                let mut busy = 0u32;
                for (i, (&e, &b)) in est.iter().zip(&bound).enumerate().take(ids.len()) {
                    let enters = (e - b).partial_cmp(&tau).is_none_or(|o| o.is_gt());
                    busy |= u32::from(enters | (e + b >= tau)) << i;
                }
                while busy != 0 {
                    let i = busy.trailing_zeros() as usize;
                    busy &= busy - 1;
                    let (est, bound) = (est[i], bound[i]);
                    lower.push(est - bound);
                    if est + bound >= lower.kth() {
                        cands.push(Candidate { id: ids[i], est, bound });
                    }
                }
            }
            clk.lap(Phase::Estimate);
        }
        profile::count(Count::Codes, codes);

        if !self.info.rerank {
            cands.sort_by(|a, b| b.est.total_cmp(&a.est));
            cands.truncate(k);
            clk.lap(Phase::Select);
            return Ok(cands.into_iter().map(|c| (c.id, c.est)).collect());
        }

        let tau = lower.kth();
        cands.retain(|c| c.est + c.bound >= tau);
        // Sin estabilidad, que cuesta memoria auxiliar y tiempo: el id
        // desempata, así que el orden sigue siendo total y reproducible.
        cands.sort_unstable_by(|a, b| (b.est + b.bound).total_cmp(&(a.est + a.bound)).then(a.id.cmp(&b.id)));
        profile::count(Count::Candidates, cands.len() as u64);
        clk.lap(Phase::Select);

        let q_norm_sq = crate::quant::dot(qv, qv);
        let int8_len = self.int8_len();
        let mut exact = TopK::new(k);
        let mut scored: Vec<(u64, f32)> = Vec::new();
        let vecs = self.hot.vecs(r.txn_id(), || load_vecs(r, int8_len))?;
        for c in cands.iter().take(max_rerank.unwrap_or(usize::MAX)) {
            if c.est + c.bound < exact.kth() {
                break;
            }
            let bytes = vecs.get(c.id).ok_or(Error::CorruptRecord { ns: NS_VECS })?;
            let v = Int8::parse(bytes, qv.len())?;
            clk.lap(Phase::RerankRead);
            let s = if l2 { -v.l2_sq(qv, q_norm_sq) } else { v.dot(qv) };
            exact.push(s);
            scored.push((c.id, s));
            clk.lap(Phase::RerankScore);
        }
        profile::count(Count::Reranked, scored.len() as u64);
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored.truncate(k);
        clk.lap(Phase::Select);
        Ok(scored)
    }

    pub(crate) fn hit(&self, r: &ReadTxn<'_>, base: usize, id: u64, score: f32) -> Result<Hit> {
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
    check_models(bases)?;
    if bases.is_empty() || opts.k == 0 {
        return Ok(Vec::new());
    }
    profile::count(Count::Searches, 1);
    // Una sola marca para todas las bases: ninguna de las que usa esta
    // búsqueda puede vaciar a otra de ellas al terminar (`budget.rs`).
    let stamp = super::budget::tick();
    let _in_use: Vec<_> = bases.iter().filter_map(|b| b.enter_budget(stamp)).collect();
    let mut clk = Clock::start();
    let readers: Vec<_> = bases.iter().map(|b| b.db.begin_read()).collect();
    let ranked = ranked(bases, &readers, query, opts, None, &mut clk)?;
    let mut hits = Vec::with_capacity(ranked.len());
    for (i, id, score) in ranked {
        hits.push(bases[i].hit(&readers[i], i, id, score)?);
    }
    profile::count(Count::Hits, hits.len() as u64);
    clk.lap(Phase::Hits);
    Ok(hits)
}

/// `ModelMismatch` si las bases no comparten modelo, dimensión y métrica.
pub(crate) fn check_models(bases: &[&Collection]) -> Result<()> {
    let Some(first) = bases.first() else {
        return Ok(());
    };
    for (i, b) in bases.iter().enumerate().skip(1) {
        let (x, y) = (&first.info, &b.info);
        if x.model != y.model || x.dim != y.dim || x.metric != y.metric {
            return Err(Error::ModelMismatch { a: 0, b: i as u32 });
        }
    }
    Ok(())
}

/// El top-k vectorial del conjunto como `(base, id, puntuación)`, de mayor
/// a menor, con el umbral de cada base aplicado. Una `ReadTxn` por base en
/// `readers`, en el mismo orden; sin leer PAYLOAD ni SOURCES. `max_rerank`,
/// como en `top_ids`, por base.
pub(crate) fn ranked(
    bases: &[&Collection],
    readers: &[ReadTxn<'_>],
    query: &[f32],
    opts: &SearchOpts,
    max_rerank: Option<usize>,
    clk: &mut Clock,
) -> Result<Vec<(usize, u64, f32)>> {
    // Con la misma semilla (la de por defecto), la consulta se prepara una
    // sola vez para todas las bases.
    let mut prepared: Option<(u64, Vec<f32>, Query)> = None;
    let mut out = Vec::new();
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
        clk.lap(Phase::Prepare);
        for (id, score) in base.top_ids(&readers[i], qv, q, opts, max_rerank, clk)? {
            if min.is_none_or(|m| score >= m) {
                out.push((i, id, score));
            }
        }
    }
    // Orden estable: a igual puntuación, gana la base que va antes en la
    // lista, y dentro de una base, el orden de `top_ids`.
    out.sort_by(|a, b| b.2.total_cmp(&a.2));
    out.truncate(opts.k);
    clk.lap(Phase::Merge);
    Ok(out)
}
