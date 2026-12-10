//! `Collection::train` (`diseno-vectorial.md` §5.4): explícito, nunca
//! automático, y en una sola transacción.
//!
//! 1. Muestra reservoir de VECS (`sample_per_list × nlist` vectores int8).
//! 2. k-means sobre la muestra.
//! 3. Centroides a int8, y se trabaja con los **decuantizados** desde aquí.
//! 4. Cada vector se reasigna a su centroide más cercano y su código se
//!    recalcula sobre el residuo. Los códigos se reescriben ordenados por
//!    `[lista][id]`, así que el árbol los recibe como anexados. La lista de
//!    cada id va en LISTS (esquema 2), así que VECS no se reescribe.
//!
//! Con [`IndexKind::Graph`] no se toca el IVF: se construye el grafo HNSW
//! sobre VECS (`graph.rs`). Entrenar IVF borra el grafo que hubiera.
//!
//! El residuo sale del int8 guardado, no del `f32` original, que ya no
//! existe: el código entrenado codifica la aproximación int8 del vector. El
//! error que añade (~3·10⁻⁴ en un coseno) queda muy por debajo del de
//! RaBitQ, y el re-rank sigue siendo contra el mismo int8.

use std::vec::Vec;

use super::ivf::{kmeans, Centroids, MAX_NLIST};
use super::records::*;
use super::graph::GRAPH_THRESHOLD;
use super::hnsw::Params;
use super::{meta_u32, meta_u64, Collection, M_COUNT, M_NLIST, M_N_AT_LAST_TRAIN};
use crate::quant::rng::SplitMix64;
use crate::quant::{self, int8, rabitq};
use crate::{Error, Result};

/// Qué índice construye [`Collection::train`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    /// Grafo desde [`GRAPH_THRESHOLD`] vectores; IVF por debajo.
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
}

impl Collection {
    /// Entrena (o reentrena) el índice IVF, o construye el grafo, según
    /// `opts.index`. Necesita los vectores int8: `TrainNeedsVectors` si la
    /// colección está vacía o no guarda re-rank.
    pub fn train(&self, opts: &TrainOpts) -> Result<TrainReport> {
        let _in_use = self.enter_budget(super::budget::tick());
        if !self.info.rerank {
            return Err(Error::TrainNeedsVectors);
        }
        let n = self.padded();
        let int8_len = self.int8_len();
        let mut tx = self.db.begin_write()?;
        let count = meta_u64(tx.get(NS_META, M_COUNT)?)?;
        if count == 0 {
            return Err(Error::TrainNeedsVectors);
        }
        let graph = match opts.index {
            IndexKind::Auto => count >= GRAPH_THRESHOLD,
            IndexKind::Ivf => false,
            IndexKind::Graph => true,
        };
        if graph {
            let vectors = self.build_graph(&mut tx, &opts.graph)?;
            let nlist = meta_u32(tx.get(NS_META, M_NLIST)?)?;
            tx.commit()?;
            return Ok(TrainReport { index: IndexKind::Graph, nlist, sampled: 0, vectors, largest_list: 0 });
        }
        let sqrt = quant::fmath::sqrt_f64(count as f64).round() as u32;
        let nlist = opts.nlist.unwrap_or(sqrt).clamp(1, MAX_NLIST.min(u32::try_from(count).unwrap_or(MAX_NLIST)));
        let want = (u64::from(nlist) * u64::from(opts.sample_per_list.max(1))).min(count) as usize;

        // 1. Muestra reservoir.
        let mut rng = SplitMix64::new(opts.seed);
        let mut sample: Vec<Vec<u8>> = Vec::with_capacity(want);
        let mut seen = 0u64;
        {
            let mut cur = tx.scan(NS_VECS, &[], &upper(8))?;
            while let Some((_, v)) = cur.next()? {
                let bytes = decode_vec(&v, int8_len)?;
                seen += 1;
                if sample.len() < want {
                    sample.push(bytes.to_vec());
                } else {
                    let j = rng.next_u64() % seen;
                    if (j as usize) < want {
                        sample[j as usize] = bytes.to_vec();
                    }
                }
            }
        }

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
            let mut cur = tx.scan(NS_VECS, &[], &upper(8))?;
            while let Some((k, v)) = cur.next()? {
                let id = parse_id_key(&k, NS_VECS)?;
                let bytes = decode_vec(&v, int8_len)?;
                int8::Int8::parse(bytes, n)?.decode(&mut buf)?;
                let list = centroids.nearest(&buf);
                for ((r, x), c) in residual.iter_mut().zip(&buf).zip(centroids.get(usize::from(list))) {
                    *r = x - c;
                }
                let rnorm = quant::fmath::sqrt_f64(quant::norm_sq_f64(&residual));
                codes.push((list, id, rabitq::encode_rotated(&residual, rnorm)));
                assign.push((id, list));
            }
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
        super::graph::remove(&mut tx)?;
        tx.commit()?;
        Ok(TrainReport {
            index: IndexKind::Ivf,
            nlist,
            sampled: sample.len() as u64,
            vectors: codes.len() as u64,
            largest_list: sizes.iter().copied().max().unwrap_or(0),
        })
    }
}
