//! RaBitQ extendido (Gao et al., SIGMOD 2025), `diseno-vectorial.md` §4.4.
//!
//! ## Qué se guarda
//!
//! Con `b` bits por coordenada, cada coordenada del residuo rotado `r'` se
//! guarda como un entero `u_i ∈ [0, 2^b)`, y el vector reconstruido es
//! `y_i = u_i − c`, `c = (2^b − 1)/2`. El bit alto de `u_i` es el signo de
//! `r'_i`: es exactamente el bit del código de 1 bit ([`rabitq`]), que se
//! sigue guardando y escaneando igual. Lo que añade este módulo va detrás
//! del código de 1 bit:
//!
//! ```text
//! [código de 1 bit: rabitq::code_len(dim)]
//! [bits bajos: b − 1 planos de n/8 bytes, el plano j es el bit j de u_i]
//! [cos f32 LE]
//! ```
//!
//! `cos = ⟨y, r'⟩ / (‖y‖·‖r'‖)`. Los `u_i` salen de redondear `t·r'_i + c`
//! con la escala `t` que maximiza `cos`, entre [`SCALES`] candidatas: es el
//! vértice de la rejilla más alineado con `r'`, como el de 1 bit lo es del
//! hipercubo.
//!
//! ## Qué se estima
//!
//! ```text
//! ⟨r, q⟩ ≈ ‖r‖ · ⟨y, q'⟩ / ⟨y, o⟩ = ‖r‖ / (‖y‖·cos) · (Σ u_i q'_i − c · Σ q'_i)
//! ```
//!
//! con `o = r'/‖r'‖`. Con `b = 1` es el estimador de [`rabitq`]. La cota de
//! error tiene la misma forma, con `cos` en lugar de `ipo`:
//! `‖r‖·‖q‖ · √((1 − cos²)/cos²) · ε₀ / √(n − 1)`. Que se cumpla con la misma
//! cobertura se mide, no se supone (`the_bound_covers_like_one_bit`).
//!
//! ## Cuándo se usa
//!
//! No en el escaneo: el escaneo sigue siendo FastScan sobre el bit alto, y
//! poda con su cota. A los candidatos que sobreviven se les recalcula la
//! estimación con los `b` bits ([`Query::estimate`]), con una cota mucho
//! más estrecha, y el re-rank int8 solo lee los que esa cota no descarta.
//! `Σ u_i q'_i` se calcula con la consulta cuantizada a [`QUERY_BITS`] bits
//! y popcount, `b · QUERY_BITS` por palabra de 64 coordenadas.

use alloc::vec::Vec;

use super::{fmath, padded_dim, rabitq};
use crate::{Error, Result};

/// Bits por coordenada admitidos: el de 1 bit no usa este módulo, y por
/// encima de 4 el código ya ocupa la mitad que el int8.
pub const MAX_BITS: u8 = 4;

/// Bits por coordenada de la consulta. Con 4, como en el escaneo, el error
/// de cuantizar la consulta sería comparable al de un código de 3 bits.
pub const QUERY_BITS: usize = 8;

/// Escalas probadas al codificar. El coseno mejora menos de un 0,1 % más
/// allá de unas pocas decenas.
pub const SCALES: u8 = 64;

/// Bits por coordenada que se usan si no se piden otros: los justos para
/// que el código mida unos 48 bytes, que es donde el escaneo deja de ser el
/// límite del recall (`examples/pq.rs`). 3 a D = 128, 2 a 192 y 256, 1 desde
/// 384.
pub const fn default_bits(dim: usize) -> u8 {
    let bits = 384usize.div_ceil(padded_dim(dim));
    if bits > MAX_BITS as usize { MAX_BITS } else if bits == 0 { 1 } else { bits as u8 }
}

/// Bytes que añade un código de `bits` bits a uno de 1 bit; 0 con `bits = 1`.
pub const fn extra_len(dim: usize, bits: u8) -> usize {
    if bits <= 1 { 0 } else { padded_dim(dim) / 8 * (bits as usize - 1) + 4 }
}

/// Longitud total del código: el de 1 bit más lo que añade este.
pub const fn code_len(dim: usize, bits: u8) -> usize {
    rabitq::code_len(dim) + extra_len(dim, bits)
}

/// Comprueba que `bits` esté en `1..=MAX_BITS`.
pub fn check_bits(bits: u8) -> Result<()> {
    if bits == 0 || bits > MAX_BITS {
        return Err(Error::InvalidCodeBits { bits, max: MAX_BITS });
    }
    Ok(())
}

/// Codifica un residuo **ya rotado** (longitud múltiplo de 64) de norma
/// `rnorm` antes de rotar, con `bits` bits por coordenada. Con `bits = 1`
/// es [`rabitq::encode_rotated`].
pub fn encode_rotated(rotated: &[f32], rnorm: f64, bits: u8) -> Vec<u8> {
    let mut out = rabitq::encode_rotated(rotated, rnorm);
    if bits <= 1 {
        return out;
    }
    let n = rotated.len() / 64 * 64;
    let v = &rotated[..n];
    let half = 1i32 << (bits - 1);
    let top = (1i32 << bits) - 1;
    let c = top as f32 / 2.0;
    let norm = fmath::sqrt_f64(super::norm_sq_f64(v)) as f32;
    let maxabs = v.iter().fold(0.0f32, |m, &x| m.max(fmath::abs(x)));
    let mut best: Vec<u8> = alloc::vec![0; n];
    let mut best_cos = 0.0f32;
    if norm > 0.0 && maxabs > 0.0 {
        let mut u: Vec<u8> = alloc::vec![0; n];
        for k in 1..=SCALES {
            let t = (c + 0.5) / maxabs * f32::from(k) / f32::from(SCALES / 2);
            let (mut yo, mut yy) = (0.0f64, 0.0f64);
            for (ui, &x) in u.iter_mut().zip(v) {
                // El bit alto tiene que ser el del código de 1 bit
                // (`x > 0`): el redondeo se acota a su mitad de la rejilla.
                let (lo, hi) = if x > 0.0 { (half, top) } else { (0, half - 1) };
                let q = fmath::round_i32(t * x + c).clamp(lo, hi);
                *ui = q as u8;
                let y = f64::from(q as f32 - c);
                yo += y * f64::from(x);
                yy += y * y;
            }
            let cos = (yo / (fmath::sqrt_f64(yy) * f64::from(norm))) as f32;
            if cos > best_cos {
                best_cos = cos;
                best.copy_from_slice(&u);
            }
        }
    } else {
        // Residuo nulo: la estimación tiene que dar cero, y con rnorm = 0 lo
        // da para cualquier código. El de 1 bit pone todos los signos a 0;
        // aquí, la mitad de abajo, y cos = 1 evita dividir por cero.
        best.fill((half - 1) as u8);
        best_cos = 1.0;
    }
    for j in 0..bits - 1 {
        for chunk in best.chunks(64) {
            let mut w = 0u64;
            for (b, &ui) in chunk.iter().enumerate() {
                w |= u64::from((ui >> j) & 1) << b;
            }
            out.extend_from_slice(&w.to_le_bytes());
        }
    }
    out.extend_from_slice(&best_cos.to_le_bytes());
    out
}

/// Lo que se recalcula por candidato: los `bits` planos del código (los
/// bajos y, el último, el de signo) seguidos, `bits · n/8` bytes, y sus
/// factores.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Factors {
    /// `Σ u_i`.
    usum: u32,
    /// `‖r‖`, para L2.
    rnorm: f32,
    /// `‖r‖ / (‖y‖·cos)`, o 0 con un `cos` no válido.
    scale: f32,
    /// `‖r‖ · √((1 − cos²)/cos²)`, o ∞ con un `cos` no válido.
    spread: f32,
}

impl Factors {
    /// `rnorm²`.
    pub fn rnorm_sq(&self) -> f32 {
        self.rnorm * self.rnorm
    }

    /// Bytes de [`to_bytes`](Self::to_bytes).
    pub const LEN: usize = 16;

    /// `[usum u32][rnorm f32][scale f32][spread f32]`, LE: para guardarlos
    /// pegados a los planos ([`record_len`]) y leer las dos cosas de una
    /// línea de caché.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[..4].copy_from_slice(&self.usum.to_le_bytes());
        out[4..8].copy_from_slice(&self.rnorm.to_le_bytes());
        out[8..12].copy_from_slice(&self.scale.to_le_bytes());
        out[12..].copy_from_slice(&self.spread.to_le_bytes());
        out
    }

    pub fn from_bytes(b: &[u8; Self::LEN]) -> Self {
        let (w, _) = b.as_chunks::<4>();
        Self { usum: u32::from_le_bytes(w[0]), rnorm: f32::from_le_bytes(w[1]), scale: f32::from_le_bytes(w[2]), spread: f32::from_le_bytes(w[3]) }
    }
}

/// Bytes por código en memoria: los `bits` planos de [`parse`] y los
/// [`Factors`] detrás. 64 a D = 128 con 3 bits: una línea de caché.
pub const fn record_len(dim: usize, bits: u8) -> usize {
    padded_dim(dim) / 8 * bits as usize + Factors::LEN
}

/// Los planos y los factores de un registro de [`record_len`] bytes.
pub fn split_record(rec: &[u8]) -> Option<(&[u8], Factors)> {
    let at = rec.len().checked_sub(Factors::LEN)?;
    let (planes, f) = rec.split_at(at);
    Some((planes, Factors::from_bytes(f.try_into().ok()?)))
}

/// Separa un código de `bits` bits en el de 1 bit y sus planos, y escribe
/// en `planes` los `bits` planos (bajos y signo) para [`Query::estimate`].
/// Devuelve el código de 1 bit y los factores del extendido.
pub fn parse<'a>(bytes: &'a [u8], dim: usize, bits: u8, planes: &mut Vec<u8>) -> Result<(rabitq::Code<'a>, Factors)> {
    check_bits(bits)?;
    let expected = code_len(dim, bits);
    if bytes.len() != expected || bits < 2 {
        return Err(Error::CodeLength { expected: expected as u32, found: bytes.len() as u32 });
    }
    let (one, rest) = bytes.split_at(rabitq::code_len(dim));
    let code = rabitq::Code::parse(one, dim)?;
    let (low, cos) = rest.split_at(rest.len() - 4);
    let cos = cos.try_into().map(f32::from_le_bytes).map_err(|_| Error::CodeLength { expected: expected as u32, found: bytes.len() as u32 })?;
    let n = padded_dim(dim);
    let start = planes.len();
    planes.extend_from_slice(low);
    planes.extend_from_slice(code.bit_bytes());
    let all = &planes[start..];
    // `Σ u_i = Σ_j 2^j·|U_j|` y `Σ u_i² = Σ_{j,k} 2^(j+k)·|U_j ∧ U_k|`, con
    // `U_j` el plano j: popcount por palabra en vez de recorrer coordenadas.
    let stride = n / 8;
    let plane = |j: usize| all[j * stride..(j + 1) * stride].as_chunks::<8>().0.iter().map(|w| u64::from_le_bytes(*w));
    let (mut usum, mut usq) = (0u64, 0u64);
    for j in 0..usize::from(bits) {
        usum += plane(j).map(|w| u64::from(w.count_ones())).sum::<u64>() << j;
        for k in 0..usize::from(bits) {
            usq += plane(j).zip(plane(k)).map(|(a, b)| u64::from((a & b).count_ones())).sum::<u64>() << (j + k);
        }
    }
    let c = f64::from((1u32 << bits) - 1) / 2.0;
    // `Σ (u_i − c)² = Σ u_i² − 2c·Σ u_i + n·c²`, exacto en f64.
    let yy = usq as f64 - 2.0 * c * usum as f64 + n as f64 * c * c;
    let usum = usum as u32;
    let ynorm = fmath::sqrt_f64(yy) as f32;
    let f = if cos.is_nan() || cos <= 0.0 || ynorm <= 0.0 {
        Factors { usum, rnorm: code.rnorm, scale: 0.0, spread: f32::INFINITY }
    } else {
        let cos = cos.min(1.0);
        Factors { usum, rnorm: code.rnorm, scale: code.rnorm / (ynorm * cos), spread: code.rnorm * fmath::sqrt((1.0 - cos * cos) / (cos * cos)) }
    };
    Ok((code, f))
}

/// Consulta preparada para [`estimate`](Query::estimate): `q'` cuantizada a
/// [`QUERY_BITS`] bits, en planos de bits por palabra.
#[derive(Debug, Clone)]
pub struct Query {
    bits: usize,
    /// `planes[w · QUERY_BITS + k]`: bit `k` de las 64 coordenadas de la
    /// palabra `w`.
    planes: Vec<u64>,
    lo: f32,
    delta: f32,
    /// `Σ q'_i` de la consulta cuantizada.
    sum_quant: f32,
    norm_sq: f32,
    /// `‖q‖ / √(n − 1)`; ∞ con n < 2.
    bound_q: f32,
}

impl Query {
    /// A partir de la consulta de 1 bit (misma rotación), para códigos de
    /// `bits` bits.
    pub fn new(q: &rabitq::Query, bits: u8) -> Self {
        let rotated = q.rotated();
        let n = rotated.len() / 64 * 64;
        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
        for &v in &rotated[..n] {
            lo = lo.min(v);
            hi = hi.max(v);
        }
        if n == 0 {
            (lo, hi) = (0.0, 0.0);
        }
        let levels = ((1u32 << QUERY_BITS) - 1) as f32;
        let delta = (hi - lo) / levels;
        let inv = if delta > 0.0 { 1.0 / delta } else { 0.0 };
        let mut planes = alloc::vec![0u64; n / 64 * QUERY_BITS];
        let mut sum_w = 0u64;
        for (w, chunk) in rotated[..n].chunks(64).enumerate() {
            for (b, &v) in chunk.iter().enumerate() {
                let u = fmath::round_i32((v - lo) * inv).clamp(0, levels as i32) as u64;
                sum_w += u;
                for k in 0..QUERY_BITS {
                    planes[w * QUERY_BITS + k] |= ((u >> k) & 1) << b;
                }
            }
        }
        let sum_quant = (f64::from(lo) * n as f64 + f64::from(delta) * sum_w as f64) as f32;
        Self { bits: usize::from(bits), planes, lo, delta, sum_quant, norm_sq: q.norm_sq(), bound_q: q.bound_q() }
    }

    /// Estimación de `⟨r, q⟩` con los planos de [`parse`].
    pub fn estimate(&self, planes: &[u8], f: &Factors) -> f32 {
        let words = self.planes.len() / QUERY_BITS;
        let stride = words * 8;
        let mut weighted = 0u64;
        for j in 0..self.bits {
            let plane = planes.get(j * stride..(j + 1) * stride).unwrap_or(&[]);
            for (bytes, q) in plane.as_chunks::<8>().0.iter().zip(self.planes.as_chunks::<QUERY_BITS>().0) {
                let b = u64::from_le_bytes(*bytes);
                for (k, qk) in q.iter().enumerate() {
                    weighted += u64::from((b & qk).count_ones()) << (j + k);
                }
            }
        }
        let c = ((1u32 << self.bits) - 1) as f32 / 2.0;
        let uq = self.lo * f.usum as f32 + self.delta * weighted as f32;
        f.scale * (uq - c * self.sum_quant)
    }

    /// L2 al cuadrado estimada a partir de [`estimate`](Self::estimate),
    /// para una consulta preparada sobre `q − c`.
    pub fn l2(&self, est: f32, f: &Factors) -> f32 {
        (f.rnorm * f.rnorm + self.norm_sq - 2.0 * est).max(0.0)
    }

    /// Semianchura de la cota de error con ε₀ = `eps`.
    pub fn bound(&self, f: &Factors, eps: f32) -> f32 {
        if f.spread.is_infinite() || self.bound_q.is_infinite() {
            return f32::INFINITY;
        }
        f.spread * self.bound_q * eps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quant::rng::SplitMix64;
    use crate::quant::{dot, Rotation};
    use alloc::vec;

    fn gaussianish(dim: usize, r: &mut SplitMix64) -> Vec<f32> {
        (0..dim).map(|_| (0..4).map(|_| (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32).sum::<f32>() - 2.0).collect()
    }

    fn encode(rot: &Rotation, v: &[f32], bits: u8) -> Vec<u8> {
        let rotated = rot.apply_vec(v).unwrap();
        encode_rotated(&rotated, crate::quant::fmath::sqrt_f64(crate::quant::norm_sq_f64(v)), bits)
    }

    #[test]
    fn lengths_and_defaults() {
        assert_eq!(code_len(128, 1), rabitq::code_len(128));
        assert_eq!(code_len(128, 3), rabitq::code_len(128) + 2 * 16 + 4);
        assert_eq!(default_bits(128), 3);
        assert_eq!(default_bits(100), 3);
        assert_eq!(default_bits(192), 2);
        assert_eq!(default_bits(256), 2);
        assert_eq!(default_bits(384), 1);
        assert_eq!(default_bits(32768), 1);
        assert_eq!(default_bits(1), 4);
        assert!(check_bits(0).is_err() && check_bits(5).is_err() && check_bits(4).is_ok());
        let rot = Rotation::new(100, 1).unwrap();
        for bits in 1..=MAX_BITS {
            assert_eq!(encode(&rot, &vec![0.5; 100], bits).len(), code_len(100, bits));
        }
    }

    /// El código de 1 bit que lleva delante es el mismo que el de
    /// `rabitq`, y el bit alto de cada `u_i` es su signo.
    #[test]
    fn the_high_bit_is_the_one_bit_code() {
        let rot = Rotation::new(128, 7).unwrap();
        let mut r = SplitMix64::new(9);
        for _ in 0..20 {
            let v = gaussianish(128, &mut r);
            let one = encode(&rot, &v, 1);
            for bits in 2..=MAX_BITS {
                let ext = encode(&rot, &v, bits);
                assert_eq!(&ext[..one.len()], &one[..]);
                let mut planes = Vec::new();
                parse(&ext, 128, bits, &mut planes).unwrap();
                let stride = 128 / 8;
                assert_eq!(&planes[(usize::from(bits) - 1) * stride..], &one[..stride]);
            }
        }
    }

    #[test]
    fn zero_residual_estimates_zero() {
        let rot = Rotation::new(64, 1).unwrap();
        let code = encode(&rot, &vec![0.0; 64], 3);
        let mut planes = Vec::new();
        let (_, f) = parse(&code, 64, 3, &mut planes).unwrap();
        let q = Query::new(&rabitq::Query::new(&rot, &vec![1.0; 64]).unwrap(), 3);
        assert_eq!(q.estimate(&planes, &f), 0.0);
    }

    #[test]
    fn parse_rejects_wrong_lengths_and_bits() {
        let mut planes = Vec::new();
        let bytes = vec![0u8; code_len(128, 3) - 1];
        assert!(matches!(parse(&bytes, 128, 3, &mut planes), Err(Error::CodeLength { .. })));
        assert!(matches!(parse(&bytes, 128, 9, &mut planes), Err(Error::InvalidCodeBits { .. })));
    }

    /// Con más bits el error medio cae (~a la mitad por bit), y la cota con
    /// ε₀ = 3 se cumple en más del 99,5 % de los pares, como la de 1 bit.
    #[test]
    fn the_bound_covers_like_one_bit() {
        for dim in [128usize, 384] {
            let rot = Rotation::new(dim, 0xE47).unwrap();
            let mut r = SplitMix64::new(dim as u64);
            let data: Vec<Vec<f32>> = (0..200).map(|_| gaussianish(dim, &mut r)).collect();
            let queries: Vec<Vec<f32>> = (0..20).map(|_| gaussianish(dim, &mut r)).collect();
            let mut prev_err = f64::INFINITY;
            for bits in 1..=MAX_BITS {
                let (mut inside, mut total, mut err) = (0usize, 0usize, 0.0f64);
                let codes: Vec<Vec<u8>> = data.iter().map(|v| encode(&rot, v, bits)).collect();
                for qv in &queries {
                    let q1 = rabitq::Query::new(&rot, qv).unwrap();
                    let qx = Query::new(&q1, bits.max(2));
                    for (v, code) in data.iter().zip(&codes) {
                        let truth = dot(v, qv);
                        let (est, bound) = if bits == 1 {
                            let c = rabitq::Code::parse(code, dim).unwrap();
                            (q1.estimate(&c), q1.error_bound_eps(&c, 3.0))
                        } else {
                            let mut planes = Vec::new();
                            let (_, f) = parse(code, dim, bits, &mut planes).unwrap();
                            (qx.estimate(&planes, &f), qx.bound(&f, 3.0))
                        };
                        inside += usize::from((est - truth).abs() <= bound);
                        err += f64::from((est - truth).abs());
                        total += 1;
                    }
                }
                let coverage = inside as f64 / total as f64;
                assert!(coverage >= 0.995, "D={dim}, {bits} bits: cobertura {coverage}");
                let err = err / total as f64;
                assert!(err < prev_err * 0.75, "D={dim}, {bits} bits: error medio {err} frente a {prev_err}");
                prev_err = err;
            }
        }
    }
}
