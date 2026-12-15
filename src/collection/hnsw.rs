//! Grafo HNSW (Malkov y Yashunin, 2016) sobre los vectores int8 del re-rank.
//!
//! Los nodos son las posiciones de los vectores en un bloque contiguo de
//! registros int8 (`quant::int8`, `len` bytes cada uno), el mismo formato que
//! [`Vecs`](super::hot::Vecs). La puntuación es «mayor es mejor», como en el
//! resto de la búsqueda: `⟨v, q⟩` en `Dot` y `Cosine`, `−‖v − q‖²` en `L2`.
//!
//! Construcción en paralelo, al estilo de hnswlib: un cerrojo por nodo para
//! sus listas de vecinos, y uno global solo para el nodo que sube el nivel
//! del punto de entrada. Al terminar, el grafo se congela en un arreglo plano
//! sin cerrojos para buscar.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::vec::Vec;

use crate::quant::int8::{self, Int8};
use crate::quant::rabitq::{self, Code};
use crate::quant::rng::SplitMix64;
use crate::quant::Metric;
use crate::{Error, Result};

/// Relleno de las listas de vecinos del nivel 0.
const NONE: u32 = u32::MAX;

/// Nivel máximo de un nodo. Con `m` = 16, llegar a 16 tiene probabilidad
/// 16⁻¹⁶: el tope nunca se alcanza en la práctica.
const MAX_LEVEL: usize = 16;

/// Parámetros de construcción.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    /// Vecinos por nodo en los niveles altos; el nivel 0 admite `2·m`.
    pub m: usize,
    /// Anchura de la búsqueda al insertar.
    pub ef_construction: usize,
    /// Semilla del sorteo de niveles.
    pub seed: u64,
}

impl Default for Params {
    fn default() -> Self {
        Self { m: 16, ef_construction: 128, seed: 0x6B69_6F6B_7548_4E53 }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `x` como `u32` con el orden de `f32::total_cmp`.
fn total_order(x: f32) -> u32 {
    let b = x.to_bits();
    if b >> 31 == 1 { !b } else { b | 1 << 31 }
}

fn from_total_order(u: u32) -> f32 {
    f32::from_bits(if u >> 31 == 1 { u & !(1 << 31) } else { !u })
}

/// Clave de montículo: la puntuación manda y, a igualdad, el nodo.
fn key(s: f32, id: u32) -> u64 {
    (u64::from(total_order(s)) << 32) | u64::from(id)
}

fn unkey(k: u64) -> (u32, f32) {
    (k as u32, from_total_order((k >> 32) as u32))
}

/// Los vectores sobre los que se construye y se busca.
#[derive(Clone, Copy)]
pub struct Space<'a> {
    data: &'a [u8],
    len: usize,
    dim: usize,
    metric: Metric,
    /// `‖v‖²` por nodo con `L2`; vacío con las otras métricas.
    norms: &'a [f32],
}

impl<'a> Space<'a> {
    fn n(&self) -> usize {
        self.data.len() / self.len
    }

    fn vec(&self, i: u32) -> Option<Int8<'a>> {
        let at = i as usize * self.len;
        Int8::parse(self.data.get(at..at + self.len)?, self.dim).ok()
    }

    /// Puntuación del nodo `i` frente a `q`.
    fn score(&self, i: u32, q: &Q) -> f32 {
        let Some(v) = self.vec(i) else { return f32::NEG_INFINITY };
        let d = v.dot_i16(&q.v) as f32 * v.scale * q.scale;
        match self.metric {
            Metric::L2 => -(self.norm(i) + q.norm - 2.0 * d).max(0.0),
            Metric::Dot | Metric::Cosine => d,
        }
    }

    fn norm(&self, i: u32) -> f32 {
        self.norms.get(i as usize).copied().unwrap_or(0.0)
    }

    /// El nodo `i` como consulta.
    fn as_query(&self, i: u32, q: &mut Q) {
        match self.vec(i) {
            Some(v) => {
                v.widen(&mut q.v);
                q.scale = v.scale;
            }
            None => {
                q.v.clear();
                q.scale = 0.0;
            }
        }
        q.norm = self.norm(i);
    }

    fn prefetch(&self, i: u32) {
        let at = i as usize * self.len;
        if let Some(b) = self.data.get(at..at + self.len) {
            super::search::prefetch(b);
        }
    }

}

/// Consulta cuantizada a `i16` (`int8::quantize_query`): `qᵢ ≈ scale·v[i]`,
/// y `norm = ‖q‖²` para L2.
#[derive(Default)]
struct Q {
    v: Vec<i16>,
    scale: f32,
    norm: f32,
}

/// Memoria de trabajo de una búsqueda; se reutiliza entre consultas.
pub struct Scratch {
    /// Marca de visita por nodo: visitado si vale `mark`.
    seen: Vec<u32>,
    mark: u32,
    cand: BinaryHeap<u64>,
    best: BinaryHeap<Reverse<u64>>,
    nbrs: Vec<u32>,
    /// Puntuaciones calculadas desde que se creó.
    pub evals: u64,
}

impl Scratch {
    pub fn new(n: usize) -> Self {
        Self { seen: std::vec![0; n], mark: 0, cand: BinaryHeap::new(), best: BinaryHeap::new(), nbrs: Vec::new(), evals: 0 }
    }

    fn next_mark(&mut self, n: usize) {
        if self.seen.len() < n {
            self.seen.resize(n, 0);
        }
        self.mark = self.mark.wrapping_add(1);
        if self.mark == 0 {
            self.seen.fill(0);
            self.mark = 1;
        }
    }
}

/// Cómo se puntúa un nodo frente a la consulta en curso.
trait Scorer {
    /// Vecinos por delante a los que se pide el vector mientras se puntúa
    /// uno. Pedirlos todos de golpe desborda los búferes de fallos de la
    /// caché; cuantas más líneas ocupa un nodo, menos por delante (medido a
    /// 1M con D = 384).
    const AHEAD: usize;
    fn n(&self) -> usize;
    fn score(&self, i: u32) -> f32;
    /// Pide a la caché lo que leerá `score(i)`.
    fn prefetch(&self, i: u32);
}

/// Con el vector int8 y la consulta en `i16`.
struct Exact<'s, 'a> {
    sp: &'s Space<'a>,
    q: &'s Q,
}

impl Scorer for Exact<'_, '_> {
    const AHEAD: usize = 4;
    fn n(&self) -> usize {
        self.sp.n()
    }

    fn score(&self, i: u32) -> f32 {
        self.sp.score(i, self.q)
    }

    fn prefetch(&self, i: u32) {
        self.sp.prefetch(i);
    }
}

/// Códigos RaBitQ de 1 bit de cada nodo, respecto al más cercano de unos
/// pocos centroides (k-means): lo que recorre [`Hnsw::walk`] en vez de los
/// int8. El residuo respecto a un centroide cercano es mucho más corto que
/// el vector, y el error de la estimación crece con su norma: con un centro
/// único (la media), datos agrupados daban recall@10 de 0,6 con `ef` = 128.
///
/// Un registro por nodo, alineados a 64 bytes:
/// `[bits D/8][unos u32][escala f32][centroide u32][‖v‖² f32]` (LE), con
/// relleno hasta un múltiplo de 64. A D = 384 es exactamente una línea de
/// caché: puntuar un nodo es un solo fallo.
///
/// # Consulta centrada
///
/// El error de la estimación de `⟨r, q⟩` crece también con la norma de la
/// consulta. Con producto escalar y coseno, que no usan `‖v‖²`, su campo
/// guarda `⟨r, u⟩`, con `u` el eje de los datos ([`axis`]). Como
/// `⟨r, q⟩ = ⟨r, q − α·u⟩ + α·⟨r, u⟩` con `α = ⟨q, u⟩`, solo se estima la
/// parte de la consulta perpendicular al eje. Con los modelos que concentran
/// los vectores en un cono (e5) esa parte mide ~0,5 en vez de 1, y el
/// recorrido se equivoca la mitad.
pub struct Codes {
    dim: usize,
    /// El eje `u`, si los registros llevan `⟨r, u⟩` en vez de `‖v‖²`.
    axis: Option<Vec<f32>>,
    /// `nc × dim`.
    centroids: Vec<f32>,
    /// `‖c‖²` de cada centroide.
    cnorm: Vec<f32>,
    /// El representante de cada centroide, por donde entra la búsqueda: el
    /// nodo de su lista más cercano a él, o [`NONE`] si está vacía. Sale de
    /// los registros, así que no se guarda.
    reps: Vec<u32>,
    /// Ver [`concentration`](Self::concentration).
    concentration: f32,
    n: usize,
    stride: usize,
    /// Registros desde `base`, que es donde `buf` queda alineado a 64.
    buf: Vec<u8>,
    base: usize,
}

/// El eje de los datos: la media de los centroides, con norma 1. Sale de
/// ellos, así que no se guarda. `None` si la media es nula.
fn axis(centroids: &[f32], dim: usize) -> Option<Vec<f32>> {
    let mut sum = std::vec![0.0f64; dim];
    for c in centroids.chunks_exact(dim) {
        for (s, &x) in sum.iter_mut().zip(c) {
            *s += f64::from(x);
        }
    }
    let norm = sum.iter().map(|x| x * x).sum::<f64>().sqrt();
    (norm.is_finite() && norm > 0.0).then(|| sum.iter().map(|x| (x / norm) as f32).collect())
}

/// Bytes de un registro sin relleno.
fn record_len(dim: usize) -> usize {
    dim / 8 + 16
}

/// Representantes de centroides por los que entra cada búsqueda, además del
/// nodo al que llevan los niveles altos. Con 600.000 vectores e5 y `ef` 128,
/// el recall@10 pasa de 0,69 a 0,77; con más entradas apenas mejora.
const ENTRIES: usize = 32;

/// Centroides por defecto para `n` nodos: `√n`, entre 1 y 256. Cada
/// consulta calcula su producto con todos (~10 µs con 256 a D = 384).
pub fn default_centroids(n: usize) -> usize {
    ((n as f64).sqrt().round() as usize).clamp(1, 256)
}

impl Codes {
    fn alloc(dim: usize, n: usize) -> Self {
        let stride = record_len(dim).div_ceil(64) * 64;
        let buf = std::vec![0u8; n * stride + 64];
        let base = buf.as_ptr().align_offset(64).min(64);
        Self { dim, axis: None, centroids: Vec::new(), cnorm: Vec::new(), reps: Vec::new(), concentration: 0.0, n, stride, buf, base }
    }

    fn rec(&self, i: u32) -> Option<&[u8]> {
        let at = self.base + i as usize * self.stride;
        self.buf.get(at..at + record_len(self.dim))
    }

    /// Codifica los registros int8 de `data` (dimensión `dim`, múltiplo de
    /// 64 y ya rotada) respecto a `nc` centroides de k-means sobre una
    /// muestra, con `threads` hilos. Con una métrica que no sea L2, centrados.
    pub fn build(data: &[u8], dim: usize, metric: Metric, nc: usize, seed: u64, threads: usize) -> Result<Self> {
        let len = int8::encoded_len(dim);
        if dim == 0 || !dim.is_multiple_of(64) || !data.len().is_multiple_of(len) {
            return Err(Error::CodeLength { expected: len as u32, found: data.len() as u32 });
        }
        let n = data.len() / len;
        let mut codes = Self::alloc(dim, n);
        if n == 0 {
            return Ok(codes);
        }
        // Muestra: 64 por centroide, repartida por todo `data`.
        let want = (nc.max(1) * 64).min(n);
        let sample: Vec<Vec<u8>> = (0..want).filter_map(|j| data.get(j * n / want * len..(j * n / want + 1) * len).map(<[u8]>::to_vec)).collect();
        let raw = super::ivf::kmeans(&sample, dim, nc.max(1).min(u16::MAX as usize), 10, seed)?;
        let cs = super::ivf::Centroids::from_f32(dim, raw.clone());
        codes.axis = if metric == Metric::L2 { None } else { axis(&raw, dim) };
        codes.centroids = raw;
        let axis = codes.axis.as_deref();
        let (stride, rl) = (codes.stride, record_len(dim));
        let region = &mut codes.buf[codes.base..codes.base + n * stride];
        let per = n.div_ceil(threads.max(1));
        let failed = Mutex::new(None);
        std::thread::scope(|s| {
            for (t, out) in region.chunks_mut(per * stride).enumerate() {
                let (cs, failed) = (&cs, &failed);
                s.spawn(move || {
                    let mut v = std::vec![0.0f32; dim];
                    for (j, rec) in out.chunks_exact_mut(stride).enumerate() {
                        let i = t * per + j;
                        let r = Int8::parse(&data[i * len..(i + 1) * len], dim).and_then(|x| x.decode(&mut v));
                        if let Err(e) = r {
                            *lock(failed) = Some(e);
                            return;
                        }
                        let l = cs.nearest(&v);
                        let mut extra = crate::quant::dot(&v, &v);
                        for (x, &c) in v.iter_mut().zip(cs.get(usize::from(l))) {
                            *x -= c;
                        }
                        if let Some(u) = axis {
                            extra = crate::quant::dot(&v, u);
                        }
                        let code = rabitq::encode_rotated(&v, crate::quant::norm_sq_f64(&v).sqrt());
                        let f = match Code::parse(&code, dim) {
                            Ok(c) => c.factors(),
                            Err(e) => {
                                *lock(failed) = Some(e);
                                return;
                            }
                        };
                        let bits = &code[..dim / 8];
                        rec[..dim / 8].copy_from_slice(bits);
                        let tail = &mut rec[dim / 8..rl];
                        tail[..4].copy_from_slice(&f.ones().to_le_bytes());
                        tail[4..8].copy_from_slice(&f.scale().to_le_bytes());
                        tail[8..12].copy_from_slice(&u32::from(l).to_le_bytes());
                        tail[12..16].copy_from_slice(&extra.to_le_bytes());
                    }
                });
            }
        });
        match failed.into_inner().unwrap_or_else(PoisonError::into_inner) {
            Some(e) => Err(e),
            None => {
                codes.summarize();
                Ok(codes)
            }
        }
    }

    /// Si los registros llevan `⟨r, u⟩` (ver [`Codes`]).
    pub fn centered(&self) -> bool {
        self.axis.is_some()
    }

    /// RAM que ocupan.
    pub fn bytes(&self) -> usize {
        self.buf.len() + self.centroids.len() * 4
    }

    /// Nodos codificados.
    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    fn nc(&self) -> usize {
        self.centroids.len() / self.dim.max(1)
    }

    /// `[dim u32][n u32][nc u32][centroides nc × dim f32][registros n × (D/8 + 16)]`, LE.
    pub fn to_bytes(&self) -> Vec<u8> {
        let rl = record_len(self.dim);
        let mut out = Vec::with_capacity(12 + self.centroids.len() * 4 + self.n * rl);
        for x in [self.dim, self.n, self.nc()] {
            out.extend_from_slice(&(x as u32).to_le_bytes());
        }
        for c in &self.centroids {
            out.extend_from_slice(&c.to_le_bytes());
        }
        for i in 0..self.n as u32 {
            out.extend_from_slice(self.rec(i).unwrap_or(&[]));
        }
        out
    }

    /// Lee lo que escribe [`to_bytes`](Self::to_bytes), para dimensión `dim`.
    /// `centered` dice si el último campo de cada registro es `⟨r, u⟩`: quien
    /// los guarda lo anota fuera.
    pub fn from_bytes(b: &[u8], dim: usize, centered: bool) -> Result<Self> {
        let bad = Error::CorruptRecord { ns: super::records::NS_GRAPH };
        let (head, rest) = b.split_at_checked(12).ok_or(bad)?;
        let (w, _) = head.as_chunks::<4>();
        let [d, n, nc] = [w[0], w[1], w[2]].map(|x| u32::from_le_bytes(x) as usize);
        let rl = record_len(dim);
        if d != dim || dim == 0 || !dim.is_multiple_of(64) || nc == 0 || rest.len() != nc * dim * 4 + n * rl {
            return Err(bad);
        }
        let (centroids, recs) = rest.split_at(nc * dim * 4);
        let mut codes = Self::alloc(dim, n);
        codes.centroids = centroids.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
        if centered {
            codes.axis = Some(axis(&codes.centroids, dim).ok_or(bad)?);
        }
        for (i, rec) in recs.chunks_exact(rl).enumerate() {
            let list = u32::from_le_bytes([rec[dim / 8 + 8], rec[dim / 8 + 9], rec[dim / 8 + 10], rec[dim / 8 + 11]]);
            if list as usize >= nc {
                return Err(bad);
            }
            let at = codes.base + i * codes.stride;
            codes.buf[at..at + rl].copy_from_slice(rec);
        }
        codes.summarize();
        Ok(codes)
    }

    /// Rellena lo que sale de los centroides y los registros: `cnorm`, `reps`
    /// y `concentration`. La escala de un código es `‖r‖` entre el coseno de
    /// `r` con sus signos, que vale casi siempre ~√(2/π): la menor escala de
    /// una lista es la del nodo más cercano al centroide.
    fn summarize(&mut self) {
        let dim = self.dim.max(1);
        self.cnorm = self.centroids.chunks_exact(dim).map(|c| crate::quant::dot(c, c)).collect();
        let mut best = std::vec![(f32::INFINITY, NONE); self.nc()];
        let mut size = std::vec![0u32; self.nc()];
        let mut norms = 0.0f64;
        for i in 0..self.n as u32 {
            let Some((w, _)) = self.rec(i).and_then(|r| r.get(self.dim / 8..record_len(self.dim))).map(<[u8]>::as_chunks::<4>) else { continue };
            let [_, scale, list, _] = w else { continue };
            let (scale, l) = (f32::from_le_bytes(*scale), u32::from_le_bytes(*list) as usize);
            if let (Some(b), Some(s), Some(&c)) = (best.get_mut(l), size.get_mut(l), self.cnorm.get(l)) {
                if scale < b.0 {
                    *b = (scale, i);
                }
                *s += 1;
                norms += f64::from(c) + f64::from(scale).powi(2) * std::f64::consts::FRAC_2_PI;
            }
        }
        self.reps = best.into_iter().map(|b| b.1).collect();
        let mut sum = std::vec![0.0f64; dim];
        for (c, &s) in self.centroids.chunks_exact(dim).zip(&size) {
            for (a, &x) in sum.iter_mut().zip(c) {
                *a += f64::from(s) * f64::from(x);
            }
        }
        let mean = sum.iter().map(|x| x * x).sum::<f64>() / (self.n.max(1) as f64);
        self.concentration = if norms > 0.0 { (mean / norms) as f32 } else { 0.0 };
    }

    /// Cuánto se concentran los vectores alrededor de su media, de 0 a 1:
    /// `‖media‖² / media de ‖v‖²`, estimado con los centroides y los códigos.
    /// Con MiniLM sale ~0,04; con e5, que los mete en un cono, 0,7–0,85.
    pub fn concentration(&self) -> f32 {
        self.concentration
    }

    /// Los representantes de los `m` centroides más cercanos a la consulta,
    /// con `cq` = `⟨c, q⟩` de cada uno.
    fn entries(&self, cq: &[f32], l2: bool, m: usize) -> Vec<u32> {
        let near = |(&ip, &n): (&f32, &f32)| if l2 { 2.0 * ip - n } else { ip };
        let mut order: Vec<(f32, u32)> = cq.iter().zip(&self.cnorm).map(near).zip(self.reps.iter().copied()).filter(|e| e.1 != NONE).collect();
        let by = |a: &(f32, u32), b: &(f32, u32)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
        if m < order.len() {
            order.select_nth_unstable_by(m, by);
            order.truncate(m);
        }
        order.into_iter().map(|e| e.1).collect()
    }
}

/// Con el código de 1 bit: una estimación, no la puntuación exacta.
struct Bits<'a> {
    codes: &'a Codes,
    q: &'a rabitq::Query,
    /// `⟨c, q⟩` de cada centroide.
    cq: &'a [f32],
    /// `‖q‖²`, para L2.
    qn: f32,
    l2: bool,
    /// `⟨q, u⟩` si los códigos están centrados, y 0 si no.
    alpha: f32,
}

impl Scorer for Bits<'_> {
    const AHEAD: usize = 8;

    fn n(&self) -> usize {
        self.codes.n
    }

    fn score(&self, i: u32) -> f32 {
        let d8 = self.codes.dim / 8;
        let Some(rec) = self.codes.rec(i) else { return f32::NEG_INFINITY };
        let (bits, tail) = rec.split_at(d8);
        let (w, _) = tail.as_chunks::<4>();
        let [ones, scale, list, extra] = [w[0], w[1], w[2], w[3]];
        let est = self.q.estimate_parts(bits, u32::from_le_bytes(ones), f32::from_le_bytes(scale));
        let ip = self.cq.get(u32::from_le_bytes(list) as usize).copied().unwrap_or(0.0) + est;
        let extra = f32::from_le_bytes(extra);
        if self.l2 { -(extra + self.qn - 2.0 * ip).max(0.0) } else { ip + self.alpha * extra }
    }

    fn prefetch(&self, i: u32) {
        if let Some(r) = self.codes.rec(i) {
            super::search::prefetch(r);
        }
    }
}

/// Con la puntuación que da quien llama ([`Hnsw::walk_with`]).
struct Given<F, P> {
    n: usize,
    f: F,
    p: P,
}

impl<F: Fn(u32) -> f32, P: Fn(u32)> Scorer for Given<F, P> {
    const AHEAD: usize = 8;

    fn n(&self) -> usize {
        self.n
    }

    fn score(&self, i: u32) -> f32 {
        (self.f)(i)
    }

    fn prefetch(&self, i: u32) {
        (self.p)(i);
    }
}

/// Búsqueda en un nivel desde `entries` con anchura `ef`: los mejores nodos
/// encontrados, de mayor a menor puntuación. `links` escribe en el búfer los
/// vecinos de un nodo en este nivel.
fn search_layer<S: Scorer>(
    sc: &S,
    st: &mut Scratch,
    entries: &[(u32, f32)],
    ef: usize,
    mut links: impl FnMut(u32, &mut Vec<u32>),
) -> Vec<(u32, f32)> {
    st.next_mark(sc.n());
    let Scratch { seen, mark, cand, best, nbrs, evals } = st;
    let mark = *mark;
    cand.clear();
    best.clear();
    for &(e, s) in entries {
        if let Some(m) = seen.get_mut(e as usize)
            && *m != mark
        {
            *m = mark;
            cand.push(key(s, e));
            best.push(Reverse(key(s, e)));
        }
    }
    while best.len() > ef {
        best.pop();
    }
    while let Some(c) = cand.pop() {
        let (id, s) = unkey(c);
        let worst = best.peek().map_or(f32::NEG_INFINITY, |r| unkey(r.0).1);
        if best.len() >= ef && s < worst {
            break;
        }
        nbrs.clear();
        links(id, nbrs);
        // Solo los no visitados, marcados ya; luego se puntúan con la
        // precarga `S::AHEAD` vecinos por delante.
        nbrs.retain(|&nb| match seen.get_mut(nb as usize) {
            Some(m) if *m != mark => {
                *m = mark;
                true
            }
            _ => false,
        });
        for &nb in nbrs.iter().take(S::AHEAD) {
            sc.prefetch(nb);
        }
        for j in 0..nbrs.len() {
            let nb = nbrs[j];
            if let Some(&next) = nbrs.get(j + S::AHEAD) {
                sc.prefetch(next);
            }
            *evals += 1;
            let s = sc.score(nb);
            let worst = best.peek().map_or(f32::NEG_INFINITY, |r| unkey(r.0).1);
            if best.len() < ef || s > worst {
                cand.push(key(s, nb));
                best.push(Reverse(key(s, nb)));
                if best.len() > ef {
                    best.pop();
                }
            }
        }
    }
    let mut out: Vec<(u32, f32)> = best.drain().map(|r| unkey(r.0)).collect();
    out.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

/// Paso voraz en un nivel alto: se mueve al mejor vecino mientras mejore.
fn greedy(sc: &impl Scorer, mut cur: (u32, f32), buf: &mut Vec<u32>, mut links: impl FnMut(u32, &mut Vec<u32>)) -> (u32, f32) {
    loop {
        buf.clear();
        links(cur.0, buf);
        let before = cur.0;
        for &nb in buf.iter() {
            let s = sc.score(nb);
            if s > cur.1 {
                cur = (nb, s);
            }
        }
        if cur.0 == before {
            return cur;
        }
    }
}

/// Heurística de selección de vecinos: de `cands` (de mayor a menor
/// puntuación frente al nodo base), se queda con uno si está más cerca del
/// base que de todos los ya elegidos. Así las aristas apuntan en
/// direcciones distintas y el grafo sigue conectado entre grupos.
fn select(sp: &Space<'_>, cands: &[(u32, f32)], m: usize, buf: &mut Q) -> Vec<u32> {
    let mut kept: Vec<u32> = Vec::with_capacity(m);
    for &(c, s) in cands {
        if kept.len() == m {
            break;
        }
        sp.as_query(c, buf);
        if kept.iter().all(|&r| sp.score(r, buf) < s) {
            kept.push(c);
        }
    }
    kept
}

/// Nivel de un nodo: geométrico de razón `1/m`, sorteado a partir de la
/// semilla y del propio nodo para que no dependa del orden de inserción.
fn level_of(i: u32, p: &Params) -> usize {
    let mut r = SplitMix64::new(p.seed ^ u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    // 53 bits a (0, 1].
    let u = ((r.next_u64() >> 11) as f64 + 1.0) / (1u64 << 53) as f64;
    let ml = 1.0 / (p.m.max(2) as f64).ln();
    ((-u.ln() * ml) as usize).min(MAX_LEVEL)
}

/// Hace que todo nodo sea alcanzable en el nivel 0 desde `entry`. La
/// heurística de [`select`] poda aristas, y con puntos casi duplicados
/// quedan nodos sin ninguna de entrada, o grupos pequeños que solo se
/// apuntan entre sí (dos nodos de 2.000 con M = 8, en una de cada 40
/// construcciones): inalcanzables para siempre.
///
/// Un BFS desde `entry` marca lo alcanzable. Cada nodo que no lo es se
/// añade a la lista de su vecino más cercano que sí lo sea (el primero de
/// la suya), en un hueco libre o, buscando desde el final, en lugar de uno
/// con otras entradas; y el BFS sigue desde él. Si ninguno de sus vecinos
/// es alcanzable, se prueba con la lista de `entry`. Sustituir puede dejar
/// inalcanzable al sustituido si sus otras entradas venían de nodos sin
/// alcanzar; por eso se repite, unas pocas pasadas como mucho.
fn repair(base: &mut [u32], m0: usize, entry: u32) {
    let n = base.len() / m0.max(1);
    if n == 0 {
        return;
    }
    let mut indeg = std::vec![0u32; n];
    for &x in base.iter() {
        if let Some(d) = indeg.get_mut(x as usize) {
            *d += 1;
        }
    }
    let list = |base: &[u32], i: usize| -> Vec<u32> { base[i * m0..(i + 1) * m0].iter().copied().take_while(|&x| x != NONE).collect() };
    // Marca lo alcanzable desde `from` que aún no lo estaba.
    let spread = |base: &[u32], seen: &mut [bool], from: usize| {
        let mut stack = std::vec![from];
        seen[from] = true;
        while let Some(i) = stack.pop() {
            for &x in base[i * m0..(i + 1) * m0].iter().take_while(|&&x| x != NONE) {
                if let Some(s) = seen.get_mut(x as usize)
                    && !*s
                {
                    *s = true;
                    stack.push(x as usize);
                }
            }
        }
    };
    // Mete `i` en la lista de `host`, si cabe.
    let place = |base: &mut [u32], indeg: &mut [u32], host: usize, i: usize| -> bool {
        let slots = &mut base[host * m0..(host + 1) * m0];
        let slot = match slots.iter().position(|&x| x == NONE) {
            Some(at) => at,
            None => match slots.iter().rposition(|&x| indeg.get(x as usize).is_some_and(|&d| d > 1)) {
                Some(at) => {
                    indeg[slots[at] as usize] -= 1;
                    at
                }
                None => return false,
            },
        };
        slots[slot] = i as u32;
        indeg[i] += 1;
        true
    };
    for _ in 0..4 {
        let mut seen = std::vec![false; n];
        spread(base, &mut seen, entry as usize);
        if seen.iter().all(|&s| s) {
            return;
        }
        for i in 0..n {
            if seen[i] {
                continue;
            }
            let hosts: Vec<u32> = list(base, i).into_iter().filter(|&x| seen.get(x as usize).copied().unwrap_or(false)).collect();
            let placed = hosts.iter().any(|&h| place(base, &mut indeg, h as usize, i)) || place(base, &mut indeg, entry as usize, i);
            if placed {
                spread(base, &mut seen, i);
            }
        }
    }
}

/// Vecinos del nivel 0, compactos: `m0` por nodo en un hueco fijo de
/// `stride` bytes, cada vecino en `bits` bits, los justos para numerar los
/// nodos y el relleno ([`Links::end`], todo unos). Con 1M de nodos y M = 16
/// son 20 bits: 80 B por nodo en vez de 128 con `u32`. El hueco fijo es a
/// propósito: con desplazamientos por nodo (sin relleno, ~62 B) cada
/// expansión eran dos fallos de caché encadenados, y la búsqueda perdía un
/// 13 %.
struct Links {
    bits: u32,
    m0: usize,
    stride: usize,
    /// Los huecos, en little endian, más 8 bytes de relleno para leer
    /// siempre un `u64` entero.
    packed: Vec<u8>,
}

impl Links {
    /// Bits por vecino para `n` nodos más el relleno.
    fn bits_for(n: usize) -> u32 {
        (usize::BITS - n.leading_zeros()).max(1)
    }

    fn new(n: usize, m0: usize) -> Self {
        let bits = Self::bits_for(n);
        let stride = (m0 * bits as usize).div_ceil(8);
        Self { bits, m0, stride, packed: std::vec![0u8; n * stride + 8] }
    }

    /// El relleno: todo unos.
    fn end(&self) -> u64 {
        (1u64 << self.bits) - 1
    }

    /// De las listas `m0` por nodo, rellenas con [`NONE`].
    fn pack(dense: &[u32], m0: usize) -> Self {
        let mut l = Self::new(dense.len() / m0.max(1), m0);
        let (bits, end) = (u64::from(l.bits), l.end());
        for (i, list) in dense.chunks_exact(m0.max(1)).enumerate() {
            for (j, &id) in list.iter().enumerate() {
                let v = if id == NONE { end } else { u64::from(id) };
                let p = (i * l.stride * 8) as u64 + j as u64 * bits;
                let at = (p / 8) as usize;
                if let Some(w) = l.packed.get_mut(at..at + 8).and_then(|w| w.first_chunk_mut::<8>()) {
                    *w = (u64::from_le_bytes(*w) | (v << (p % 8))).to_le_bytes();
                }
            }
        }
        l
    }

    fn len(&self) -> usize {
        (self.packed.len() - 8) / self.stride.max(1)
    }

    /// Añade a `out` los vecinos de `n`.
    #[inline]
    fn get(&self, n: u32, out: &mut Vec<u32>) {
        let at = n as usize * self.stride;
        let Some(slot) = self.packed.get(at..at + self.stride + 8) else { return };
        let (bits, end) = (self.bits as usize, self.end());
        for j in 0..self.m0 {
            let p = j * bits;
            let Some(w) = slot.get(p / 8..).and_then(|w| w.first_chunk::<8>()) else { return };
            let v = (u64::from_le_bytes(*w) >> (p % 8)) & end;
            if v == end {
                return;
            }
            out.push(v as u32);
        }
    }

    fn bytes(&self) -> usize {
        self.packed.len()
    }
}

/// Grafo congelado, listo para buscar.
pub struct Hnsw {
    metric: Metric,
    m0: usize,
    entry: u32,
    top: usize,
    /// Vecinos del nivel 0.
    base: Links,
    /// Por nodo con nivel > 0, sus listas de los niveles `1..=nivel`.
    upper: HashMap<u32, Vec<Vec<u32>>>,
    /// `‖v‖²` por nodo con `L2`; vacío con las otras métricas.
    norms: Vec<f32>,
}

struct Building<'a> {
    sp: Space<'a>,
    p: Params,
    m0: usize,
    levels: Vec<u8>,
    links: Vec<Mutex<Vec<Vec<u32>>>>,
    /// Punto de entrada y su nivel.
    entry: Mutex<(u32, usize)>,
    /// Lo toma quien va a subir el nivel del punto de entrada, durante toda
    /// su inserción.
    grow: Mutex<()>,
}

impl Building<'_> {
    fn copy_links(&self, n: u32, l: usize, out: &mut Vec<u32>) {
        if let Some(cell) = self.links.get(n as usize)
            && let Some(list) = lock(cell).get(l)
        {
            out.extend_from_slice(list);
        }
    }

    fn insert(&self, i: u32, st: &mut Scratch, q: &mut Q, tmp: &mut Q, buf: &mut Vec<u32>) {
        let sp = &self.sp;
        sp.as_query(i, q);
        let lvl = usize::from(self.levels.get(i as usize).copied().unwrap_or(0));
        let mut snapshot = *lock(&self.entry);
        let _grow = if lvl > snapshot.1 {
            let g = lock(&self.grow);
            snapshot = *lock(&self.entry);
            Some(g)
        } else {
            None
        };
        let (ep, top) = snapshot;
        let ex = Exact { sp, q };
        let mut cur = (ep, ex.score(ep));
        for l in (lvl + 1..=top).rev() {
            cur = greedy(&ex, cur, buf, |n, out| self.copy_links(n, l, out));
        }
        let mut entries = std::vec![cur];
        for l in (0..=lvl.min(top)).rev() {
            let w = search_layer(&ex, st, &entries, self.p.ef_construction, |n, out| self.copy_links(n, l, out));
            let chosen = select(sp, &w, self.p.m, tmp);
            if let Some(cell) = self.links.get(i as usize)
                && let Some(list) = lock(cell).get_mut(l)
            {
                list.clone_from(&chosen);
            }
            let cap = if l == 0 { self.m0 } else { self.p.m };
            for &nb in &chosen {
                let Some(cell) = self.links.get(nb as usize) else { continue };
                let mut g = lock(cell);
                let Some(list) = g.get_mut(l) else { continue };
                if list.contains(&i) {
                    continue;
                }
                if list.len() < cap {
                    list.push(i);
                    continue;
                }
                sp.as_query(nb, tmp);
                let mut scored: Vec<(u32, f32)> = list.iter().chain([&i]).map(|&x| (x, sp.score(x, tmp))).collect();
                scored.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                *list = select(sp, &scored, cap, tmp);
            }
            entries = w;
        }
        if lvl > top {
            *lock(&self.entry) = (i, lvl);
        }
    }
}

impl Hnsw {
    /// Construye el grafo sobre `data`: registros int8 de `len` bytes y
    /// dimensión `dim`, con `threads` hilos.
    pub fn build(data: &[u8], dim: usize, metric: Metric, p: &Params, threads: usize) -> Result<Self> {
        let len = int8::encoded_len(dim);
        if len == 0 || !data.len().is_multiple_of(len) {
            return Err(Error::CodeLength { expected: len as u32, found: data.len() as u32 });
        }
        let n = data.len() / len;
        if n >= NONE as usize {
            return Err(Error::CodeLength { expected: len as u32, found: data.len() as u32 });
        }
        for rec in data.chunks_exact(len) {
            Int8::parse(rec, dim)?;
        }
        let norms: Vec<f32> = if metric == Metric::L2 {
            data.chunks_exact(len).map(|r| Int8::parse(r, dim).map_or(0.0, |v| v.norm_sq())).collect()
        } else {
            Vec::new()
        };
        let m = p.m.clamp(2, 127);
        let p = Params { m, ef_construction: p.ef_construction.max(m), ..*p };
        let m0 = 2 * m;
        let levels: Vec<u8> = (0..n as u32).map(|i| level_of(i, &p) as u8).collect();
        let links = levels.iter().map(|&l| Mutex::new(std::vec![Vec::new(); usize::from(l) + 1])).collect();
        let sp = Space { data, len, dim, metric, norms: &norms };
        let first = (0u32, levels.first().map_or(0, |&l| usize::from(l)));
        let b = Building { sp, p, m0, levels, links, entry: Mutex::new(first), grow: Mutex::new(()) };
        let next = AtomicUsize::new(1);
        std::thread::scope(|s| {
            for _ in 0..threads.max(1) {
                s.spawn(|| {
                    let mut st = Scratch::new(n);
                    let (mut q, mut tmp, mut buf) = (Q::default(), Q::default(), Vec::new());
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= n {
                            break;
                        }
                        b.insert(i as u32, &mut st, &mut q, &mut tmp, &mut buf);
                    }
                });
            }
        });
        let (entry, top) = *lock(&b.entry);
        let mut base = std::vec![NONE; n * m0];
        let mut upper = HashMap::new();
        for (i, cell) in b.links.into_iter().enumerate() {
            let mut lists = cell.into_inner().unwrap_or_else(PoisonError::into_inner);
            if let Some(l0) = lists.first() {
                for (slot, &nb) in base[i * m0..(i + 1) * m0].iter_mut().zip(l0) {
                    *slot = nb;
                }
            }
            if lists.len() > 1 {
                lists.remove(0);
                upper.insert(i as u32, lists);
            }
        }
        repair(&mut base, m0, entry);
        Ok(Self { metric, m0, entry, top, base: Links::pack(&base, m0), upper, norms })
    }

    /// Nodos del grafo.
    pub fn len(&self) -> usize {
        self.base.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Recorre el grafo con los códigos de 1 bit de `codes` y devuelve los
    /// `ef` mejores nodos encontrados con su **estimación**, de mayor a
    /// menor. La puntuación exacta la pone quien llama. `q` es la consulta
    /// en el espacio de los vectores (rotada).
    pub fn walk(&self, codes: &Codes, q: &[f32], ef: usize, st: &mut Scratch) -> Vec<(u32, f32)> {
        if self.is_empty() || ef == 0 {
            return Vec::new();
        }
        let l2 = self.metric == Metric::L2;
        let mut rest = q.to_vec();
        let alpha = codes.axis.as_ref().map_or(0.0, |u| crate::quant::dot_fast(u, q));
        if let Some(u) = &codes.axis {
            for (x, &a) in rest.iter_mut().zip(u) {
                *x -= alpha * a;
            }
        }
        let norm = crate::quant::norm_sq_f64(&rest);
        let rq = rabitq::Query::from_rotated(rest, norm);
        let cq: Vec<f32> = codes.centroids.chunks_exact(codes.dim.max(1)).map(|c| crate::quant::dot_fast(c, q)).collect();
        let sc = Bits { codes, q: &rq, cq: &cq, qn: crate::quant::dot(q, q), l2, alpha };
        let mut cur = (self.entry, sc.score(self.entry));
        let mut buf = Vec::new();
        for l in (1..=self.top).rev() {
            cur = greedy(&sc, cur, &mut buf, |n, out| {
                if let Some(list) = self.upper.get(&n).and_then(|ls| ls.get(l - 1)) {
                    out.extend_from_slice(list);
                }
            });
        }
        // Con un solo punto de entrada, las consultas que no se parecen a los
        // vectores (las de e5) acaban a menudo en la zona equivocada.
        let mut entries = std::vec![cur];
        entries.extend(codes.entries(&cq, l2, ENTRIES).into_iter().map(|i| (i, sc.score(i))));
        search_layer(&sc, st, &entries, ef, |n, out| self.base.get(n, out))
    }

    /// Como [`walk`](Self::walk), pero puntuando cada nodo con `score` (mayor
    /// es mejor), por ejemplo con un código distinto del de 1 bit. `prefetch`
    /// pide a la caché lo que leerá `score`, y `entries` son puntos de
    /// entrada al nivel 0 además del que deja el descenso por los niveles
    /// altos. Devuelve los `ef` mejores nodos con su puntuación, de mayor a
    /// menor.
    pub fn walk_with(&self, score: impl Fn(u32) -> f32, prefetch: impl Fn(u32), entries: &[u32], ef: usize, st: &mut Scratch) -> Vec<(u32, f32)> {
        if self.is_empty() || ef == 0 {
            return Vec::new();
        }
        let sc = Given { n: self.len(), f: score, p: prefetch };
        let mut cur = (self.entry, sc.score(self.entry));
        let mut buf = Vec::new();
        for l in (1..=self.top).rev() {
            cur = greedy(&sc, cur, &mut buf, |n, out| {
                if let Some(list) = self.upper.get(&n).and_then(|ls| ls.get(l - 1)) {
                    out.extend_from_slice(list);
                }
            });
        }
        let mut all = std::vec![cur];
        all.extend(entries.iter().filter(|&&i| (i as usize) < self.len()).map(|&i| (i, sc.score(i))));
        search_layer(&sc, st, &all, ef, |n, out| self.base.get(n, out))
    }

    /// Serializa el grafo, todo en little endian:
    /// - `[métrica u8][m0 u32][entry u32][top u32][n u32][bits u32]`;
    /// - el nivel 0, los `n` huecos empaquetados como en RAM, sin los 8
    ///   bytes de relleno del final;
    /// - las normas (`n` f32 en L2, ninguna si no);
    /// - los niveles altos, por nodo: `[nodo u32][niveles u32]` y, por nivel,
    ///   `[len u32][vecinos u32]`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let packed = self.base.packed.get(..self.base.packed.len().saturating_sub(8)).unwrap_or(&[]);
        let mut out = Vec::with_capacity(self.bytes() + 32);
        let u = |out: &mut Vec<u8>, x: u32| out.extend_from_slice(&x.to_le_bytes());
        out.push(super::metric_byte(self.metric));
        for x in [self.m0 as u32, self.entry, self.top as u32, self.len() as u32, self.base.bits] {
            u(&mut out, x);
        }
        out.extend_from_slice(packed);
        for &x in &self.norms {
            u(&mut out, x.to_bits());
        }
        let mut nodes: Vec<&u32> = self.upper.keys().collect();
        nodes.sort_unstable();
        for &n in nodes {
            let ls = self.upper.get(&n).map_or(&[][..], Vec::as_slice);
            u(&mut out, n);
            u(&mut out, ls.len() as u32);
            for l in ls {
                u(&mut out, l.len() as u32);
                for &x in l {
                    u(&mut out, x);
                }
            }
        }
        out
    }

    /// Lee lo que escribe [`to_bytes`](Self::to_bytes).
    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        let bad = Error::CorruptRecord { ns: super::records::NS_GRAPH };
        let mut rest = b;
        let mut take = |len: usize| -> Result<&[u8]> {
            let (head, tail) = rest.split_at_checked(len).ok_or(bad)?;
            rest = tail;
            Ok(head)
        };
        let metric = super::metric_from(*take(1)?.first().ok_or(bad)?)?;
        let mut word = || -> Result<u32> { Ok(u32::from_le_bytes(*take(4)?.first_chunk::<4>().ok_or(bad)?)) };
        let (m0, entry, top, n, bits) = (word()? as usize, word()?, word()? as usize, word()? as usize, word()?);
        if m0 == 0 || m0 > 2 * 127 || top > MAX_LEVEL || (n > 0 && entry as usize >= n) || bits != Links::bits_for(n) {
            return Err(bad);
        }
        // Primero el largo, para no reservar lo que diga una cabecera rota.
        let raw = take(n * (m0 * bits as usize).div_ceil(8))?;
        let mut base = Links::new(n, m0);
        if let Some(dst) = base.packed.get_mut(..raw.len()) {
            dst.copy_from_slice(raw);
        }
        let mut nbrs = Vec::new();
        for i in 0..n as u32 {
            nbrs.clear();
            base.get(i, &mut nbrs);
            if nbrs.iter().any(|&x| x as usize >= n) {
                return Err(bad);
            }
        }
        let (words, tail) = rest.as_chunks::<4>();
        if !tail.is_empty() {
            return Err(bad);
        }
        let mut it = words.iter().map(|w| u32::from_le_bytes(*w));
        let norms = if metric == Metric::L2 { (0..n).map(|_| it.next().map(f32::from_bits).ok_or(bad)).collect::<Result<Vec<_>>>()? } else { Vec::new() };
        let mut upper = HashMap::new();
        while let Some(node) = it.next() {
            let mut next = || it.next().ok_or(bad);
            let levels = next()? as usize;
            if node as usize >= n || levels > MAX_LEVEL {
                return Err(bad);
            }
            let mut ls = Vec::with_capacity(levels);
            for _ in 0..levels {
                let len = next()? as usize;
                let l = (0..len).map(|_| next()).collect::<Result<Vec<u32>>>()?;
                if l.iter().any(|&x| x as usize >= n) {
                    return Err(bad);
                }
                ls.push(l);
            }
            upper.insert(node, ls);
        }
        Ok(Self { metric, m0, entry, top, base, upper, norms })
    }

    /// RAM del grafo, sin los vectores.
    pub fn bytes(&self) -> usize {
        let upper: usize = self.upper.values().map(|ls| ls.iter().map(|l| l.len() * 4 + 24).sum::<usize>() + 32).sum();
        self.base.bytes() + upper + self.norms.len() * 4
    }

    /// Los `k` nodos de mayor puntuación frente a `q` (en el espacio de los
    /// vectores), con anchura `ef` en el nivel 0. `data` y `dim` tienen que
    /// ser los de la construcción.
    pub fn search(&self, data: &[u8], dim: usize, q: &[f32], k: usize, ef: usize, st: &mut Scratch) -> Vec<(u32, f32)> {
        if self.is_empty() || k == 0 {
            return Vec::new();
        }
        let sp = Space { data, len: int8::encoded_len(dim), dim, metric: self.metric, norms: &self.norms };
        let mut qq = Q::default();
        qq.scale = int8::quantize_query(q, &mut qq.v);
        qq.norm = crate::quant::dot(q, q);
        let ex = Exact { sp: &sp, q: &qq };
        let mut cur = (self.entry, ex.score(self.entry));
        let mut buf = Vec::new();
        for l in (1..=self.top).rev() {
            cur = greedy(&ex, cur, &mut buf, |n, out| {
                if let Some(list) = self.upper.get(&n).and_then(|ls| ls.get(l - 1)) {
                    out.extend_from_slice(list);
                }
            });
        }
        let mut out = search_layer(&ex, st, &[cur], ef.max(k), |n, out| self.base.get(n, out));
        // Puntuación final con la consulta en f32, como el re-rank.
        out.truncate(k);
        for (i, s) in out.iter_mut() {
            if let Some(v) = sp.vec(*i) {
                let d = v.dot_fast(q);
                *s = if self.metric == Metric::L2 { -(sp.norm(*i) + qq.norm - 2.0 * d).max(0.0) } else { d };
            }
        }
        out.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(n: usize, dim: usize) -> Vec<u8> {
        let mut r = SplitMix64::new(7);
        let mut out = Vec::new();
        for _ in 0..n {
            let v: Vec<f32> = (0..dim).map(|_| (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32 - 0.5).collect();
            out.extend(int8::encode(&v, dim).unwrap());
        }
        out
    }

    fn brute(d: &[u8], dim: usize, q: &[f32], k: usize, metric: Metric) -> Vec<u32> {
        let len = int8::encoded_len(dim);
        let norms: Vec<f32> = d.chunks_exact(len).map(|r| Int8::parse(r, dim).unwrap().norm_sq()).collect();
        let sp = Space { data: d, len, dim, metric, norms: &norms };
        let qn = crate::quant::dot(q, q);
        let score = |i: u32| {
            let d = sp.vec(i).unwrap().dot(q);
            if metric == Metric::L2 { -(sp.norm(i) + qn - 2.0 * d) } else { d }
        };
        let mut all: Vec<(u32, f32)> = (0..sp.n() as u32).map(|i| (i, score(i))).collect();
        all.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        all.into_iter().take(k).map(|x| x.0).collect()
    }

    /// Con `ef` generoso, el grafo encuentra casi todos los vecinos exactos.
    #[test]
    fn finds_the_exact_neighbours() {
        let (n, dim, k) = (3000, 32, 10);
        let d = data(n, dim);
        for metric in [Metric::Dot, Metric::L2] {
            let g = Hnsw::build(&d, dim, metric, &Params { m: 8, ef_construction: 64, ..Params::default() }, 4).unwrap();
            let mut st = Scratch::new(n);
            let mut r = SplitMix64::new(99);
            let mut hits = 0;
            for _ in 0..50 {
                let q: Vec<f32> = (0..dim).map(|_| (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32 - 0.5).collect();
                let got: Vec<u32> = g.search(&d, dim, &q, k, 128, &mut st).into_iter().map(|x| x.0).collect();
                let want = brute(&d, dim, &q, k, metric);
                hits += got.iter().filter(|x| want.contains(x)).count();
            }
            assert!(hits as f64 / 500.0 >= 0.95, "{metric:?}: recall {}", hits as f64 / 500.0);
        }
    }

    /// Puntuando con el int8 exacto, `walk_with` encuentra lo mismo que
    /// `search`, y las entradas de más se usan: con `ef` = 1 desde un nodo
    /// dado, ese nodo se puntúa y cuenta.
    #[test]
    fn walk_with_matches_search_with_the_same_score() {
        let (n, dim, k) = (3000, 32, 10);
        let d = data(n, dim);
        let len = int8::encoded_len(dim);
        let g = Hnsw::build(&d, dim, Metric::Dot, &Params { m: 8, ef_construction: 64, ..Params::default() }, 4).unwrap();
        let mut st = Scratch::new(n);
        let mut r = SplitMix64::new(5);
        for _ in 0..20 {
            let q: Vec<f32> = (0..dim).map(|_| (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32 - 0.5).collect();
            let score = |i: u32| Int8::parse(&d[i as usize * len..(i as usize + 1) * len], dim).unwrap().dot(&q);
            let mut got: Vec<u32> = g.walk_with(score, |_| {}, &[], 128, &mut st).into_iter().take(k).map(|x| x.0).collect();
            let mut want: Vec<u32> = g.search(&d, dim, &q, k, 128, &mut st).into_iter().map(|x| x.0).collect();
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want);
            let best = brute(&d, dim, &q, 1, Metric::Dot)[0];
            let one = g.walk_with(score, |_| {}, &[best], 1, &mut st);
            assert_eq!(one.first().map(|x| x.0), Some(best));
        }
    }

    /// Con `ef` = n, el recorrido con códigos devuelve todos los nodos.
    #[test]
    fn a_full_walk_reaches_every_node() {
        let (n, dim) = (2000, 64);
        let d = data(n, dim);
        let g = Hnsw::build(&d, dim, Metric::Dot, &Params { m: 8, ef_construction: 64, ..Params::default() }, 4).unwrap();
        let codes = Codes::build(&d, dim, Metric::Cosine, 16, 1, 4).unwrap();
        let mut st = Scratch::new(n);
        let q: Vec<f32> = (0..dim).map(|i| (i as f32 * 0.37).sin()).collect();
        let got = g.walk(&codes, &q, n, &mut st);
        assert_eq!(got.len(), n);
        assert!(got.iter().all(|(_, s)| s.is_finite()));
    }

    /// Con datos en un cono, centrar la consulta baja el error de la
    /// estimación, que sigue sin sesgo: la media del error es casi nula.
    #[test]
    fn centering_the_query_shrinks_the_error() {
        let (n, dim) = (2000, 128);
        let len = int8::encoded_len(dim);
        let mut r = SplitMix64::new(11);
        let mut cone = |noise: f32| -> Vec<f32> {
            let mut v: Vec<f32> = (0..dim).map(|_| ((r.next_u64() >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * noise).collect();
            // Normas distintas: así `⟨r, u⟩` varía de un vector a otro.
            v[3] += 0.8 + 0.4 * (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32;
            v
        };
        let d: Vec<u8> = (0..n).flat_map(|_| int8::encode(&cone(0.15), dim).unwrap()).collect();
        let q = cone(0.1);
        // Aristas de L2, que conectan todos los nodos; con producto escalar,
        // los de menos norma no son vecinos de nadie.
        let g = Hnsw::build(&d, dim, Metric::L2, &Params { m: 8, ef_construction: 64, ..Params::default() }, 4).unwrap();
        let g = Hnsw { metric: Metric::Dot, ..g };
        let mut st = Scratch::new(n);
        // (media, desviación típica) del error.
        let mut error = |metric| {
            let codes = Codes::build(&d, dim, metric, 4, 1, 4).unwrap();
            let e: Vec<f64> = g
                .walk(&codes, &q, n, &mut st)
                .into_iter()
                .map(|(i, s)| f64::from(s - Int8::parse(&d[i as usize * len..(i as usize + 1) * len], dim).unwrap().dot(&q)))
                .collect();
            assert_eq!(e.len(), n);
            let mean = e.iter().sum::<f64>() / n as f64;
            (mean.abs(), (e.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n as f64).sqrt())
        };
        let (centered, plain) = (error(Metric::Cosine), error(Metric::L2));
        assert!(centered.1 < 0.6 * plain.1, "{centered:?} y {plain:?}");
        assert!(centered.0 < 0.2 * centered.1, "{centered:?}");
    }

    /// Cada representante es el nodo de su lista más cercano al centroide,
    /// salvo el error del código, y la búsqueda entra por los de los
    /// centroides más cercanos a la consulta aunque no haya ninguna arista.
    #[test]
    fn the_search_enters_through_the_nearest_centroids() {
        let (n, dim, nc) = (2000, 64, 50);
        let d = data(n, dim);
        let codes = Codes::build(&d, dim, Metric::Dot, nc, 1, 4).unwrap();
        let vec = |i: usize| {
            let mut v = vec![0.0f32; dim];
            Int8::parse(&d[i * int8::encoded_len(dim)..(i + 1) * int8::encoded_len(dim)], dim).unwrap().decode(&mut v).unwrap();
            v
        };
        let dist = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum::<f32>();
        let list = |i: u32| u32::from_le_bytes(codes.rec(i).unwrap()[dim / 8 + 8..dim / 8 + 12].try_into().unwrap()) as usize;
        assert_eq!(codes.reps.len(), nc);
        for (l, (&rep, c)) in codes.reps.iter().zip(codes.centroids.chunks_exact(dim)).enumerate() {
            let mut ds: Vec<f32> = (0..n as u32).filter(|&i| list(i) == l).map(|i| dist(&vec(i as usize), c)).collect();
            assert_eq!(rep == NONE, ds.is_empty());
            if rep != NONE {
                assert_eq!(list(rep), l);
                ds.sort_unstable_by(f32::total_cmp);
                assert!(dist(&vec(rep as usize), c) <= ds[ds.len() / 4], "lista {l}");
            }
        }
        let loose = |metric| Hnsw { metric, m0: 4, entry: 0, top: 0, base: Links::pack(&vec![NONE; n * 4], 4), upper: HashMap::new(), norms: Vec::new() };
        let q = vec(17);
        for metric in [Metric::Dot, Metric::L2] {
            let codes = Codes::build(&d, dim, metric, nc, 1, 4).unwrap();
            let near = |c: &[f32]| if metric == Metric::L2 { -dist(c, &q) } else { crate::quant::dot(c, &q) };
            let mut want: Vec<(f32, u32)> = codes.centroids.chunks_exact(dim).map(near).zip(codes.reps.iter().copied()).filter(|x| x.1 != NONE).collect();
            want.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
            let mut want: Vec<u32> = want.into_iter().take(ENTRIES).map(|x| x.1).chain([0]).collect();
            want.sort_unstable();
            want.dedup();
            let mut got: Vec<u32> = loose(metric).walk(&codes, &q, 100, &mut Scratch::new(n)).into_iter().map(|x| x.0).collect();
            got.sort_unstable();
            assert_eq!(got, want, "{metric:?}");
        }
    }

    /// Las listas empaquetadas devuelven los mismos vecinos que las
    /// rellenas, también tras serializar, y un vecino fuera de rango no
    /// se acepta al leer.
    #[test]
    fn packed_links_roundtrip() {
        assert_eq!((Links::bits_for(0), Links::bits_for(1), Links::bits_for((1 << 20) - 1), Links::bits_for(1 << 20)), (1, 1, 20, 21));
        let (n, dim) = (1500, 32);
        let d = data(n, dim);
        for metric in [Metric::Dot, Metric::L2] {
            let g = Hnsw::build(&d, dim, metric, &Params { m: 6, ef_construction: 32, ..Params::default() }, 4).unwrap();
            let back = Hnsw::from_bytes(&g.to_bytes()).unwrap();
            let (mut a, mut b) = (Vec::new(), Vec::new());
            let mut edges = 0;
            for i in 0..n as u32 {
                a.clear();
                b.clear();
                g.base.get(i, &mut a);
                back.base.get(i, &mut b);
                assert_eq!(a, b);
                assert!(a.len() <= g.m0 && a.iter().all(|&x| (x as usize) < n));
                edges += a.len();
            }
            assert!(edges > n, "{edges} aristas");
            assert_eq!(back.norms, g.norms);
            assert_eq!(back.upper, g.upper);
        }
        // 5 nodos: 3 bits por vecino, y el 7 es el relleno.
        let dense: Vec<u32> = (0..5u32).flat_map(|i| [(i + 1) % 5, (i + 2) % 5, NONE, NONE]).collect();
        let l = Links::pack(&dense, 4);
        assert_eq!((l.bits, l.stride, l.len()), (3, 2, 5));
        let mut out = Vec::new();
        l.get(1, &mut out);
        assert_eq!(out, [2, 3]);
        let mut bytes = Hnsw { metric: Metric::Dot, m0: 4, entry: 0, top: 0, base: l, upper: HashMap::new(), norms: Vec::new() }.to_bytes();
        assert!(Hnsw::from_bytes(&bytes).is_ok());
        // El primer vecino del nodo 0 pasa a 6: ni un nodo ni el relleno.
        let at = 1 + 5 * 4;
        bytes[at] = (bytes[at] & !0b111) | 6;
        assert_eq!(Hnsw::from_bytes(&bytes).err(), Some(Error::CorruptRecord { ns: super::super::records::NS_GRAPH }));
    }

    #[test]
    fn total_order_roundtrips() {
        for x in [-3.5f32, -0.0, 0.0, 1e-30, 7.25, f32::NEG_INFINITY] {
            assert_eq!(from_total_order(total_order(x)).to_bits(), x.to_bits());
        }
    }
}
