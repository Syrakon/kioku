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
use crate::quant::rabitq::{pack_block, BlockFactors, Code, Factors, Lanes, Query, BLOCK};
use wide::bytemuck::cast;
use wide::f32x8;
use crate::profile::{self, Clock, Count, Phase};
use crate::quant::{int8::Int8, Metric};
use crate::tx::ReadTxn;
use crate::{Error, Result};

/// ε₀ de la cota usada para podar candidatos. Con 3 la cota se cumple en
/// más del 99,5 % de los pares (`quant::rabitq::EPSILON0`); con el 1,9 por
/// defecto, en ~94 %, y la poda perdería vecinos de verdad.
pub const RERANK_EPS: f32 = 3.0;

/// Pide a la caché las líneas de `bytes` sin esperar a que lleguen. Es una
/// pista: sin efecto en el resultado, y nada fuera de x86_64.
pub(crate) fn prefetch(bytes: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    for line in bytes.chunks(64) {
        if let Some(b) = line.first() {
            safe_arch::prefetch_t0(b);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = bytes;
}

/// `x` como `u32` cuyo orden es el de `f32::total_cmp`: con el bit de signo
/// a 1 se invierten los demás bits, y luego se da la vuelta al de signo.
fn total_order(x: f32) -> u32 {
    let b = x.to_bits();
    if b >> 31 == 1 { !b } else { b | 1 << 31 }
}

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
    query: Option<Query>,
    add: f32,
}

struct Candidate {
    id: u64,
    /// Posición del vector en [`Vecs`]; 0 sin re-rank.
    slot: u32,
    est: f32,
    bound: f32,
}

/// Lee del árbol los códigos de un tramo, para el índice en RAM. Valida
/// cada clave y la longitud de cada código aquí, una vez, al cargar.
/// Con `vecs`, guarda la posición de cada vector (`List::slots`).
fn load_list(r: &ReadTxn<'_>, seg: &Segment, dim: usize, vecs: Option<&Vecs>) -> Result<List> {
    let mut list = List { ids: Vec::new(), slots: Vec::new(), blocks: Vec::new(), factors: Vec::new() };
    let mut bits: Vec<u8> = Vec::new();
    let mut factors: Vec<Factors> = Vec::new();
    // El rango de claves solo hace falta al cargar del árbol, no en cada
    // consulta que encuentra la lista ya en RAM.
    let (from, to) = match u16::try_from(seg.key) {
        Ok(l) => (l.to_be_bytes().to_vec(), l.checked_add(1).map_or_else(|| upper(2), |n| n.to_be_bytes().to_vec())),
        Err(_) => (Vec::new(), upper(10)),
    };
    r.scan(NS_CODES, &from, &to)?.for_each(|key, val| {
        let (_, id) = parse_code_key(key)?;
        let code = Code::parse(val, dim)?;
        list.ids.push(id);
        // Sin los int8 en RAM, el re-rank lee por id y la posición no se usa.
        list.slots.push(match vecs {
            Some(v) => v.slot(id).ok_or(Error::CorruptRecord { ns: NS_VECS })?,
            None => 0,
        });
        bits.extend_from_slice(code.bit_bytes());
        factors.push(code.factors());
        Ok(())
    })?;
    let stride = padded_dim(dim) / 8;
    for (group, fs) in bits.chunks(stride * BLOCK).zip(factors.chunks(BLOCK)) {
        let codes: Vec<&[u8]> = group.chunks_exact(stride).collect();
        pack_block(&codes, stride, &mut list.blocks);
        list.factors.push(BlockFactors::new(fs));
    }
    Ok(list)
}

impl Collection {
    /// Todos los int8, en orden de id, para el re-rank en RAM; `None` si
    /// pasan del límite de la base (`set_rerank_ram_max`). Valida la
    /// longitud de cada vector aquí, una vez.
    fn load_vecs(&self, r: &ReadTxn<'_>) -> Result<Option<Vecs>> {
        let len = self.int8_len();
        let count = super::meta_u64(r.get(NS_META, super::M_COUNT)?)?;
        if count.saturating_mul(len as u64) > self.rerank_ram_max() {
            return Ok(None);
        }
        let (mut ids, mut data) = (Vec::new(), Vec::new());
        self.store.for_each(r, 0, |id, v| {
            ids.push(id);
            data.extend_from_slice(v);
            Ok(())
        })?;
        Ok(Some(Vecs::new(ids, data, len)))
    }
}

/// Puntuación exacta del int8 `v` frente a la consulta `qv` (`qn = ‖qv‖²`):
/// el producto escalar o, en L2, `−‖v − q‖²`.
pub(super) fn exact_score(v: &Int8<'_>, qv: &[f32], qn: f32, l2: bool) -> f32 {
    if l2 { -(v.norm_sq() + qn - 2.0 * v.dot_fast(qv)).max(0.0) } else { v.dot_fast(qv) }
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

        if let Some(m) = super::graph::meta(r)? {
            return self.top_ids_graph(r, &m, qv, opts, max_rerank, clk);
        }
        let nlist = meta_u32(r.get(NS_META, M_NLIST)?)?;
        let mut segments: Vec<Segment> = Vec::new();
        if nlist == 0 {
            segments.push(Segment { key: hot::FLAT, query: None, add: 0.0 });
        } else {
            let cs = self.hot.centroids(r.txn_id(), || {
                Centroids::from_cursor(r.scan(NS_CENTROIDS, &[], &upper(2))?, qv.len(), nlist)
            })?;
            let nprobe = nprobe.unwrap_or_else(|| default_nprobe(nlist)).clamp(1, nlist);
            for l in cs.probe(qv, self.info.metric, nprobe as usize) {
                let c = cs.get(usize::from(l));
                let key = u32::from(l);
                if l2 {
                    let shifted: Vec<f32> = qv.iter().zip(c).map(|(x, y)| x - y).collect();
                    let norm = crate::quant::norm_sq_f64(&shifted);
                    segments.push(Segment { key, query: Some(Query::from_rotated(shifted, norm)), add: 0.0 });
                } else {
                    segments.push(Segment { key, query: None, add: crate::quant::dot_fast(c, qv) });
                }
            }
        }

        clk.lap(Phase::Probe);

        let vecs = if self.info.rerank { self.hot.vecs(r.txn_id(), || self.load_vecs(r))? } else { None };
        let mut lower = TopK::new(k);
        let mut cands: Vec<Candidate> = Vec::with_capacity(1024);
        let mut codes = 0u64;
        for seg in &segments {
            let q = seg.query.as_ref().unwrap_or(q);
            let add = seg.add;
            let list = self.hot.list(r.txn_id(), seg.key, || load_list(r, seg, dim, vecs.as_deref()))?;
            clk.lap(Phase::Cursor);
            codes += list.ids.len() as u64;
            let stride = padded_dim(dim) / 8;
            // Por bloques de 32 códigos traspuestos (FastScan): una búsqueda
            // en registro por byte del código sirve para los 32.
            let blocks = list.blocks.chunks_exact(stride * BLOCK);
            let (addv, bscale) = (f32x8::splat(add), f32x8::splat(bound_scale));
            let mut slots = list.slots.chunks(BLOCK);
            for ((ids, bf), block) in list.ids.chunks(BLOCK).zip(&list.factors).zip(blocks) {
                let slots = slots.next().unwrap_or(&[]);
                let raw = q.estimate_block(block, bf);
                let est: Lanes = if l2 { q.l2_block(&raw, bf).map(|e| -e) } else { raw.map(|e| e + addv) };
                if !self.info.rerank {
                    let est: [f32; BLOCK] = cast(est);
                    for (&id, &est) in ids.iter().zip(&est) {
                        cands.push(Candidate { id, slot: 0, est, bound: 0.0 });
                    }
                    continue;
                }
                let bound = q.bound_block(bf, RERANK_EPS).map(|b| bscale * b);
                // Casi ningún código cambia nada: con `lower` lleno, uno cuya
                // cota inferior no pasa de `τ` no entra en `lower`
                // (`TopK::push` lo descarta), y si además su cota superior
                // queda por debajo de `τ`, tampoco es candidato. `τ` solo
                // sube al avanzar, así que un código tranquilo con el `τ` de
                // ahora lo sigue estando con el de más adelante: basta con
                // recorrer, en orden, los que no lo son. Una cota inferior
                // NaN no cumple `≤ τ`, y `TopK::push` sí la guarda: cuenta
                // como no tranquilo (`enters`). Los carriles de relleno se
                // descartan con la máscara de `ids.len()`.
                let tau = f32x8::splat(lower.kth());
                let (mut enters, mut reaches) = (0u32, 0u32);
                for (i, (e, b)) in est.iter().zip(&bound).enumerate() {
                    enters |= (!(*e - *b).simd_le(tau).to_bitmask() & 0xFF) << (8 * i);
                    reaches |= ((*e + *b).simd_ge(tau).to_bitmask() & 0xFF) << (8 * i);
                }
                let live = u32::MAX >> (BLOCK - ids.len());
                let (enters, mut reaches) = (enters & live, reaches & live);
                if enters | reaches == 0 {
                    continue;
                }
                let (est, bound): ([f32; BLOCK], [f32; BLOCK]) = (cast(est), cast(bound));
                if enters == 0 {
                    // Ninguno entra en `lower`: `τ` no cambia en todo el
                    // bloque, y los candidatos son justo los de `reaches`.
                    while reaches != 0 {
                        let i = reaches.trailing_zeros() as usize;
                        reaches &= reaches - 1;
                        cands.push(Candidate { id: ids[i], slot: slots[i], est: est[i], bound: bound[i] });
                    }
                    continue;
                }
                let mut busy = enters | reaches;
                while busy != 0 {
                    let i = busy.trailing_zeros() as usize;
                    busy &= busy - 1;
                    let (est, bound) = (est[i], bound[i]);
                    lower.push(est - bound);
                    if est + bound >= lower.kth() {
                        cands.push(Candidate { id: ids[i], slot: slots[i], est, bound });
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
        // El re-rank recorre los candidatos de mayor a menor cota superior,
        // pero suele parar mucho antes del final (~150 de ~850 con `k` = 8):
        // un montículo cuesta O(n) al formarse y O(log n) por candidato
        // sacado, en vez de ordenarlos todos. La clave es la cota superior
        // con el orden de `f32::total_cmp`, y a igual cota, el que se vio
        // antes en el escaneo: el orden es total y reproducible.
        let heap: Vec<u64> = cands
            .iter()
            .enumerate()
            .map(|(i, c)| (u64::from(total_order(c.est + c.bound)) << 32) | u64::from(u32::MAX - i as u32))
            .collect();
        let mut heap = std::collections::BinaryHeap::from(heap);
        profile::count(Count::Candidates, cands.len() as u64);
        clk.lap(Phase::Select);

        let q_norm_sq = crate::quant::dot(qv, qv);
        let mut exact = TopK::new(k);
        let mut scored: Vec<(u64, f32)> = Vec::new();
        // El vector de cada candidato es un fallo de caché casi seguro (están
        // repartidos por todo `Vecs`, ~80 ns cada uno). Se sacan del
        // montículo con `AHEAD` de adelanto y, al sacar cada uno, se pide
        // su vector a la caché (`prefetch`): llegan varios a la vez mientras
        // se puntúan los anteriores. Sacar de más no cambia nada: solo se
        // puntúan en orden y hasta el corte.
        const AHEAD: usize = 8;
        let mut ahead: std::collections::VecDeque<usize> = std::collections::VecDeque::with_capacity(AHEAD + 1);
        let mut pull = |ahead: &mut std::collections::VecDeque<usize>| {
            if let Some(key) = heap.pop() {
                let i = (u32::MAX - key as u32) as usize;
                if let Some(v) = cands.get(i).and_then(|c| vecs.as_ref()?.at(c.slot)) {
                    prefetch(v);
                }
                ahead.push_back(i);
            }
        };
        for _ in 0..AHEAD {
            pull(&mut ahead);
        }
        for _ in 0..max_rerank.unwrap_or(usize::MAX) {
            let Some(c) = ahead.pop_front().and_then(|i| cands.get(i)) else { break };
            if c.est + c.bound < exact.kth() {
                break;
            }
            pull(&mut ahead);
            // En RAM, por posición; si no, de la región (un vivo siempre
            // tiene su int8).
            let read;
            let bytes = match &vecs {
                Some(v) => v.at(c.slot).ok_or(Error::CorruptRecord { ns: NS_VECS })?,
                None => {
                    read = self.store.get(r, c.id)?.ok_or(Error::CorruptRecord { ns: NS_REGION })?;
                    read.as_slice()
                }
            };
            let v = Int8::parse(bytes, qv.len())?;
            clk.lap(Phase::RerankRead);
            let s = exact_score(&v, qv, q_norm_sq, l2);
            exact.push(s);
            scored.push((c.id, s));
            clk.lap(Phase::RerankScore);
        }
        profile::count(Count::Reranked, scored.len() as u64);
        // Los `k` mejores sin ordenar todos: selección y orden de esos. A
        // igual puntuación, el que se re-rankeó antes, como con la
        // ordenación estable de antes.
        let by = |a: &(usize, (u64, f32)), b: &(usize, (u64, f32))| b.1.1.total_cmp(&a.1.1).then(a.0.cmp(&b.0));
        let mut ranked: Vec<(usize, (u64, f32))> = scored.into_iter().enumerate().collect();
        if k < ranked.len() {
            ranked.select_nth_unstable_by(k - 1, by);
            ranked.truncate(k);
        }
        ranked.sort_unstable_by(by);
        let scored: Vec<(u64, f32)> = ranked.into_iter().map(|(_, s)| s).collect();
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
