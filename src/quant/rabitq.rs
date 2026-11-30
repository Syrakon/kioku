//! RaBitQ de 1 bit (Gao y Long, SIGMOD 2024), `diseno-vectorial.md` §4.1.
//!
//! ## Qué se guarda
//!
//! Para un vector `o` con residuo `r = o − c` respecto a su centroide `c`
//! (`c = 0` en el índice plano), y `r' = R·r` rotado:
//!
//! - un bit por coordenada: `b_i = [r'_i > 0]`;
//! - `rnorm = ‖r‖`;
//! - `ipo = ⟨ō, r/‖r‖⟩ = Σ|r'_i| / (√n · ‖r‖)`, donde `ō = Rᵀ x̄` y
//!   `x̄ = (2b − 1)/√n` es el vértice del hipercubo más alineado con `r'`.
//!
//! Formato: `[bits: n/8 bytes, palabras u64 LE][rnorm f32 LE][ipo f32 LE]`,
//! con `n = padded_dim(dim)`. Para D = 768, 104 bytes.
//!
//! ## Qué se estima
//!
//! Para una consulta `q` cualquiera (sin normalizar), con `q' = R·q`:
//!
//! ```text
//! ⟨r, q⟩ ≈ rnorm / ipo · ⟨x̄, q'⟩
//!        = rnorm / ipo · (2·S − T) / √n,   S = Σ_{b_i=1} q'_i,  T = Σ q'_i
//! ```
//!
//! que es el estimador de RaBitQ escalado por `‖r‖` (es lineal en `q`, así
//! que no hace falta normalizar la consulta). Con él:
//!
//! - producto escalar / coseno: `⟨o, q⟩ = ⟨r, q⟩ + ⟨c, q⟩`, rotando `q` una
//!   vez para toda la base;
//! - L2: `‖o − q‖² = ‖r‖² + ‖q − c‖² − 2⟨r, q − c⟩`, rotando `q − c` una vez
//!   por lista.
//!
//! ## Rápido y exacto
//!
//! [`Query::estimate`] cuantiza `q'` a 4 bits por coordenada y calcula `S`
//! con cuatro popcount por palabra: es el camino del escaneo.
//! [`Query::estimate_exact`] calcula `S` en `f32` coordenada a coordenada:
//! es la referencia contra la que se prueba el rápido.

use alloc::vec::Vec;

use super::{check_vector, fmath, norm_sq_f64, Rotation};
use crate::{Error, Result};

/// Bits por coordenada de la consulta en el camino rápido. Cuatro es lo que
/// el artículo muestra suficiente: el error que añade queda muy por debajo
/// del del propio código de 1 bit.
pub const QUERY_BITS: usize = 4;

/// Constante de confianza por defecto de la cota de error (ε₀ del artículo).
///
/// La cota es, en la práctica, ε₀ desviaciones típicas del error del
/// estimador. **Con 1,9 se cumple en ~94 % de los pares vector-consulta**
/// (medido en `estimates_inner_products_within_the_bound`, igual en todas las
/// dimensiones), no en «casi todos». Es el valor del artículo para decidir
/// qué re-rankear, donde fallar la cota solo importa si el vector afectado
/// estaba en el verdadero top-k *y* el error va en la dirección que lo saca.
/// Quien necesite una cota más conservadora usa
/// [`Query::error_bound_eps`] con 3,0 (> 99,5 % medido).
pub const EPSILON0: f32 = 1.9;

/// Longitud del código para una dimensión (sin rellenar).
pub const fn code_len(dim: usize) -> usize {
    super::padded_dim(dim) / 8 + 8
}

/// Codifica el residuo `r` (longitud `rot.dim()`).
pub fn encode(rot: &Rotation, residual: &[f32]) -> Result<Vec<u8>> {
    check_vector(residual, rot.dim())?;
    let rotated = rot.apply_vec(residual)?;
    let rnorm = fmath::sqrt_f64(norm_sq_f64(residual));
    Ok(encode_rotated(&rotated, rnorm))
}

/// Codifica un residuo **ya rotado** (longitud múltiplo de 64) cuya norma
/// antes de rotar es `rnorm`. Existe para poder probar el estimador con otra
/// rotación (la densa de referencia de `tests/quant.rs`) sin duplicarlo.
///
/// Si `rotated.len()` no es múltiplo de 64, las coordenadas sobrantes del
/// final se ignoran; `encode` nunca le pasa una longitud así.
pub fn encode_rotated(rotated: &[f32], rnorm: f64) -> Vec<u8> {
    let words = rotated.len() / 64;
    let n = words * 64;
    let mut out = Vec::with_capacity(words * 8 + 8);
    let mut sum_abs = 0.0f64;
    for chunk in rotated[..n].chunks(64) {
        let mut w = 0u64;
        for (b, &v) in chunk.iter().enumerate() {
            if v > 0.0 {
                w |= 1 << b;
            }
            sum_abs += f64::from(fmath::abs(v));
        }
        out.extend_from_slice(&w.to_le_bytes());
    }
    // Residuo nulo (el vector es su centroide): la estimación tiene que dar
    // cero, y con rnorm = 0 lo da para cualquier ipo. ipo = 1 evita dividir
    // por cero sin tratar el caso en el escaneo.
    let ipo = if rnorm > 0.0 && sum_abs > 0.0 {
        sum_abs / (fmath::sqrt_f64(n as f64) * rnorm)
    } else {
        1.0
    };
    out.extend_from_slice(&(rnorm as f32).to_le_bytes());
    out.extend_from_slice(&(ipo as f32).to_le_bytes());
    out
}

/// Vista de un código guardado, sin copiar los bits.
#[derive(Debug, Clone, Copy)]
pub struct Code<'a> {
    bits: &'a [[u8; 8]],
    pub rnorm: f32,
    pub ipo: f32,
}

impl<'a> Code<'a> {
    /// Interpreta `bytes` como el código de un vector de dimensión `dim`.
    pub fn parse(bytes: &'a [u8], dim: usize) -> Result<Self> {
        let expected = code_len(dim);
        if bytes.len() != expected {
            return Err(Error::CodeLength { expected: expected as u32, found: bytes.len() as u32 });
        }
        let (bits, tail) = bytes.split_at(expected - 8);
        let (bits, _) = bits.as_chunks::<8>();
        let (tail, _) = tail.as_chunks::<4>();
        let (rnorm, ipo) = match tail {
            [a, b] => (f32::from_le_bytes(*a), f32::from_le_bytes(*b)),
            _ => return Err(Error::CodeLength { expected: expected as u32, found: bytes.len() as u32 }),
        };
        Ok(Self { bits, rnorm, ipo })
    }

    fn word(&self, i: usize) -> u64 {
        u64::from_le_bytes(self.bits[i])
    }

    fn words(&self) -> usize {
        self.bits.len()
    }
}

/// Consulta preparada para estimar contra códigos de una rotación dada.
///
/// Prepararla cuesta una rotación (O(n log n)) y es lo único que asigna
/// memoria; estimar contra cada código ya no asigna.
#[derive(Debug, Clone)]
pub struct Query {
    /// `q'`, la consulta rotada, para el camino exacto.
    rotated: Vec<f32>,
    /// `QUERY_BITS` planos de bits por palabra, intercalados:
    /// `planes[w * QUERY_BITS + j]` es el bit `j` de las 64 coordenadas de la
    /// palabra `w`.
    planes: Vec<u64>,
    /// Cuantización de `q'`: `q'_i ≈ lo + delta · u_i`, `u_i ∈ [0, 15]`.
    lo: f32,
    delta: f32,
    /// `T` exacto y `T` de la consulta cuantizada.
    sum: f32,
    sum_quant: f32,
    /// `‖q‖`, para la cota de error.
    norm: f32,
    /// `‖q‖²`, para L2.
    norm_sq: f32,
    inv_sqrt_n: f32,
}

impl Query {
    /// Prepara `q` (longitud `rot.dim()`). Para L2 en IVF, `q` es `q − c`.
    pub fn new(rot: &Rotation, q: &[f32]) -> Result<Self> {
        check_vector(q, rot.dim())?;
        let rotated = rot.apply_vec(q)?;
        let norm_sq = norm_sq_f64(q);
        Ok(Self::from_rotated(rotated, norm_sq))
    }

    /// Prepara una consulta **ya rotada** cuya norma al cuadrado antes de
    /// rotar es `norm_sq`. Pareja de [`encode_rotated`].
    pub fn from_rotated(rotated: Vec<f32>, norm_sq: f64) -> Self {
        let n = (rotated.len() / 64) * 64;
        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
        let mut sum = 0.0f64;
        for &v in &rotated[..n] {
            lo = lo.min(v);
            hi = hi.max(v);
            sum += f64::from(v);
        }
        if n == 0 {
            (lo, hi) = (0.0, 0.0);
        }
        let levels = ((1u32 << QUERY_BITS) - 1) as f32;
        let delta = (hi - lo) / levels;
        let inv = if delta > 0.0 { 1.0 / delta } else { 0.0 };
        let mut planes = alloc::vec![0u64; (n / 64) * QUERY_BITS];
        let mut sum_u = 0u64;
        for (w, chunk) in rotated[..n].chunks(64).enumerate() {
            for (b, &v) in chunk.iter().enumerate() {
                let u = fmath::round_i32((v - lo) * inv).clamp(0, levels as i32) as u64;
                sum_u += u;
                for j in 0..QUERY_BITS {
                    planes[w * QUERY_BITS + j] |= ((u >> j) & 1) << b;
                }
            }
        }
        let sum_quant = (f64::from(lo) * n as f64 + f64::from(delta) * sum_u as f64) as f32;
        let inv_sqrt_n = if n > 0 { 1.0 / fmath::sqrt(n as f32) } else { 0.0 };
        Self {
            rotated,
            planes,
            lo,
            delta,
            sum: sum as f32,
            sum_quant,
            norm: fmath::sqrt_f64(norm_sq) as f32,
            norm_sq: norm_sq as f32,
            inv_sqrt_n,
        }
    }

    /// `‖q‖²` de la consulta tal como se preparó.
    pub fn norm_sq(&self) -> f32 {
        self.norm_sq
    }

    /// Estimación rápida de `⟨r, q⟩` (popcount sobre la consulta de 4 bits).
    pub fn estimate(&self, code: &Code<'_>) -> f32 {
        let words = code.words().min(self.planes.len() / QUERY_BITS);
        let mut ones = 0u64;
        let mut weighted = 0u64;
        for w in 0..words {
            let b = code.word(w);
            ones += u64::from(b.count_ones());
            let p = &self.planes[w * QUERY_BITS..(w + 1) * QUERY_BITS];
            for (j, plane) in p.iter().enumerate() {
                weighted += u64::from((b & plane).count_ones()) << j;
            }
        }
        let s = self.lo * ones as f32 + self.delta * weighted as f32;
        self.scale(code, 2.0 * s - self.sum_quant)
    }

    /// Estimación de referencia de `⟨r, q⟩`, con `q'` en `f32`.
    pub fn estimate_exact(&self, code: &Code<'_>) -> f32 {
        let words = code.words().min(self.rotated.len() / 64);
        let mut s = 0.0f32;
        for w in 0..words {
            let b = code.word(w);
            for (i, &v) in self.rotated[w * 64..(w + 1) * 64].iter().enumerate() {
                if (b >> i) & 1 == 1 {
                    s += v;
                }
            }
        }
        self.scale(code, 2.0 * s - self.sum)
    }

    fn scale(&self, code: &Code<'_>, two_s_minus_t: f32) -> f32 {
        if code.ipo.is_nan() || code.ipo <= 0.0 {
            return 0.0;
        }
        code.rnorm / code.ipo * two_s_minus_t * self.inv_sqrt_n
    }

    /// Distancia L2 al cuadrado estimada, `‖r‖² + ‖q‖² − 2⟨r, q⟩`, para una
    /// consulta preparada sobre `q − c`.
    pub fn estimate_l2(&self, code: &Code<'_>) -> f32 {
        (code.rnorm * code.rnorm + self.norm_sq - 2.0 * self.estimate(code)).max(0.0)
    }

    /// Semianchura de la cota de error de [`estimate_exact`](Self::estimate_exact)
    /// con ε₀ = [`EPSILON0`]: `|estimación − ⟨r, q⟩| ≤` esto en ~94 % de los
    /// pares (ver [`EPSILON0`]).
    pub fn error_bound(&self, code: &Code<'_>) -> f32 {
        self.error_bound_eps(code, EPSILON0)
    }

    /// La cota del artículo con ε₀ = `eps`:
    /// `√((1 − ipo²) / ipo²) · ε₀ / √(n − 1)`, escalada por `‖r‖·‖q‖` porque
    /// aquí ni el residuo ni la consulta van normalizados. Sirve para decidir
    /// cuántos candidatos re-rankear sin perder el verdadero top-k.
    pub fn error_bound_eps(&self, code: &Code<'_>, eps: f32) -> f32 {
        let n = self.rotated.len() / 64 * 64;
        if n < 2 || code.ipo.is_nan() || code.ipo <= 0.0 {
            return f32::INFINITY;
        }
        let ipo = code.ipo.min(1.0);
        let spread = fmath::sqrt((1.0 - ipo * ipo) / (ipo * ipo));
        code.rnorm * self.norm * spread * eps / fmath::sqrt((n - 1) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quant::dot;
    use crate::quant::rng::SplitMix64;
    use alloc::vec;

    fn gaussianish(dim: usize, r: &mut SplitMix64) -> Vec<f32> {
        // Suma de cuatro uniformes: aproximadamente normal y sin `ln`/`cos`,
        // que no están en `core`.
        (0..dim)
            .map(|_| {
                (0..4).map(|_| (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32).sum::<f32>() - 2.0
            })
            .collect()
    }

    #[test]
    fn code_length_and_layout() {
        assert_eq!(code_len(768), 104);
        assert_eq!(code_len(384), 56);
        assert_eq!(code_len(1), 16);
        let rot = Rotation::new(100, 5).unwrap();
        let code = encode(&rot, &vec![1.0; 100]).unwrap();
        assert_eq!(code.len(), code_len(100));
        let c = Code::parse(&code, 100).unwrap();
        assert!((c.rnorm - 10.0).abs() < 1e-5);
        assert!(c.ipo > 0.0 && c.ipo <= 1.0);
    }

    #[test]
    fn parse_rejects_wrong_lengths() {
        let bytes = vec![0u8; 103];
        assert_eq!(
            Code::parse(&bytes, 768).unwrap_err(),
            Error::CodeLength { expected: 104, found: 103 }
        );
    }

    #[test]
    fn zero_residual_estimates_zero() {
        let rot = Rotation::new(64, 1).unwrap();
        let code = encode(&rot, &vec![0.0; 64]).unwrap();
        let c = Code::parse(&code, 64).unwrap();
        let q = Query::new(&rot, &vec![1.0; 64]).unwrap();
        assert_eq!(q.estimate(&c), 0.0);
        assert_eq!(q.estimate_exact(&c), 0.0);
    }

    /// El estimador recupera el producto escalar con error acotado, y el
    /// camino rápido no se aleja del exacto más de una fracción de la cota.
    #[test]
    fn estimates_inner_products_within_the_bound() {
        let dim = 384;
        let rot = Rotation::new(dim, 0xABCD).unwrap();
        let mut r = SplitMix64::new(11);
        let data: Vec<Vec<f32>> = (0..200).map(|_| gaussianish(dim, &mut r)).collect();
        let codes: Vec<Vec<u8>> = data.iter().map(|v| encode(&rot, v).unwrap()).collect();
        let mut inside = 0usize;
        let mut inside_wide = 0usize;
        let mut total = 0usize;
        let mut fast_gap = 0.0f64;
        let mut bound_sum = 0.0f64;
        for _ in 0..20 {
            let qv = gaussianish(dim, &mut r);
            let q = Query::new(&rot, &qv).unwrap();
            for (v, code) in data.iter().zip(&codes) {
                let c = Code::parse(code, dim).unwrap();
                let truth = dot(v, &qv);
                let exact = q.estimate_exact(&c);
                let bound = q.error_bound(&c);
                if (exact - truth).abs() <= bound {
                    inside += 1;
                }
                if (exact - truth).abs() <= q.error_bound_eps(&c, 3.0) {
                    inside_wide += 1;
                }
                fast_gap += f64::from((q.estimate(&c) - exact).abs());
                bound_sum += f64::from(bound);
                total += 1;
            }
        }
        // ε₀ = 1,9 ≈ 1,9 desviaciones típicas: ~94 %. Si esto sube a ~100 %
        // la cota se ha vuelto inútilmente ancha; si baja, el estimador o la
        // rotación se han estropeado.
        let coverage = inside as f64 / total as f64;
        assert!((0.91..=0.97).contains(&coverage), "cobertura con ε₀=1,9: {coverage}");
        let wide = inside_wide as f64 / total as f64;
        assert!(wide >= 0.995, "cobertura con ε₀=3: {wide}");
        // El camino de 4 bits añade un error medio de menos de un 25 % de
        // la cota media.
        assert!(fast_gap / bound_sum < 0.25, "rápido vs exacto: {}", fast_gap / bound_sum);
    }

    #[test]
    fn l2_estimate_is_close() {
        let dim = 768;
        let rot = Rotation::new(dim, 3).unwrap();
        let mut r = SplitMix64::new(4);
        let v = gaussianish(dim, &mut r);
        let qv = gaussianish(dim, &mut r);
        let c = encode(&rot, &v).unwrap();
        let q = Query::new(&rot, &qv).unwrap();
        let truth: f32 = v.iter().zip(&qv).map(|(a, b)| (a - b) * (a - b)).sum();
        let est = q.estimate_l2(&Code::parse(&c, dim).unwrap());
        assert!((est - truth).abs() / truth < 0.1, "{est} vs {truth}");
    }

    #[test]
    fn query_rejects_bad_input() {
        let rot = Rotation::new(8, 1).unwrap();
        assert_eq!(
            Query::new(&rot, &[0.0; 7]).unwrap_err(),
            Error::DimensionMismatch { expected: 8, found: 7 }
        );
        assert_eq!(encode(&rot, &[f32::NAN; 8]).unwrap_err(), Error::NonFiniteVector);
    }
}
