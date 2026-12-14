//! Índice de grafo HNSW de la colección (`hnsw.rs`), para bases grandes.
//!
//! # Qué se guarda
//!
//! `train` con [`IndexKind::Graph`](super::IndexKind) construye el grafo
//! sobre todos los vectores int8 de VECS y lo guarda serializado en
//! NS_GRAPH, partido en trozos de [`CHUNK`] bytes. En META, [`M_GRAPH`]:
//! `[generación u64][marca u64][nodos u64][bytes u64]`, LE. La generación es
//! la transacción que lo escribió; la marca, el `next_id` de entonces.
//!
//! El grafo lleva sus propios códigos RaBitQ de 1 bit para recorrerlo, así
//! que no depende de CODES ni de VECS para navegar: un nodo borrado después
//! sigue sirviendo de paso, y se descarta al puntuar, porque ya no está en
//! VECS.
//!
//! # Búsqueda
//!
//! 1. Se recorre el grafo con los códigos y se quedan los `ef` mejores.
//! 2. Los vectores insertados después del grafo (id ≥ marca) se puntúan
//!    todos, recorriendo VECS desde la marca. `train_advised` pide
//!    reconstruir cuando pasan de `ivf_threshold`, el mismo tamaño hasta el
//!    que se busca en plano sin índice.
//! 3. Los `ef` se estiman con su vector de 4 bits y se ordenan por cota
//!    superior (`REFINE_Z`). De mayor a menor, se lee el int8 de VECS del
//!    árbol y se puntúa, hasta que la cota del siguiente no llega al
//!    `k`-ésimo. Los borrados no están en VECS y se saltan.
//!
//! # RAM
//!
//! El grafo se carga entero en la primera búsqueda y, a diferencia del resto
//! del índice en RAM (`hot.rs`), sobrevive a los commits: su contenido no
//! cambia hasta el siguiente `train`, que escribe otra generación. Con
//! D = 384 y M = 16 son unos 350 B por vector: 200 de los 4 bits, 80 de
//! aristas, 64 del código y 8 del id. El int8 no se carga en RAM.

use std::sync::{Mutex, PoisonError};
use std::vec::Vec;

use super::hnsw::{default_centroids, Codes, Hnsw, Params, Scratch};
use super::records::*;
use super::search::exact_score;
use super::{meta_u64, Collection, SearchOpts, M_NEXT_ID, M_N_AT_LAST_TRAIN};
use crate::profile::{self, Clock, Count, Phase};
use crate::quant::int4::{self, Int4};
use crate::quant::int8::Int8;
use crate::quant::{Metric, int8};
use crate::tx::{ReadTxn, WriteTxn};
use crate::{Error, Result};

/// `ef` por defecto. Con 1M de vectores MiniLM (D = 384) y M = 16, da
/// recall@10 ≈ 0,95 a ~6.000 consultas/s en un hilo; con menos vectores,
/// más recall.
pub const DEFAULT_EF: u32 = 128;

/// `ef` por defecto cuando los vectores están metidos en un cono, como los
/// de e5. Con ellos el HNSW necesita recorrer mucho más: 600.000 vectores
/// `multilingual-e5-base` dan recall@10 de 0,77 con 128 y 0,95 con este.
pub const CONCENTRATED_EF: u32 = 1024;

/// Desde qué [`Codes::concentration`] se usan [`CONCENTRATED_EF`] y
/// [`CONCENTRATED_GRAPH_THRESHOLD`]. Medido:
/// MiniLM 0,04, un modelo de 768 al que le basta [`DEFAULT_EF`] 0,56, y e5 de
/// 0,71 a 0,85.
const CONCENTRATED: f32 = 0.65;

/// A partir de aquí, `train` con [`IndexKind::Auto`](super::IndexKind)
/// construye el grafo en vez de IVF. Por debajo, el IVF ya pasa de
/// 2.500 consultas/s por hilo con recall 0,95.
pub const GRAPH_THRESHOLD: u64 = 200_000;

/// Lo mismo que [`GRAPH_THRESHOLD`] con vectores concentrados, como los de
/// e5: ahí el grafo necesita [`CONCENTRATED_EF`] y el IVF tarda más en
/// quedarse atrás. Con 600.000 vectores, el IVF da recall@10 de 0,968 a ~670
/// consultas/s (`nprobe` 80) y el grafo 0,958 a 410–530.
pub const CONCENTRATED_GRAPH_THRESHOLD: u64 = 1_000_000;

/// Desde cuántos vectores construye el grafo `IndexKind::Auto`, según su
/// concentración ([`Codes::concentration`]).
pub(crate) fn threshold(concentration: f32) -> u64 {
    if concentration >= CONCENTRATED { CONCENTRATED_GRAPH_THRESHOLD } else { GRAPH_THRESHOLD }
}

/// Bytes por trozo de NS_GRAPH.
const CHUNK: usize = 1 << 18;

const MAGIC: &[u8; 4] = b"KHG1";
/// Como [`MAGIC`], con los códigos centrados en el eje de los datos
/// (`hnsw::Codes`): los de producto escalar y coseno. Los grafos anteriores
/// llevan el otro y se siguen leyendo; una versión anterior a este da
/// `CorruptRecord` hasta que se reentrene.
const MAGIC_CENTERED: &[u8; 4] = b"KHG2";

/// Clave de META con la descripción del grafo vigente. Sin ella, no hay
/// grafo.
pub(crate) const M_GRAPH: &[u8] = b"graph";

/// Lo que guarda [`M_GRAPH`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GraphMeta {
    pub(crate) generation: u64,
    pub(crate) watermark: u64,
    pub(crate) nodes: u64,
    pub(crate) len: u64,
}

impl GraphMeta {
    fn encode(&self) -> [u8; 32] {
        let mut v = [0u8; 32];
        for (dst, x) in v.as_chunks_mut::<8>().0.iter_mut().zip([self.generation, self.watermark, self.nodes, self.len]) {
            *dst = x.to_le_bytes();
        }
        v
    }

    fn decode(v: &[u8]) -> Result<Self> {
        let bad = Error::CorruptRecord { ns: NS_META };
        let (w, rest) = v.as_chunks::<8>();
        match (w, rest) {
            ([a, b, c, d], []) => Ok(Self {
                generation: u64::from_le_bytes(*a),
                watermark: u64::from_le_bytes(*b),
                nodes: u64::from_le_bytes(*c),
                len: u64::from_le_bytes(*d),
            }),
            _ => Err(bad),
        }
    }
}

/// El grafo vigente según la instantánea `r`, si hay.
pub(crate) fn meta(r: &ReadTxn<'_>) -> Result<Option<GraphMeta>> {
    r.get(NS_META, M_GRAPH)?.map(|v| GraphMeta::decode(&v)).transpose()
}

/// Sella el grafo copiado por `compact_into` con la transacción de la copia.
/// `generation` es el `txn_id` del `train` que lo construyó, y una copia
/// numera sus transacciones desde el principio: con el número de origen,
/// `check` lo daría por posterior a la base, y la caché preferiría el grafo
/// copiado a uno entrenado después en la copia.
pub(crate) fn restamp(tx: &mut WriteTxn<'_>) -> Result<()> {
    let Some(v) = tx.get(NS_META, M_GRAPH)? else {
        return Ok(());
    };
    let m = GraphMeta { generation: tx.txn_id(), ..GraphMeta::decode(&v)? };
    tx.put(NS_META, M_GRAPH, &m.encode())
}

/// Margen de la cota de error de la estimación con 4 bits, en desviaciones
/// típicas: un candidato se lee del árbol mientras su estimación más este
/// margen pueda superar al `k`-ésimo exacto. El error de redondeo por
/// coordenada es uniforme en `±escala/2`, así que la del producto es
/// `escala · ‖q‖ / √12`.
const REFINE_Z: f32 = 3.0;

/// El grafo en RAM: ids de los nodos (en orden de id), códigos, aristas y
/// los vectores en 4 bits del primer filtro del re-rank.
pub(crate) struct Graph {
    ids: Vec<u64>,
    dim: usize,
    codes: Codes,
    hnsw: Hnsw,
    /// `int4::encoded_len(dim)` bytes por nodo.
    fine: Vec<u8>,
    /// Memoria de trabajo de búsquedas anteriores: cada una necesita una
    /// marca por nodo, 4 bytes × nodos, y ponerla a cero costaría más que
    /// la búsqueda.
    pool: Mutex<Vec<Scratch>>,
}

impl Graph {
    fn build(data: &[u8], ids: Vec<u64>, dim: usize, metric: Metric, p: &Params) -> Result<Self> {
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        let n = data.len() / int8::encoded_len(dim);
        let codes = Codes::build(data, dim, metric, default_centroids(n), p.seed, threads)?;
        let hnsw = Hnsw::build(data, dim, metric, p, threads)?;
        let mut fine = Vec::with_capacity(n * int4::encoded_len(dim));
        for rec in data.chunks_exact(int8::encoded_len(dim)) {
            int4::encode_from_int8(&Int8::parse(rec, dim)?, &mut fine)?;
        }
        Ok(Self { ids, dim, codes, hnsw, fine, pool: Mutex::default() })
    }

    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    /// RAM que ocupa.
    pub(crate) fn bytes(&self) -> usize {
        self.ids.len() * 8 + self.codes.bytes() + self.hnsw.bytes() + self.fine.len()
    }

    /// `[MAGIC][n u32][ids n × u64]` y tres secciones `[largo u64][…]`:
    /// códigos, grafo y vectores en 4 bits. LE.
    fn to_bytes(&self) -> Vec<u8> {
        let codes = self.codes.to_bytes();
        let hnsw = self.hnsw.to_bytes();
        let mut out = Vec::with_capacity(4 + 4 + self.ids.len() * 8 + 24 + codes.len() + hnsw.len() + self.fine.len());
        out.extend_from_slice(if self.codes.centered() { MAGIC_CENTERED } else { MAGIC });
        out.extend_from_slice(&(self.ids.len() as u32).to_le_bytes());
        for id in &self.ids {
            out.extend_from_slice(&id.to_le_bytes());
        }
        out.extend_from_slice(&(codes.len() as u64).to_le_bytes());
        out.extend_from_slice(&codes);
        out.extend_from_slice(&(hnsw.len() as u64).to_le_bytes());
        out.extend_from_slice(&hnsw);
        out.extend_from_slice(&(self.fine.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.fine);
        out
    }

    fn from_bytes(b: &[u8], dim: usize) -> Result<Self> {
        let bad = Error::CorruptRecord { ns: NS_GRAPH };
        let (rest, centered) = match (b.strip_prefix(MAGIC), b.strip_prefix(MAGIC_CENTERED)) {
            (Some(rest), _) => (rest, false),
            (_, Some(rest)) => (rest, true),
            _ => return Err(bad),
        };
        let (n, rest) = rest.split_first_chunk::<4>().ok_or(bad)?;
        let n = u32::from_le_bytes(*n) as usize;
        let (ids, rest) = rest.split_at_checked(n.checked_mul(8).ok_or(bad)?).ok_or(bad)?;
        let ids: Vec<u64> = ids.as_chunks::<8>().0.iter().map(|x| u64::from_le_bytes(*x)).collect();
        if ids.windows(2).any(|w| w[0] >= w[1]) {
            return Err(bad);
        }
        let section = |b: &[u8]| -> Result<(Vec<u8>, usize)> {
            let (len, rest) = b.split_first_chunk::<8>().ok_or(bad)?;
            let len = usize::try_from(u64::from_le_bytes(*len)).map_err(|_| bad)?;
            let body = rest.get(..len).ok_or(bad)?;
            Ok((body.to_vec(), 8 + len))
        };
        let (codes, used) = section(rest)?;
        let rest = &rest[used..];
        let (hnsw, used) = section(rest)?;
        let rest = &rest[used..];
        let (fine, used) = section(rest)?;
        if used != rest.len() || fine.len() != n * int4::encoded_len(dim) {
            return Err(bad);
        }
        if fine.chunks_exact(int4::encoded_len(dim)).any(|f| Int4::parse(f, dim).is_err()) {
            return Err(bad);
        }
        let codes = Codes::from_bytes(&codes, dim, centered)?;
        let hnsw = Hnsw::from_bytes(&hnsw)?;
        if codes.len() != n || hnsw.len() != n {
            return Err(bad);
        }
        Ok(Self { ids, dim, codes, hnsw, fine, pool: Mutex::default() })
    }

    /// Los `ef` mejores nodos por estimación, de mayor a menor.
    fn walk(&self, q: &[f32], ef: usize) -> Vec<(u32, f32)> {
        let st = self.pool.lock().unwrap_or_else(PoisonError::into_inner).pop();
        let mut st = st.unwrap_or_else(|| Scratch::new(self.len()));
        let out = self.hnsw.walk(&self.codes, q, ef, &mut st);
        profile::count(Count::Codes, st.evals);
        st.evals = 0;
        self.pool.lock().unwrap_or_else(PoisonError::into_inner).push(st);
        out
    }

    /// El `ef` si la búsqueda no lo dice.
    fn default_ef(&self) -> u32 {
        if self.codes.concentration() >= CONCENTRATED { CONCENTRATED_EF } else { DEFAULT_EF }
    }

    /// El vector en 4 bits del nodo `node`.
    fn fine(&self, node: u32) -> Option<&[u8]> {
        let len = int4::encoded_len(self.dim);
        self.fine.get(node as usize * len..(node as usize + 1) * len)
    }
}

/// Lee el grafo de NS_GRAPH: los trozos tienen que ser consecutivos desde
/// 0 y sumar exactamente `m.len` bytes.
fn load(r: &ReadTxn<'_>, m: &GraphMeta, dim: usize) -> Result<Graph> {
    let bad = Error::CorruptRecord { ns: NS_GRAPH };
    let mut blob = Vec::with_capacity(usize::try_from(m.len).map_err(|_| bad)?);
    let mut next = 0u32;
    r.scan(NS_GRAPH, &[], &upper(4))?.for_each(|k, v| {
        if k != next.to_be_bytes().as_slice() {
            return Err(bad);
        }
        next += 1;
        blob.extend_from_slice(v);
        Ok(())
    })?;
    if blob.len() as u64 != m.len {
        return Err(bad);
    }
    let g = Graph::from_bytes(&blob, dim)?;
    if g.len() as u64 != m.nodes || g.ids.last().is_some_and(|&id| id >= m.watermark) {
        return Err(bad);
    }
    Ok(g)
}

/// Borra el grafo, si hay, dentro de `tx`.
pub(crate) fn remove(tx: &mut WriteTxn<'_>) -> Result<()> {
    tx.delete_range(NS_GRAPH, &[], &upper(4))?;
    tx.delete(NS_META, M_GRAPH)?;
    Ok(())
}

impl Collection {
    /// Construye el grafo sobre todos los int8 y lo escribe en `tx`, en lugar
    /// del que hubiera. Devuelve los nodos.
    pub(crate) fn build_graph(&self, tx: &mut WriteTxn<'_>, p: &Params) -> Result<u64> {
        let n = self.padded();
        let (mut ids, mut data) = (Vec::new(), Vec::new());
        self.store.for_each(&*tx, 0, |id, v| {
            ids.push(id);
            data.extend_from_slice(v);
            Ok(())
        })?;
        let nodes = ids.len() as u64;
        let blob = Graph::build(&data, ids, n, self.info.metric, p)?.to_bytes();
        drop(data);
        remove(tx)?;
        for (i, chunk) in blob.chunks(CHUNK).enumerate() {
            let key = u32::try_from(i).map_err(|_| Error::Full)?.to_be_bytes();
            tx.put(NS_GRAPH, &key, chunk)?;
        }
        let watermark = meta_u64(tx.get(NS_META, M_NEXT_ID)?)?;
        let m = GraphMeta { generation: tx.txn_id(), watermark, nodes, len: blob.len() as u64 };
        tx.put(NS_META, M_GRAPH, &m.encode())?;
        tx.put(NS_META, M_N_AT_LAST_TRAIN, &nodes.to_le_bytes())?;
        Ok(nodes)
    }

    /// `top_ids` con el grafo `m`. Ver el principio del módulo.
    pub(crate) fn top_ids_graph(
        &self,
        r: &ReadTxn<'_>,
        m: &GraphMeta,
        qv: &[f32],
        opts: &SearchOpts,
        max_rerank: Option<usize>,
        clk: &mut Clock,
    ) -> Result<Vec<(u64, f32)>> {
        if !self.info.rerank {
            return Err(Error::CorruptRecord { ns: NS_GRAPH });
        }
        let dim = self.padded();
        let g = self.hot.graph(m.generation, || load(r, m, dim))?;
        clk.lap(Phase::Cursor);
        let k = opts.k;
        let ef = (opts.ef.unwrap_or_else(|| g.default_ef()) as usize).max(k);
        let found = g.walk(qv, ef);
        clk.lap(Phase::Estimate);

        let l2 = self.info.metric == Metric::L2;
        let qn = crate::quant::dot(qv, qv);
        let mut top = TopK::new(k);
        let mut read = 0u64;
        // Los insertados después del grafo, todos: además dan pronto un
        // `k`-ésimo con el que cortar.
        self.store.for_each(r, m.watermark, |id, v| {
            top.offer(id, exact_score(&Int8::parse(v, dim)?, qv, qn, l2));
            read += 1;
            Ok(())
        })?;
        clk.lap(Phase::RerankRead);

        // Estimación con 4 bits y su cota superior.
        let mut qi = Vec::new();
        let qs = int8::quantize_query(qv, &mut qi);
        let qsum: i32 = qi.iter().map(|&x| i32::from(x)).sum();
        let margin = REFINE_Z * qn.sqrt() / 12f32.sqrt() * if l2 { 2.0 } else { 1.0 };
        let mut cands: Vec<(f32, u32)> = Vec::with_capacity(found.len());
        for (i, &(node, _)) in found.iter().enumerate() {
            if let Some(next) = found.get(i + 4).and_then(|&(n, _)| g.fine(n)) {
                super::search::prefetch(next);
            }
            let v = Int4::parse(g.fine(node).ok_or(Error::CorruptRecord { ns: NS_GRAPH })?, dim)?;
            let dot = (v.dot_i16_biased(&qi) - 8 * qsum) as f32 * v.scale * qs;
            let est = if l2 { -(v.norm_sq + qn - 2.0 * dot).max(0.0) } else { dot };
            cands.push((est + v.scale * margin, node));
        }
        cands.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        clk.lap(Phase::Select);

        // Se leen del árbol, de mayor a menor cota, mientras puedan entrar.
        // Un nodo borrado no tiene int8 (`Store::get` da `None`) y se salta.
        for &(upper_bound, node) in cands.iter().take(max_rerank.unwrap_or(usize::MAX)) {
            if top.full() && upper_bound < top.worst() {
                break;
            }
            let id = *g.ids.get(node as usize).ok_or(Error::CorruptRecord { ns: NS_GRAPH })?;
            if let Some(v) = self.store.get(r, id)? {
                top.offer(id, exact_score(&Int8::parse(&v, dim)?, qv, qn, l2));
                read += 1;
            }
        }
        profile::count(Count::Reranked, read);
        clk.lap(Phase::RerankScore);
        Ok(top.into_sorted())
    }

    /// Comprueba el grafo, si hay: que se lea entero y valide, que sus ids
    /// estén por debajo de su marca y la marca no pase de `next_id`. Un
    /// registro ilegible es `Err`, como en `check`.
    pub(crate) fn check_graph(&self, r: &ReadTxn<'_>) -> Result<bool> {
        let Some(m) = meta(r)? else {
            return Ok(r.scan(NS_GRAPH, &[], &upper(4))?.next()?.is_none());
        };
        let next_id = meta_u64(r.get(NS_META, M_NEXT_ID)?)?;
        if !self.info.rerank || m.watermark > next_id || m.generation > r.txn_id() {
            return Ok(false);
        }
        load(r, &m, self.padded())?;
        Ok(true)
    }
}

/// Los `k` mejores `(id, puntuación)`; a igual puntuación, el de menor id.
struct TopK {
    k: usize,
    items: Vec<(u64, f32)>,
}

impl TopK {
    fn new(k: usize) -> Self {
        Self { k, items: Vec::with_capacity(k + 1) }
    }

    fn by(a: &(u64, f32), b: &(u64, f32)) -> core::cmp::Ordering {
        b.1.total_cmp(&a.1).then(a.0.cmp(&b.0))
    }

    fn full(&self) -> bool {
        self.items.len() >= self.k
    }

    /// La puntuación del `k`-ésimo; solo con [`full`](Self::full).
    fn worst(&self) -> f32 {
        self.items.last().map_or(f32::NEG_INFINITY, |x| x.1)
    }

    fn offer(&mut self, id: u64, score: f32) {
        if self.k == 0 {
            return;
        }
        let item = (id, score);
        if self.full() && self.items.last().is_some_and(|w| Self::by(&item, w).is_ge()) {
            return;
        }
        let at = self.items.partition_point(|x| Self::by(x, &item).is_lt());
        self.items.insert(at, item);
        self.items.truncate(self.k);
    }

    fn into_sorted(self) -> Vec<(u64, f32)> {
        self.items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quant::rng::SplitMix64;

    /// Vectores alrededor de un eje, con `bias` de él.
    fn graph(metric: Metric, bias: f32) -> (Graph, usize) {
        let (n, dim) = (600, 64);
        let mut r = SplitMix64::new(3);
        let mut data = Vec::new();
        for _ in 0..n {
            let mut v: Vec<f32> = (0..dim).map(|_| ((r.next_u64() >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * 0.4).collect();
            v[0] += bias;
            data.extend(int8::encode(&v, dim).unwrap());
        }
        (Graph::build(&data, (0..n as u64).collect(), dim, metric, &Params { m: 8, ef_construction: 64, ..Params::default() }).unwrap(), dim)
    }

    /// Ida y vuelta: el mismo recorrido, con la marca que toca por métrica.
    #[test]
    fn a_stored_graph_walks_the_same() {
        for (metric, magic) in [(Metric::Cosine, MAGIC_CENTERED), (Metric::Dot, MAGIC_CENTERED), (Metric::L2, MAGIC)] {
            let (g, dim) = graph(metric, 1.0);
            let bytes = g.to_bytes();
            assert!(bytes.starts_with(magic), "{metric:?}");
            let back = Graph::from_bytes(&bytes, dim).unwrap();
            let q: Vec<f32> = (0..dim).map(|i| (i as f32 * 0.37).sin()).collect();
            assert_eq!(g.walk(&q, 50), back.walk(&q, 50), "{metric:?}");
        }
    }

    /// Un grafo anterior lleva `‖v‖²` en vez de `⟨r, u⟩` y la marca `KHG1`:
    /// se lee sin centrar, y las estimaciones salen bien.
    #[test]
    fn a_graph_from_before_centering_is_still_read() {
        let (l2, dim) = graph(Metric::L2, 1.0);
        // Los códigos de L2 son los de antes; el grafo, el de coseno.
        let old = Graph { codes: l2.codes, ..graph(Metric::Cosine, 1.0).0 };
        let bytes = old.to_bytes();
        assert!(bytes.starts_with(b"KHG1"));
        let back = Graph::from_bytes(&bytes, dim).unwrap();
        assert!(!back.codes.centered());
        let q: Vec<f32> = (0..dim).map(|i| if i == 0 { 1.0 } else { (i as f32 * 0.37).sin() * 0.1 }).collect();
        for (node, est) in back.walk(&q, 600) {
            let exact = Int4::parse(back.fine(node).unwrap(), dim).unwrap();
            let mut qi = Vec::new();
            let qs = int8::quantize_query(&q, &mut qi);
            let sum: i32 = qi.iter().map(|&x| i32::from(x)).sum();
            let dot = (exact.dot_i16_biased(&qi) - 8 * sum) as f32 * exact.scale * qs;
            assert!((dot - est).abs() < 0.25, "{node}: {dot} y {est}");
        }
        let mut bad = bytes;
        bad[3] = b'9';
        assert_eq!(Graph::from_bytes(&bad, dim).err(), Some(Error::CorruptRecord { ns: NS_GRAPH }));
    }

    #[test]
    fn concentrated_vectors_get_a_wider_search() {
        for metric in [Metric::Cosine, Metric::L2] {
            assert_eq!(graph(metric, 0.0).0.default_ef(), DEFAULT_EF);
            assert_eq!(graph(metric, 3.0).0.default_ef(), CONCENTRATED_EF);
        }
    }
}
