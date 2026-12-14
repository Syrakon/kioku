//! IVF (`diseno-vectorial.md` §5.3): centroides, asignación, k-means.
//!
//! Todo en espacio rotado, como el resto de la colección. Los centroides se
//! guardan en int8 y **se usan siempre decuantizados**: el residuo de un
//! código es `v − c` con el `c` que se lee de disco, así que el invariante 5
//! (todo código de la lista `l` está calculado sobre el centroide `l`
//! vigente) se cumple bit a bit, no «casi».

use std::vec::Vec;

use super::records::NS_CENTROIDS;
use crate::quant::rng::SplitMix64;
use crate::quant::{dot, int8, Metric};
use crate::tree::Cursor;
use crate::tx::PageSource;
use crate::{Error, Result};

/// Máximo de listas. √100.000 ≈ 316; el tope deja margen de sobra y
/// mantiene `lista + 1` dentro de `u16` para la cota de `put_within`.
pub const MAX_NLIST: u32 = 4096;

/// Centroides decuantizados, `nlist × n` en un solo bloque.
pub(crate) struct Centroids {
    n: usize,
    data: Vec<f32>,
    norm_sq: Vec<f32>,
}

impl Centroids {
    pub(crate) fn from_f32(n: usize, data: Vec<f32>) -> Self {
        let norm_sq = data.chunks(n).map(|c| dot(c, c)).collect();
        Self { n, data, norm_sq }
    }

    /// Lee los centroides de un cursor sobre NS_CENTROIDS. Las claves tienen
    /// que ser exactamente `0..nlist`, en orden.
    pub(crate) fn from_cursor<S: PageSource>(mut cur: Cursor<'_, S>, n: usize, nlist: u32) -> Result<Self> {
        let corrupt = Error::CorruptRecord { ns: NS_CENTROIDS };
        let mut data = Vec::with_capacity(nlist as usize * n);
        let mut expected = 0u32;
        while let Some((k, v)) = cur.next()? {
            let l: [u8; 2] = k.as_slice().try_into().map_err(|_| corrupt)?;
            if u32::from(u16::from_be_bytes(l)) != expected {
                return Err(corrupt);
            }
            let c = int8::Int8::parse(&v, n)?;
            let start = data.len();
            data.resize(start + n, 0.0);
            c.decode(&mut data[start..])?;
            expected += 1;
        }
        if expected != nlist {
            return Err(corrupt);
        }
        Ok(Self::from_f32(n, data))
    }

    pub(crate) fn len(&self) -> usize {
        self.norm_sq.len()
    }

    /// RAM que ocupan, para `Collection::hot_bytes`.
    pub(crate) fn bytes(&self) -> usize {
        (self.data.len() + self.norm_sq.len()) * core::mem::size_of::<f32>()
    }

    pub(crate) fn get(&self, l: usize) -> &[f32] {
        &self.data[l * self.n..(l + 1) * self.n]
    }

    /// `‖c‖²` del centroide `l`.
    pub(crate) fn norm_sq(&self, l: usize) -> f32 {
        self.norm_sq[l]
    }

    /// Lista más cercana en L2: `argmin ‖c‖² − 2⟨v, c⟩`. Es la asignación de
    /// los datos con cualquier métrica; con coseno los vectores ya están
    /// normalizados y L2 ordena igual que el coseno.
    pub(crate) fn nearest(&self, v: &[f32]) -> u16 {
        let mut best = (0usize, f32::INFINITY);
        for l in 0..self.len() {
            let d = self.norm_sq[l] - 2.0 * dot(v, self.get(l));
            if d < best.1 {
                best = (l, d);
            }
        }
        best.0 as u16
    }

    /// Las `nprobe` listas más prometedoras para la consulta `q`, por
    /// `2⟨c, q⟩ − w·‖c‖²`: las de centroide más cercano en L2 (`w` = 1), las
    /// de mayor `⟨c, q⟩` en producto escalar (`w` = 0) y un punto medio en
    /// coseno ([`COSINE_NORM_WEIGHT`]).
    pub(crate) fn probe(&self, q: &[f32], metric: Metric, nprobe: usize) -> Vec<u16> {
        let w = match metric {
            Metric::L2 => 1.0,
            Metric::Cosine => COSINE_NORM_WEIGHT,
            Metric::Dot => 0.0,
        };
        let mut scored: Vec<(u16, f32)> = (0..self.len())
            .map(|l| (l as u16, 2.0 * crate::quant::dot_fast(q, self.get(l)) - w * self.norm_sq[l]))
            .collect();
        // Las `nprobe` mejores sin ordenar todas: selección y luego orden
        // de esas pocas. A igual puntuación, la lista de número menor, como
        // con la ordenación estable de antes.
        let by = |a: &(u16, f32), b: &(u16, f32)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
        let keep = nprobe.max(1);
        if keep < scored.len() {
            scored.select_nth_unstable_by(keep - 1, by);
            scored.truncate(keep);
        }
        scored.sort_unstable_by(by);
        scored.into_iter().map(|(l, _)| l).collect()
    }
}

/// Peso de `‖c‖²` al elegir listas con coseno ([`Centroids::probe`]).
///
/// Con vectores unitarios, `‖c‖` mide lo apretada que está la lista: cuanto
/// menor, más se dispersan sus vectores y más lejos del centroide puede haber
/// un vecino. La distancia L2 (peso 1) favorece las listas dispersas; el
/// producto escalar (peso 0), las apretadas. Con modelos que concentran los
/// vectores en un cono (la familia e5: coseno medio con la media, ~0,85) la
/// consulta queda lejos de todos los centroides y el peso 1 dejaba fuera
/// listas buenas: en código con `multilingual-e5-base`, 71 listas de 316
/// contenían el 86 % de los vecinos, y con 1/2 contienen el 97 %. En los
/// nueve conjuntos medidos (cuatro modelos) 1/2 cubre más que 1, y es el
/// mejor o está a menos de 0,003 del mejor.
const COSINE_NORM_WEIGHT: f32 = 0.5;

/// Dimensión desde la que el `nprobe` por defecto sube a
/// [`default_nprobe`]`(nlist, dim)`, el mayor de ⌈nlist/5⌉ + 16 y ⌈2·nlist/9⌉.
pub const WIDE_DIM: u32 = 768;

/// `nprobe` por defecto: un sexto de las listas por debajo de
/// [`WIDE_DIM`] y un quinto más 16 desde ahí (dos novenos desde 720 listas, lo
/// que había antes), nunca menos de 8 (ni más que
/// `nlist`). Recall@10 con vectores reales y coseno (`bench/rivales/` y, con
/// `multilingual-e5-base`, seis tipos de texto):
///
/// | D (datos) | vectores, listas | `nprobe` | recall@10 |
/// |---|---|---|---|
/// | 384 (MiniLM) | 100.000, 316 | 53 | 0,955 |
/// | 768 (arxiv, instructor-xl) | 100.000, 316 | 80 | 0,967 |
/// | 768 (e5: Wikipedia, arxiv, código) | 100.000, 316 | 80 | 0,951–0,981 |
/// | 768 (e5: Wikipedia, código) | 25.000, 158 | 48 | 0,955–0,960 |
/// | 1536 | 25.000, 158 | 48 | 0,989 |
///
/// Lo que manda es el modelo de embeddings, no D: a 1536 bastaban menos. Pero
/// D es lo único que kioku sabe del modelo, y a 768 una fracción fija se
/// quedaba por debajo de 0,95 en las bases pequeñas: con pocas listas hace
/// falta recorrer una parte mayor, y de ahí el sumando. Más recall pide subir
/// `SearchOpts::nprobe` a costa de velocidad.
pub fn default_nprobe(nlist: u32, dim: u32) -> u32 {
    let wanted = if dim >= WIDE_DIM { (nlist.div_ceil(5) + 16).max((2 * u64::from(nlist)).div_ceil(9) as u32) } else { nlist.div_ceil(6) };
    wanted.max(8).min(nlist)
}

/// k-means de Lloyd sobre una muestra de vectores int8 (espacio rotado,
/// longitud `n`). Inicialización con `k` puntos distintos de la muestra
/// escogidos con `seed`; una lista que se queda vacía se resiembra con el
/// punto de la muestra más alejado de su centroide, que es donde más error
/// hay. Determinista para una misma muestra y semilla.
pub(crate) fn kmeans(sample: &[Vec<u8>], n: usize, k: usize, iterations: u32, seed: u64) -> Result<Vec<f32>> {
    let m = sample.len();
    if m == 0 || k == 0 {
        return Err(Error::TrainNeedsVectors);
    }
    let k = k.min(m);
    let points: Vec<int8::Int8<'_>> = sample.iter().map(|b| int8::Int8::parse(b, n)).collect::<Result<_>>()?;
    let point_norm: Vec<f32> = points.iter().map(int8::Int8::norm_sq).collect();

    // Inicialización: barajado parcial de Fisher-Yates.
    let mut rng = SplitMix64::new(seed);
    let mut order: Vec<usize> = (0..m).collect();
    for i in 0..k {
        let j = i + (rng.next_u64() % (m - i) as u64) as usize;
        order.swap(i, j);
    }
    let mut cent = vec![0.0f32; k * n];
    for (c, &p) in order[..k].iter().enumerate() {
        points[p].decode(&mut cent[c * n..(c + 1) * n])?;
    }

    let mut assign = vec![0usize; m];
    let mut dist = vec![0.0f32; m];
    for _ in 0..iterations.max(1) {
        let norms: Vec<f32> = cent.chunks(n).map(|c| dot(c, c)).collect();
        let mut changed = false;
        for (i, p) in points.iter().enumerate() {
            let mut best = (0usize, f32::INFINITY);
            for (c, cn) in norms.iter().enumerate() {
                let d = cn - 2.0 * p.dot(&cent[c * n..(c + 1) * n]);
                if d < best.1 {
                    best = (c, d);
                }
            }
            changed |= assign[i] != best.0;
            assign[i] = best.0;
            dist[i] = best.1 + point_norm[i];
        }

        let mut sums = vec![0.0f64; k * n];
        let mut counts = vec![0usize; k];
        let mut buf = vec![0.0f32; n];
        for (i, p) in points.iter().enumerate() {
            p.decode(&mut buf)?;
            let c = assign[i];
            counts[c] += 1;
            for (s, &x) in sums[c * n..(c + 1) * n].iter_mut().zip(&buf) {
                *s += f64::from(x);
            }
        }
        for c in 0..k {
            if counts[c] == 0 {
                // Resiembra con el punto peor servido y lo retira de la
                // competición en esta ronda.
                let far = (0..m).max_by(|&a, &b| dist[a].total_cmp(&dist[b])).unwrap_or(0);
                points[far].decode(&mut cent[c * n..(c + 1) * n])?;
                dist[far] = f32::NEG_INFINITY;
                changed = true;
                continue;
            }
            let inv = 1.0 / counts[c] as f64;
            for (x, s) in cent[c * n..(c + 1) * n].iter_mut().zip(&sums[c * n..(c + 1) * n]) {
                *x = (s * inv) as f32;
            }
        }
        if !changed {
            break;
        }
    }
    Ok(cent)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `2⟨c, q⟩ − w·‖c‖²` con las tres métricas, en un caso en el que cada
    /// una elige una lista distinta.
    #[test]
    fn probe_weights_the_centroid_norm_by_metric() {
        let n = 64;
        let mut data = vec![0.0f32; 3 * n];
        // Con q = e₀: ⟨c, q⟩ = 0,5, 0,6 y 0,7; ‖c‖² = 0,25, 0,55 y 0,98.
        for (l, (ip, norm_sq)) in [(0.5f32, 0.25f32), (0.6, 0.55), (0.7, 0.98)].into_iter().enumerate() {
            data[l * n] = ip;
            data[l * n + 1] = (norm_sq - ip * ip).max(0.0).sqrt();
        }
        let cs = Centroids::from_f32(n, data);
        let mut q = vec![0.0f32; n];
        q[0] = 1.0;
        assert_eq!(cs.probe(&q, Metric::L2, 1), [0]);
        assert_eq!(cs.probe(&q, Metric::Cosine, 1), [1]);
        assert_eq!(cs.probe(&q, Metric::Dot, 1), [2]);
        assert_eq!(cs.probe(&q, Metric::Cosine, 3).len(), 3);
    }

    #[test]
    fn default_nprobe_bounds() {
        for dim in [128, 384, 767] {
            assert_eq!(default_nprobe(1, dim), 1);
            assert_eq!(default_nprobe(8, dim), 8);
            assert_eq!(default_nprobe(48, dim), 8);
            assert_eq!(default_nprobe(64, dim), 11);
            assert_eq!(default_nprobe(316, dim), 53);
            assert_eq!(default_nprobe(4096, dim), 683);
        }
        for dim in [WIDE_DIM, 1536, 32768] {
            assert_eq!(default_nprobe(1, dim), 1);
            assert_eq!(default_nprobe(8, dim), 8);
            assert_eq!(default_nprobe(36, dim), 24);
            assert_eq!(default_nprobe(64, dim), 29);
            assert_eq!(default_nprobe(158, dim), 48);
            assert_eq!(default_nprobe(316, dim), 80);
            assert_eq!(default_nprobe(4096, dim), 911);
        }
    }

    /// Tres nubes separadas: k-means con k = 3 tiene que encontrar un
    /// centroide en cada una, sea cual sea la semilla.
    #[test]
    fn kmeans_finds_separated_clouds() {
        let n = 64;
        let centers = [10.0f32, -10.0, 0.0];
        let mut r = SplitMix64::new(1);
        let mut sample = Vec::new();
        for (c, &x) in centers.iter().enumerate() {
            for _ in 0..50 {
                let v: Vec<f32> = (0..n)
                    .map(|i| {
                        let noise = (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32 - 0.5;
                        if i == c { x + noise } else { noise }
                    })
                    .collect();
                sample.push(int8::encode(&v, n).unwrap());
            }
        }
        for seed in 0..5 {
            let cent = kmeans(&sample, n, 3, 20, seed).unwrap();
            let cs = Centroids::from_f32(n, cent);
            let mut found: Vec<usize> = (0..3)
                .map(|c| {
                    let mut probe = vec![0.0f32; n];
                    probe[c] = centers[c];
                    cs.nearest(&probe) as usize
                })
                .collect();
            found.sort_unstable();
            found.dedup();
            assert_eq!(found.len(), 3, "semilla {seed}: dos nubes en el mismo centroide");
        }
    }

    #[test]
    fn kmeans_handles_more_lists_than_points() {
        let n = 64;
        let sample: Vec<Vec<u8>> = (0..3).map(|i| int8::encode(&vec![i as f32; n], n).unwrap()).collect();
        let cent = kmeans(&sample, n, 10, 5, 0).unwrap();
        assert_eq!(cent.len(), 3 * n, "k se recorta al tamaño de la muestra");
        assert_eq!(kmeans(&[], n, 4, 5, 0).unwrap_err(), Error::TrainNeedsVectors);
    }
}
