//! `Collection::train` (`diseno-vectorial.md` §5.4): explícito, nunca
//! automático, y en una sola transacción.
//!
//! 1. Muestra reservoir de los int8 (VECS o la región, `region.rs`) (`sample_per_list × nlist` vectores int8).
//! 2. k-means sobre la muestra.
//! 3. Centroides a int8, y se trabaja con los **decuantizados** desde aquí.
//! 4. Cada vector se reasigna a su centroide más cercano y su código se
//!    recalcula sobre el residuo. Los códigos se reescriben ordenados por
//!    `[lista][id]`, así que el árbol los recibe como anexados. La lista de
//!    cada id va en LISTS (esquema 2), así que los int8 no se reescriben.
//!
//! Si los int8 no caben en RAM (`count × int8 > rerank_ram_max`), el re-rank
//! lee cada candidato del almacenamiento, y el paso 4 sube los códigos a
//! [`TrainOpts::disk_bits`] bits: afinar un candidato cuesta mucho menos que
//! leerlo (`diseno-vectorial.md` §4.4).
//!
//! Con [`IndexKind::Graph`] no se toca el IVF: se construye el grafo HNSW
//! sobre los int8 (`graph.rs`). Entrenar IVF borra el grafo que hubiera.
//!
//! El residuo sale del int8 guardado, no del `f32` original, que ya no
//! existe: el código entrenado codifica la aproximación int8 del vector. El
//! error que añade (~3·10⁻⁴ en un coseno) queda muy por debajo del de
//! RaBitQ, y el re-rank sigue siendo contra el mismo int8.

use std::vec::Vec;

use super::ivf::{kmeans, Centroids, MAX_NLIST};
use super::records::*;
use super::graph::{self, CONCENTRATED_GRAPH_THRESHOLD, GRAPH_THRESHOLD};
use super::hnsw::Params;
use super::region::Store;
use super::{meta_code_bits, meta_u32, meta_u64, Collection, M_CODE_BITS, M_COUNT, M_NLIST, M_N_AT_LAST_TRAIN, M_SCHEMA, EXT_SCHEMA};
use crate::quant::rng::SplitMix64;
use crate::quant::{self, exrabitq, int8};
use crate::tx::WriteTxn;
use crate::{Error, Result};

/// Qué índice construye [`Collection::train`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    /// Grafo desde [`GRAPH_THRESHOLD`] vectores, o desde
    /// [`CONCENTRATED_GRAPH_THRESHOLD`] si están muy concentrados en una
    /// dirección (e5); IVF por debajo.
    Auto,
    Ivf,
    /// Grafo HNSW (`graph.rs`).
    Graph,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrainOpts {
    pub index: IndexKind,
    /// Parámetros del grafo, si se construye.
    pub graph: Params,
    /// Número de listas. `None`: `round(√count)`. Se recorta a
    /// `1..=min(count, MAX_NLIST)`.
    pub nlist: Option<u32>,
    pub iterations: u32,
    /// Vectores de muestra por lista para k-means.
    pub sample_per_list: u32,
    pub seed: u64,
    /// Bits por coordenada a los que se suben los códigos al entrenar IVF
    /// si los int8 no caben en RAM (más de `rerank_ram_max` bytes, ver
    /// [`Collection::set_rerank_ram_max`]). Entonces el re-rank lee cada
    /// candidato del almacenamiento, y los bits de más lo ahorran: a D = 768
    /// y 100.000 vectores, 2 bits duplican las consultas/s. Nunca se bajan.
    /// Con 1 no se suben. Solo en bases con región plana (esquemas 4 y 5);
    /// una del 4 pasa al 5, que los binarios anteriores no abren.
    pub disk_bits: u8,
}

impl Default for TrainOpts {
    fn default() -> Self {
        Self {
            index: IndexKind::Auto,
            graph: Params { m: 16, ef_construction: 256, ..Params::default() },
            nlist: None,
            iterations: 10,
            sample_per_list: 64,
            seed: 0x7472_6169_6E00_0001,
            disk_bits: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrainReport {
    /// El índice construido: [`IndexKind::Ivf`] o [`IndexKind::Graph`].
    pub index: IndexKind,
    /// Listas IVF vigentes. Con grafo, las que ya había.
    pub nlist: u32,
    pub sampled: u64,
    pub vectors: u64,
    /// Tamaño de la lista más grande tras reasignar; 0 con grafo.
    pub largest_list: u64,
    /// Bits por coordenada de los códigos tras entrenar.
    pub code_bits: u8,
}

impl Collection {
    /// `‖media‖² / media de ‖v‖²` de los vectores, sobre ~20.000 de ellos
    /// repartidos por igual: lo que estima `hnsw::Codes::concentration`.
    fn concentration(&self, tx: &WriteTxn<'_>, count: u64) -> Result<f32> {
        let n = self.padded();
        let step = (count / 20_000).max(1);
        let (mut sum, mut buf) = (vec![0.0f64; n], vec![0.0f32; n]);
        let (mut seen, mut used, mut norms) = (0u64, 0u64, 0.0f64);
        self.store.for_each(tx, 0, |_, bytes| {
            if seen.is_multiple_of(step) {
                int8::Int8::parse(bytes, n)?.decode(&mut buf)?;
                for (s, &x) in sum.iter_mut().zip(&buf) {
                    *s += f64::from(x);
                }
                norms += quant::norm_sq_f64(&buf);
                used += 1;
            }
            seen += 1;
            Ok(())
        })?;
        let mean = sum.iter().map(|x| x * x).sum::<f64>() / used.max(1) as f64;
        Ok(if norms > 0.0 { (mean / norms) as f32 } else { 0.0 })
    }

    /// Entrena (o reentrena) el índice IVF, o construye el grafo, según
    /// `opts.index`. Necesita los vectores int8: `TrainNeedsVectors` si la
    /// colección está vacía o no guarda re-rank.
    pub fn train(&self, opts: &TrainOpts) -> Result<TrainReport> {
        let _in_use = self.enter_budget(super::budget::tick());
        if !self.info.rerank {
            return Err(Error::TrainNeedsVectors);
        }
        exrabitq::check_bits(opts.disk_bits)?;
        let n = self.padded();
        let mut tx = self.db.begin_write()?;
        let count = meta_u64(tx.get(NS_META, M_COUNT)?)?;
        if count == 0 {
            return Err(Error::TrainNeedsVectors);
        }
        let graph = match opts.index {
            IndexKind::Auto if (GRAPH_THRESHOLD..CONCENTRATED_GRAPH_THRESHOLD).contains(&count) => {
                count >= graph::threshold(self.concentration(&tx, count)?)
            }
            IndexKind::Auto => count >= GRAPH_THRESHOLD,
            IndexKind::Ivf => false,
            IndexKind::Graph => true,
        };
        let mut bits = meta_code_bits(tx.get(NS_META, M_CODE_BITS)?)?;
        if graph {
            let vectors = self.build_graph(&mut tx, &opts.graph)?;
            let nlist = meta_u32(tx.get(NS_META, M_NLIST)?)?;
            tx.commit()?;
            return Ok(TrainReport { index: IndexKind::Graph, nlist, sampled: 0, vectors, largest_list: 0, code_bits: bits });
        }
        // Los bits solo se suben aquí, donde se reescriben todos los códigos.
        // Con VECS (esquemas 2 y 3) no: el esquema 5 implica la región.
        let on_disk = count.saturating_mul(self.int8_len() as u64) > self.rerank_ram_max();
        let raise = on_disk && opts.disk_bits > bits && matches!(self.store, Store::Region(_));
        if raise {
            bits = opts.disk_bits;
        }
        let sqrt = quant::fmath::sqrt_f64(count as f64).round() as u32;
        let nlist = opts.nlist.unwrap_or(sqrt).clamp(1, MAX_NLIST.min(u32::try_from(count).unwrap_or(MAX_NLIST)));
        let want = (u64::from(nlist) * u64::from(opts.sample_per_list.max(1))).min(count) as usize;

        // 1. Muestra reservoir.
        let mut rng = SplitMix64::new(opts.seed);
        let mut sample: Vec<Vec<u8>> = Vec::with_capacity(want);
        let mut seen = 0u64;
        self.store.for_each(&tx, 0, |_, bytes| {
            seen += 1;
            if sample.len() < want {
                sample.push(bytes.to_vec());
            } else {
                let j = rng.next_u64() % seen;
                if (j as usize) < want {
                    sample[j as usize] = bytes.to_vec();
                }
            }
            Ok(())
        })?;

        // 2 y 3. k-means y centroides decuantizados.
        let raw = kmeans(&sample, n, nlist as usize, opts.iterations, opts.seed)?;
        let nlist = (raw.len() / n) as u32;
        let mut stored = Vec::with_capacity(raw.len());
        let mut encoded = Vec::with_capacity(nlist as usize);
        for c in raw.chunks(n) {
            let bytes = int8::encode(c, n)?;
            let start = stored.len();
            stored.resize(start + n, 0.0);
            int8::Int8::parse(&bytes, n)?.decode(&mut stored[start..])?;
            encoded.push(bytes);
        }
        let centroids = Centroids::from_f32(n, stored);

        // 4. Reasignación: códigos nuevos y lista de cada id.
        let mut codes: Vec<(u16, u64, Vec<u8>)> = Vec::with_capacity(count as usize);
        // En orden de id, que es el de VECS y el de LISTS: reescribir LISTS
        // en este orden toca cada hoja una vez.
        let mut assign: Vec<(u64, u16)> = Vec::with_capacity(count as usize);
        {
            let mut buf = vec![0.0f32; n];
            let mut residual = vec![0.0f32; n];
            self.store.for_each(&tx, 0, |id, bytes| {
                int8::Int8::parse(bytes, n)?.decode(&mut buf)?;
                let list = centroids.nearest(&buf);
                for ((r, x), c) in residual.iter_mut().zip(&buf).zip(centroids.get(usize::from(list))) {
                    *r = x - c;
                }
                let rnorm = quant::fmath::sqrt_f64(quant::norm_sq_f64(&residual));
                codes.push((list, id, exrabitq::encode_rotated(&residual, rnorm, bits)));
                assign.push((id, list));
                Ok(())
            })?;
        }
        codes.sort_unstable_by_key(|(l, id, _)| (*l, *id));

        tx.delete_range(NS_CENTROIDS, &[], &upper(2))?;
        for (l, bytes) in encoded.iter().enumerate() {
            tx.put(NS_CENTROIDS, &(l as u16).to_be_bytes(), bytes)?;
        }
        tx.delete_range(NS_CODES, &[], &upper(10))?;
        let mut sizes = vec![0u64; nlist as usize];
        for (l, id, code) in &codes {
            tx.put(NS_CODES, &code_key(*l, *id), code)?;
            sizes[usize::from(*l)] += 1;
        }
        // Vaciar y volver a llenar, no sobrescribir: `delete_range` desengancha
        // subárboles enteros y los `put` en orden de id entran por el camino de
        // anexado. Sobrescribir clave a clave un árbol tan denso (cientos de
        // entradas por hoja) costaba diez veces más.
        tx.delete_range(NS_LISTS, &[], &upper(8))?;
        for (id, l) in &assign {
            tx.put(NS_LISTS, &id_key(*id), &encode_list(*l))?;
        }
        tx.put(NS_META, M_NLIST, &nlist.to_le_bytes())?;
        tx.put(NS_META, M_N_AT_LAST_TRAIN, &count.to_le_bytes())?;
        if raise {
            // Una base del 4 pasa al 5; la del 6 se queda en el 6, que admite
            // cualquier número de bits.
            if !self.compact {
                tx.put(NS_META, M_SCHEMA, &EXT_SCHEMA.to_le_bytes())?;
            }
            tx.put(NS_META, M_CODE_BITS, &[bits])?;
        }
        super::graph::remove(&mut tx)?;
        tx.commit()?;
        Ok(TrainReport {
            index: IndexKind::Ivf,
            nlist,
            sampled: sample.len() as u64,
            vectors: codes.len() as u64,
            largest_list: sizes.iter().copied().max().unwrap_or(0),
            code_bits: bits,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Chunk, CollectionOpts, SourceRef};
    use super::*;
    use crate::quant::Metric;
    use crate::storage::MemStorage;

    /// La concentración medida al entrenar, la que estiman los códigos del
    /// grafo y la de los datos coinciden, y deciden el umbral.
    #[test]
    fn concentration_matches_the_data_and_the_codes() {
        let (n, dim) = (3000, 64);
        // Con `v = (b, ruido)` normalizado, la media es casi solo el eje.
        for (bias, lo, hi) in [(0.0f32, 0.0, 0.05), (1.0, 0.45, 0.55), (3.0, 0.85, 0.95)] {
            let mut r = SplitMix64::new(5);
            let vs: Vec<Vec<f32>> = (0..n)
                .map(|_| {
                    let mut v: Vec<f32> = (0..dim).map(|_| (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32 - 0.5).collect();
                    let norm = quant::norm_sq_f64(&v).sqrt() as f32;
                    v.iter_mut().for_each(|x| *x /= norm);
                    v[0] += bias;
                    v
                })
                .collect();
            for metric in [Metric::Cosine, Metric::Dot, Metric::L2] {
                let c = Collection::create(Box::new(MemStorage::new()), CollectionOpts::new("m", dim as u32, metric)).unwrap();
                let chunks: Vec<Chunk<'_>> = vs.iter().map(|v| Chunk { embedding: v, text: "", span: (0, 0) }).collect();
                c.insert(&SourceRef { uri: "a", content_hash: [0; 32], indexed_at: 0 }, &chunks).unwrap();
                let tx = c.db.begin_write().unwrap();
                let got = c.concentration(&tx, n as u64).unwrap();
                assert!((lo..hi).contains(&got), "{metric:?} {bias}: {got}");
                let mut data = Vec::new();
                c.store.for_each(&tx, 0, |_, b| { data.extend_from_slice(b); Ok(()) }).unwrap();
                let codes = super::super::hnsw::Codes::build(&data, dim, metric, 16, 1, 2).unwrap();
                assert!((codes.concentration() - got).abs() < 0.03, "{metric:?} {bias}: {} y {got}", codes.concentration());
                let want = if bias > 2.0 { CONCENTRATED_GRAPH_THRESHOLD } else { GRAPH_THRESHOLD };
                assert_eq!(graph::threshold(got), want);
            }
        }
    }
}
