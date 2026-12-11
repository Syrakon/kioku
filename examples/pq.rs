//! Prototipo: PQ frente a RaBitQ de 1, 2 y 3 bits como filtro del IVF.
//!
//! IVF-ADC como `arkeion/src/pq.rs` y el IVFPQ de FAISS, sobre los datos de
//! `bench/rivales/` (`una_base.fvecs`, `consultas.fvecs`, `verdad.ivecs`).
//! Todo en RAM y en un hilo, sin tocar el formato de kioku: k-means esférico
//! para las listas, PQ sobre el residuo respecto al centroide (con coseno,
//! `q·x = q·c + q·r`, así que la tabla ADC se calcula una vez por consulta),
//! los `R` mejores por ADC y re-rank exacto con int8 en RAM. RaBitQ (`Rq`)
//! usa el mismo residuo, la rotación de kioku y la misma shortlist, sin cota.
//!
//! Como referencia, «int8 directo» puntúa en int8 todo lo que hay en las
//! listas sondeadas: es el techo de recall de cualquier filtro con ese
//! `nprobe`, y la otra salida simple para D baja.
//!
//! Los dos estimadores son escalares (sin FastScan): sus q/s solo sirven
//! para compararlos entre sí, no con kioku.
//!
//! ```text
//! taskset -c 2 cargo run --release --example pq -- <datos> [nprobe]
//! RQ="1,2,3" PQ="8:16,4:32" R="20,40,80" ...   (bits RaBitQ; bits:subespacios PQ; shortlist)
//! ```

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::path::Path;
use std::time::{Duration, Instant};

use kioku::quant::Rotation;

type R<T> = Result<T, String>;

const K: usize = 10;
const PASSES: usize = 3;
const IVF_ITERS: usize = 12;
const PQ_ITERS: usize = 12;
const PQ_SAMPLE: usize = 25_000;

fn io<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> String + '_ { move |e| format!("{what}: {e}") }

fn read_vecs(path: &Path) -> R<(usize, Vec<[u8; 4]>)> {
    let bytes = std::fs::read(path).map_err(io(&path.display().to_string()))?;
    let words: Vec<[u8; 4]> = bytes.as_chunks::<4>().0.to_vec();
    let dim = words.first().map(|w| i32::from_le_bytes(*w)).ok_or_else(|| format!("{} vacío", path.display()))?;
    let dim = usize::try_from(dim).map_err(io("dimensión"))?;
    if dim == 0 || !words.len().is_multiple_of(dim + 1) {
        return Err(format!("{}: tamaño no múltiplo de la fila", path.display()));
    }
    Ok((dim, words.chunks_exact(dim + 1).flat_map(|row| row[1..].iter().copied()).collect()))
}

/// Filas normalizadas, en un solo array.
fn fvecs(path: &Path) -> R<(usize, Vec<f32>)> {
    let (d, words) = read_vecs(path)?;
    let mut v: Vec<f32> = words.iter().map(|w| f32::from_le_bytes(*w)).collect();
    for row in v.chunks_exact_mut(d) { normalize(row); }
    Ok((d, v))
}

fn ivecs(path: &Path) -> R<Vec<Vec<u32>>> {
    let (d, words) = read_vecs(path)?;
    words.chunks_exact(d).map(|r| r.iter().map(|w| u32::try_from(i32::from_le_bytes(*w)).map_err(io("verdad"))).collect()).collect()
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut s = [0f32; 8];
    let (ca, ra) = a.as_chunks::<8>();
    let (cb, rb) = b.as_chunks::<8>();
    for (x, y) in ca.iter().zip(cb) { for l in 0..8 { s[l] += x[l] * y[l]; } }
    s.iter().sum::<f32>() + ra.iter().zip(rb).map(|(x, y)| x * y).sum::<f32>()
}

fn dot_i8(q: &[f32], v: &[i8]) -> f32 {
    let mut s = [0f32; 8];
    let (cq, rq) = q.as_chunks::<8>();
    let (cv, rv) = v.as_chunks::<8>();
    for (x, y) in cq.iter().zip(cv) { for l in 0..8 { s[l] += x[l] * f32::from(y[l]); } }
    s.iter().sum::<f32>() + rq.iter().zip(rv).map(|(x, y)| x * f32::from(*y)).sum::<f32>()
}

fn normalize(v: &mut [f32]) {
    let n = dot(v, v).sqrt();
    if n > 0.0 { for x in v { *x /= n; } }
}

fn splitmix(s: &mut u64) -> u64 {
    *s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn below(s: &mut u64, n: usize) -> usize { (splitmix(s) % n as u64) as usize }

/// Índice del centroide más cercano: máximo de `x·c − ‖c‖²/2` (L2) o de
/// `x·c` (esférico, `half` a cero).
fn nearest(x: &[f32], c: &[f32], d: usize, half: &[f32]) -> usize {
    let mut best = (f32::NEG_INFINITY, 0);
    for (j, (cj, h)) in c.chunks_exact(d).zip(half).enumerate() {
        let s = dot(x, cj) - h;
        if s > best.0 { best = (s, j); }
    }
    best.1
}

fn half_norms(c: &[f32], d: usize, sph: bool) -> Vec<f32> {
    c.chunks_exact(d).map(|cj| if sph { 0.0 } else { dot(cj, cj) / 2.0 }).collect()
}

/// Lloyd; `sph` normaliza los centroides (coseno). Una lista vacía se
/// resiembra con un punto al azar.
fn kmeans(pts: &[f32], d: usize, k: usize, iters: usize, seed: u64, sph: bool) -> Vec<f32> {
    let n = pts.len() / d;
    let mut rng = seed;
    let mut idx: Vec<usize> = (0..n).collect();
    let mut c = Vec::with_capacity(k * d);
    for i in 0..k.min(n) {
        let j = i + below(&mut rng, n - i);
        idx.swap(i, j);
        c.extend_from_slice(&pts[idx[i] * d..][..d]);
    }
    let k = c.len() / d;
    let mut asg = vec![0usize; n];
    for _ in 0..iters {
        let half = half_norms(&c, d, sph);
        for (a, x) in asg.iter_mut().zip(pts.chunks_exact(d)) { *a = nearest(x, &c, d, &half); }
        let mut sum = vec![0f32; k * d];
        let mut cnt = vec![0usize; k];
        for (&a, x) in asg.iter().zip(pts.chunks_exact(d)) {
            cnt[a] += 1;
            for (s, v) in sum[a * d..][..d].iter_mut().zip(x) { *s += v; }
        }
        for j in 0..k {
            let cj = &mut c[j * d..][..d];
            if cnt[j] == 0 {
                cj.copy_from_slice(&pts[below(&mut rng, n) * d..][..d]);
                continue;
            }
            let inv = 1.0 / cnt[j] as f32;
            for (x, s) in cj.iter_mut().zip(&sum[j * d..][..d]) { *x = s * inv; }
            if sph { normalize(cj); }
        }
    }
    c
}

/// Muestra sin reemplazo de hasta `m` filas.
fn sample(pts: &[f32], d: usize, m: usize, seed: u64) -> Vec<f32> {
    let n = pts.len() / d;
    let mut rng = seed;
    let mut idx: Vec<usize> = (0..n).collect();
    let m = m.min(n);
    for i in 0..m { let j = i + below(&mut rng, n - i); idx.swap(i, j); }
    idx[..m].iter().flat_map(|&i| pts[i * d..][..d].iter().copied()).collect()
}

#[derive(Clone, Copy, PartialEq)]
struct Cand(f32, u32);
impl Eq for Cand {}
impl PartialOrd for Cand { fn partial_cmp(&self, o: &Self) -> Option<Ordering> { Some(self.cmp(o)) } }
impl Ord for Cand { fn cmp(&self, o: &Self) -> Ordering { self.0.total_cmp(&o.0).then(self.1.cmp(&o.1)) } }

/// Los `cap` mejores, con el peor arriba.
struct Top { cap: usize, h: BinaryHeap<Reverse<Cand>> }
impl Top {
    fn new(cap: usize) -> Top { Top { cap, h: BinaryHeap::with_capacity(cap + 1) } }
    fn push(&mut self, s: f32, id: u32) {
        if self.h.len() < self.cap { self.h.push(Reverse(Cand(s, id))); }
        else if self.h.peek().is_some_and(|w| s > w.0 .0) { self.h.pop(); self.h.push(Reverse(Cand(s, id))); }
    }
    fn ids(self) -> Vec<u32> { self.h.into_iter().map(|r| r.0 .1).collect() }
}

struct Base {
    d: usize,
    nlist: usize,
    cent: Vec<f32>,
    lists: Vec<Vec<u32>>,
    /// Residuo de cada fila respecto a su centroide (para entrenar y codificar PQ).
    resid: Vec<f32>,
    q8: Vec<i8>,
    scale: Vec<f32>,
}

impl Base {
    fn build(d: usize, v: &[f32]) -> Base {
        let n = v.len() / d;
        let nlist = (n as f64).sqrt().round() as usize;
        let cent = kmeans(&sample(v, d, nlist * 64, 1), d, nlist, IVF_ITERS, 2, true);
        let nlist = cent.len() / d;
        let zero = vec![0f32; nlist];
        let mut lists = vec![Vec::new(); nlist];
        let mut resid = vec![0f32; n * d];
        for (i, x) in v.chunks_exact(d).enumerate() {
            let l = nearest(x, &cent, d, &zero);
            lists[l].push(i as u32);
            for ((r, a), c) in resid[i * d..][..d].iter_mut().zip(x).zip(&cent[l * d..][..d]) { *r = a - c; }
        }
        let mut q8 = Vec::with_capacity(n * d);
        let mut scale = Vec::with_capacity(n);
        for x in v.chunks_exact(d) {
            let m = x.iter().fold(0f32, |m, a| m.max(a.abs()));
            let s = if m > 0.0 { m / 127.0 } else { 1.0 };
            scale.push(s);
            q8.extend(x.iter().map(|a| (a / s).round().clamp(-127.0, 127.0) as i8));
        }
        Base { d, nlist, cent, lists, resid, q8, scale }
    }

    fn exact(&self, q: &[f32], id: u32) -> f32 {
        let i = id as usize;
        self.scale[i] * dot_i8(q, &self.q8[i * self.d..][..self.d])
    }

    fn probe(&self, q: &[f32], nprobe: usize) -> (Vec<f32>, Vec<usize>) {
        let qc: Vec<f32> = self.cent.chunks_exact(self.d).map(|c| dot(q, c)).collect();
        let mut order: Vec<usize> = (0..self.nlist).collect();
        order.select_nth_unstable_by(nprobe - 1, |&a, &b| qc[b].total_cmp(&qc[a]));
        order.truncate(nprobe);
        (qc, order)
    }

    fn search_int8(&self, q: &[f32], nprobe: usize) -> Vec<u32> {
        let (_, probes) = self.probe(q, nprobe);
        let mut top = Top::new(K);
        for &l in &probes { for &id in &self.lists[l] { top.push(self.exact(q, id), id); } }
        top.ids()
    }
}

struct Pq {
    m: usize,
    ks: usize,
    sub: usize,
    /// `m · ks` centroides de `sub` dimensiones.
    book: Vec<f32>,
    /// Por lista, `m` códigos por fila, en el orden de `Base::lists`.
    codes: Vec<Vec<u8>>,
}

impl Pq {
    fn build(b: &Base, bits: u32, m: usize) -> R<Pq> {
        let (d, ks) = (b.d, 1usize << bits);
        if !d.is_multiple_of(m) { return Err(format!("D = {d} no es múltiplo de m = {m}")); }
        let sub = d / m;
        let train = sample(&b.resid, d, PQ_SAMPLE, 3);
        let mut book = Vec::with_capacity(m * ks * sub);
        for s in 0..m {
            let part: Vec<f32> = train.chunks_exact(d).flat_map(|r| r[s * sub..][..sub].iter().copied()).collect();
            let mut c = kmeans(&part, sub, ks, PQ_ITERS, 4 + s as u64, false);
            c.resize(ks * sub, 0.0);
            book.extend_from_slice(&c);
        }
        let halves: Vec<Vec<f32>> = (0..m).map(|s| half_norms(&book[s * ks * sub..][..ks * sub], sub, false)).collect();
        let codes = b.lists.iter().map(|ids| {
            let mut out = Vec::with_capacity(ids.len() * m);
            for &id in ids {
                let r = &b.resid[id as usize * d..][..d];
                for s in 0..m { out.push(nearest(&r[s * sub..][..sub], &book[s * ks * sub..][..ks * sub], sub, &halves[s]) as u8); }
            }
            out
        }).collect();
        Ok(Pq { m, ks, sub, book, codes })
    }

    fn bytes_per_code(&self) -> f64 { self.m as f64 * (self.ks as f64).log2() / 8.0 }

    fn search(&self, b: &Base, q: &[f32], nprobe: usize, shortlist: usize) -> Vec<u32> {
        let (qc, probes) = b.probe(q, nprobe);
        let mut lut = Vec::with_capacity(self.m * self.ks);
        for s in 0..self.m {
            let qs = &q[s * self.sub..][..self.sub];
            lut.extend(self.book[s * self.ks * self.sub..][..self.ks * self.sub].chunks_exact(self.sub).map(|c| dot(qs, c)));
        }
        let mut short = Top::new(shortlist);
        for &l in &probes {
            for (code, &id) in self.codes[l].chunks_exact(self.m).zip(&b.lists[l]) {
                let mut est = qc[l];
                for (s, &c) in code.iter().enumerate() { est += lut[s * self.ks + usize::from(c)]; }
                short.push(est, id);
            }
        }
        let mut top = Top::new(K);
        for id in short.ids() { top.push(b.exact(q, id), id); }
        top.ids()
    }
}

/// RaBitQ extendido (Gao et al., 2024) con `bits` por dimensión sobre el
/// residuo rotado; con 1 bit es el RaBitQ original. Código `u_i ∈ [0, 2^b)`
/// y reconstrucción `y_i = u_i − c`, `c = (2^b − 1)/2`. La escala del
/// redondeo se elige entre 64 para maximizar el coseno de `y` con el residuo
/// unitario `o`. Estimación `q·r ≈ f · ⟨Rq, y⟩` con `f = ‖r‖ / ⟨y, o⟩`.
/// Sin cota: se poda por shortlist, igual que PQ, para comparar a la par.
struct Rq {
    bits: u32,
    n: usize,
    rot: Rotation,
    /// Por lista, `n` códigos de un byte por fila (el prototipo no empaqueta).
    codes: Vec<Vec<u8>>,
    f: Vec<Vec<f32>>,
}

impl Rq {
    fn build(b: &Base, bits: u32) -> R<Rq> {
        let rot = Rotation::new(b.d, 0x5EED).map_err(|e| format!("rotación: {e:?}"))?;
        let n = rot.padded_dim();
        let top = (1u32 << bits) - 1;
        let (c, topf) = (top as f32 / 2.0, top as f32);
        let (mut o, mut u, mut best_u) = (vec![0f32; n], vec![0u8; n], vec![0u8; n]);
        let (mut codes, mut fs) = (Vec::with_capacity(b.nlist), Vec::with_capacity(b.nlist));
        for ids in &b.lists {
            let (mut lc, mut lf) = (Vec::with_capacity(ids.len() * n), Vec::with_capacity(ids.len()));
            for &id in ids {
                rot.apply(&b.resid[id as usize * b.d..][..b.d], &mut o).map_err(|e| format!("rotación: {e:?}"))?;
                let norm = dot(&o, &o).sqrt();
                let maxabs = o.iter().fold(0f32, |m, x| m.max(x.abs()));
                if norm == 0.0 || maxabs == 0.0 {
                    lc.extend(std::iter::repeat_n(0u8, n));
                    lf.push(0.0);
                    continue;
                }
                for x in o.iter_mut() { *x /= norm; }
                let maxabs = maxabs / norm;
                let mut best = (f32::NEG_INFINITY, 0f32);
                for k in 1..=64u8 {
                    let t = (c + 0.5) / maxabs * f32::from(k) / 32.0;
                    let (mut yo, mut yy) = (0f32, 0f32);
                    for (ui, &x) in u.iter_mut().zip(&o) {
                        let q = (t * x + c).round().clamp(0.0, topf);
                        *ui = q as u8;
                        let y = q - c;
                        yo += y * x;
                        yy += y * y;
                    }
                    let cos = yo / yy.sqrt();
                    if cos > best.0 { best = (cos, yo); best_u.copy_from_slice(&u); }
                }
                lc.extend_from_slice(&best_u);
                lf.push(norm / best.1);
            }
            codes.push(lc);
            fs.push(lf);
        }
        Ok(Rq { bits, n, rot, codes, f: fs })
    }

    fn bytes_per_code(&self) -> f64 { (self.n * self.bits as usize) as f64 / 8.0 }

    fn search(&self, b: &Base, q: &[f32], nprobe: usize, shortlist: usize) -> Vec<u32> {
        let Ok(qr) = self.rot.apply_vec(q) else { return Vec::new() };
        let c = ((1u32 << self.bits) - 1) as f32 / 2.0;
        let csum = c * qr.iter().sum::<f32>();
        let (qc, probes) = b.probe(q, nprobe);
        let mut short = Top::new(shortlist);
        for &l in &probes {
            for ((code, &f), &id) in self.codes[l].chunks_exact(self.n).zip(&self.f[l]).zip(&b.lists[l]) {
                short.push(qc[l] + f * (dot_u8(&qr, code) - csum), id);
            }
        }
        let mut top = Top::new(K);
        for id in short.ids() { top.push(b.exact(q, id), id); }
        top.ids()
    }
}

fn dot_u8(q: &[f32], v: &[u8]) -> f32 {
    let mut s = [0f32; 8];
    let (cq, rq) = q.as_chunks::<8>();
    let (cv, rv) = v.as_chunks::<8>();
    for (x, y) in cq.iter().zip(cv) { for l in 0..8 { s[l] += x[l] * f32::from(y[l]); } }
    s.iter().sum::<f32>() + rq.iter().zip(rv).map(|(x, y)| x * f32::from(*y)).sum::<f32>()
}

/// Recall@K en la primera pasada; q/s y p50 sobre `PASSES` pasadas.
fn measure(queries: &[f32], d: usize, truth: &[Vec<u32>], mut f: impl FnMut(&[f32]) -> Vec<u32>) -> (f64, f64, f64) {
    let mut hits = 0;
    for (q, t) in queries.chunks_exact(d).zip(truth) { hits += f(q).iter().filter(|id| t[..K].contains(id)).count(); }
    let mut lat: Vec<Duration> = Vec::with_capacity(truth.len() * PASSES);
    let t0 = Instant::now();
    for _ in 0..PASSES {
        for q in queries.chunks_exact(d) { let s = Instant::now(); std::hint::black_box(f(q)); lat.push(s.elapsed()); }
    }
    let qps = lat.len() as f64 / t0.elapsed().as_secs_f64();
    lat.sort_unstable();
    let p50 = lat.get(lat.len() / 2).map_or(0.0, |x| x.as_secs_f64() * 1e6);
    (hits as f64 / (truth.len() * K) as f64, qps, p50)
}

fn parse_list<T: std::str::FromStr>(var: &str, default: &str) -> R<Vec<String>> {
    let s = std::env::var(var).unwrap_or_else(|_| default.to_string());
    let items: Vec<String> = s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
    for x in &items { if x.split(':').any(|p| p.parse::<T>().is_err()) { return Err(format!("{var}: «{x}» no es válido")); } }
    Ok(items)
}

fn run() -> R<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, data, rest @ ..] = args.as_slice() else { return Err("uso: pq <datos> [nprobe]".into()) };
    let data = Path::new(data);
    let (d, base) = fvecs(&data.join("una_base.fvecs"))?;
    let (dq, queries) = fvecs(&data.join("consultas.fvecs"))?;
    let truth = ivecs(&data.join("verdad.ivecs"))?;
    if dq != d || queries.len() / d != truth.len() || truth.iter().any(|t| t.len() < K) {
        return Err("consultas, verdad y base no cuadran".into());
    }

    let t = Instant::now();
    let b = Base::build(d, &base);
    // Mismo nprobe por defecto que kioku (`ivf::default_nprobe`).
    let nprobe = match rest.first() {
        Some(s) => s.parse::<usize>().map_err(io("nprobe"))?,
        None => kioku::collection::ivf::default_nprobe(b.nlist as u32, d as u32) as usize,
    }
    .clamp(1, b.nlist);
    let scanned = (base.len() / d) as f64 * nprobe as f64 / b.nlist as f64;
    println!("D={d} N={} nlist={} nprobe={nprobe} (~{scanned:.0} códigos por consulta) ivf {:.1}s", base.len() / d, b.nlist, t.elapsed().as_secs_f64());

    let (rc, qps, p50) = measure(&queries, d, &truth, |q| b.search_int8(q, nprobe));
    println!("int8 directo          {:>5} B  R=todo  recall={rc:.4} q/s={qps:>7.0} p50={p50:>6.0}us", d + 4);

    let shortlists: Vec<usize> = parse_list::<usize>("R", "20,40,80,160,320")?.iter().map(|s| s.parse().map_err(io("R"))).collect::<R<_>>()?;
    for bits in parse_list::<u32>("RQ", "1,2,3")? {
        let bits: u32 = bits.parse().map_err(io("RQ"))?;
        if !(1..=8).contains(&bits) { return Err(format!("RQ: {bits} bits fuera de 1..=8")); }
        let t = Instant::now();
        let rq = Rq::build(&b, bits)?;
        let train_s = t.elapsed().as_secs_f64();
        for &r in &shortlists {
            let (rc, qps, p50) = measure(&queries, d, &truth, |q| rq.search(&b, q, nprobe, r));
            println!("rabitq{bits}       {:>6.1} B  R={r:<4}  recall={rc:.4} q/s={qps:>7.0} p50={p50:>6.0}us  (codif {train_s:.1}s)", rq.bytes_per_code());
        }
    }

    let configs = parse_list::<u32>("PQ", if d <= 128 { "8:16,8:32,4:32,4:64" } else { "8:48,8:96,4:96,4:192" })?;
    for cfg in configs {
        let (bits, m) = cfg.split_once(':').ok_or_else(|| format!("PQ: «{cfg}» no es bits:m"))?;
        let bits: u32 = bits.parse().map_err(io("PQ bits"))?;
        let m: usize = m.parse().map_err(io("PQ m"))?;
        if !(1..=8).contains(&bits) { return Err(format!("PQ: {bits} bits fuera de 1..=8")); }
        let t = Instant::now();
        let pq = Pq::build(&b, bits, m)?;
        let train_s = t.elapsed().as_secs_f64();
        for &r in &shortlists {
            let (rc, qps, p50) = measure(&queries, d, &truth, |q| pq.search(&b, q, nprobe, r));
            println!("pq{bits} m={m:<4} {:>6.1} B  R={r:<4}  recall={rc:.4} q/s={qps:>7.0} p50={p50:>6.0}us  (train {train_s:.1}s)", pq.bytes_per_code());
        }
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
