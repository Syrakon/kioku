//! Cuantización escalar int8 simétrica por vector (`diseno-vectorial.md`
//! §4.2): lo que se lee para re-rankear los candidatos de RaBitQ.
//!
//! Formato: `[escala f32 LE][dim × i8]`, con `x_i ≈ escala · q_i` y
//! `q_i ∈ [−127, 127]`. Se usa −127 y no −128 para que la cuantización sea
//! simétrica: `q(−x) = −q(x)`. El error por coordenada es como mucho
//! `escala / 2`.

use alloc::vec::Vec;

use wide::bytemuck::cast;
use wide::{f32x8, i16x16, i16x8, i32x8, i8x16};

use super::{check_vector, fmath};
use crate::{Error, Result};

const QMAX: f32 = 127.0;

/// Longitud codificada para una dimensión.
pub const fn encoded_len(dim: usize) -> usize {
    4 + dim
}

/// Codifica `v` (longitud `dim`).
pub fn encode(v: &[f32], dim: usize) -> Result<Vec<u8>> {
    check_vector(v, dim)?;
    let max = v.iter().fold(0.0f32, |m, &x| m.max(fmath::abs(x)));
    let scale = if max > 0.0 { max / QMAX } else { 0.0 };
    let inv = if scale > 0.0 { 1.0 / scale } else { 0.0 };
    let mut out = Vec::with_capacity(encoded_len(dim));
    out.extend_from_slice(&scale.to_le_bytes());
    for &x in v {
        let q = fmath::round_i32(x * inv).clamp(-127, 127) as i8;
        out.push(q as u8);
    }
    Ok(out)
}

/// Como [`encode`], con los mismos `q_i` y el mismo formato, pero con la
/// escala `‖v‖ / ‖q‖` en vez del paso del redondeo, para que el vector
/// decuantizado tenga la norma del original. Es la de los vectores de datos.
///
/// Así el error queda casi perpendicular a `v`, y como los vecinos de una
/// consulta se le parecen, apenas toca su puntuación: con
/// `multilingual-e5-base` la desviación del error baja de 2,6·10⁻⁴ a
/// 1,3·10⁻⁴ con los mismos bytes. La escala difiere del paso en menos de una
/// parte en 1.000 a las dimensiones habituales, y quien lee no distingue las
/// dos: las bases con vectores de [`encode`] valen igual, incluso mezclados.
pub fn encode_keeping_norm(v: &[f32], dim: usize) -> Result<Vec<u8>> {
    let mut out = encode(v, dim)?;
    let (head, data) = out.split_at_mut(4);
    let q_norm_sq: u64 = data.iter().map(|&b| u64::from((b as i8).unsigned_abs()).pow(2)).sum();
    // `q` solo es nulo si `v` lo es o si su paso no cabe en un `f32`:
    // entonces se queda la escala de `encode`.
    if q_norm_sq > 0 {
        let scale = fmath::sqrt_f64(super::norm_sq_f64(v) / q_norm_sq as f64) as f32;
        head.copy_from_slice(&scale.to_le_bytes());
    }
    Ok(out)
}

/// Mayor `|qᵢ|` de una consulta `i16` con la que [`Int8::dot_i16`] no
/// desborda a dimensión `dim`: `127 · qmax · dim ≤ i32::MAX`.
pub fn i16_query_max(dim: usize) -> i16 {
    let m = i32::MAX as usize / (127 * dim.max(1));
    m.min(i16::MAX as usize) as i16
}

/// Cuantiza `q` a `i16` con la mayor escala que admite
/// [`i16_query_max`]. Devuelve la escala: `qᵢ ≈ escala · out[i]`.
pub fn quantize_query(q: &[f32], out: &mut Vec<i16>) -> f32 {
    let qmax = f32::from(i16_query_max(q.len()));
    let max = q.iter().fold(0.0f32, |m, &x| m.max(fmath::abs(x)));
    let scale = if max > 0.0 { max / qmax } else { 0.0 };
    let inv = if scale > 0.0 { 1.0 / scale } else { 0.0 };
    out.clear();
    out.extend(q.iter().map(|&x| fmath::round_i32(x * inv).clamp(-(qmax as i32), qmax as i32) as i16));
    scale
}

/// Vista de un vector int8 guardado.
#[derive(Debug, Clone, Copy)]
pub struct Int8<'a> {
    pub scale: f32,
    data: &'a [u8],
}

impl<'a> Int8<'a> {
    pub fn parse(bytes: &'a [u8], dim: usize) -> Result<Self> {
        let expected = encoded_len(dim);
        if bytes.len() != expected {
            return Err(Error::CodeLength { expected: expected as u32, found: bytes.len() as u32 });
        }
        let (head, data) = bytes.split_at(4);
        let (head, _) = head.as_chunks::<4>();
        let scale = match head {
            [s] => f32::from_le_bytes(*s),
            _ => return Err(Error::CodeLength { expected: expected as u32, found: bytes.len() as u32 }),
        };
        Ok(Self { scale, data })
    }

    pub fn dim(&self) -> usize {
        self.data.len()
    }

    /// Escribe el vector decuantizado en `out` (longitud `dim`).
    pub fn decode(&self, out: &mut [f32]) -> Result<()> {
        if out.len() != self.data.len() {
            return Err(Error::DimensionMismatch {
                expected: self.data.len() as u32,
                found: out.len() as u32,
            });
        }
        for (o, &b) in out.iter_mut().zip(self.data) {
            *o = f32::from(b as i8) * self.scale;
        }
        Ok(())
    }

    /// `⟨v, q⟩` con `q` en `f32`. Ocho acumuladores, como `quant::dot`.
    ///
    /// Los ocho carriles van en un registro (`f32x8`): de 16 en 16 bytes, se
    /// extienden a `i16` y luego a `i32`, y se pasan a `f32` (exacto en
    /// [−127, 127]). Multiplicación y suma van por separado, sin FMA, así que
    /// cada carril redondea igual que el bucle escalar: el resultado es el
    /// mismo bit a bit, con o sin SIMD.
    pub fn dot(&self, q: &[f32]) -> f32 {
        let n = self.data.len().min(q.len());
        let (d16, d16r) = self.data[..n].as_chunks::<16>();
        let (q16, q16r) = q[..n].as_chunks::<16>();
        let mut acc = f32x8::ZERO;
        for (d, x) in d16.iter().zip(q16) {
            let wide16 = i16x16::from_i8x16(i8x16::new(cast::<[u8; 16], [i8; 16]>(*d)));
            let [lo, hi]: [i16x8; 2] = cast(wide16);
            let [x0, x1]: [f32x8; 2] = cast(*x);
            acc += f32x8::from_i32x8(i32x8::from_i16x8(lo)) * x0;
            acc += f32x8::from_i32x8(i32x8::from_i16x8(hi)) * x1;
        }
        let mut acc = acc.to_array();
        let (dc, dr) = d16r.as_chunks::<8>();
        let (qc, qr) = q16r.as_chunks::<8>();
        for (d, x) in dc.iter().zip(qc) {
            for l in 0..8 {
                acc[l] += f32::from(d[l] as i8) * x[l];
            }
        }
        let mut s = ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
        for (&d, &x) in dr.iter().zip(qr) {
            s += f32::from(d as i8) * x;
        }
        s * self.scale
    }

    /// [`dot`](Self::dot) para el re-rank: cuatro registros de ocho
    /// carriles, de 32 en 32 bytes, para que las sumas no esperen unas a
    /// otras. Otro orden de sumas, así que puede diferir de `dot` en los
    /// últimos bits; es igual en cualquier CPU (`wide` hace las mismas
    /// operaciones carril a carril, con o sin SIMD).
    pub fn dot_fast(&self, q: &[f32]) -> f32 {
        let n = self.data.len().min(q.len());
        let (d32, dr) = self.data[..n].as_chunks::<32>();
        let (q32, qr) = q[..n].as_chunks::<32>();
        let mut acc = [f32x8::ZERO; 4];
        for (d, x) in d32.iter().zip(q32) {
            let [d0, d1]: [[u8; 16]; 2] = cast(*d);
            let x: [f32x8; 4] = cast(*x);
            let mut lanes = [i32x8::ZERO; 4];
            for (j, half) in [d0, d1].into_iter().enumerate() {
                let [lo, hi]: [i16x8; 2] = cast(i16x16::from_i8x16(i8x16::new(cast::<[u8; 16], [i8; 16]>(half))));
                lanes[2 * j] = i32x8::from_i16x8(lo);
                lanes[2 * j + 1] = i32x8::from_i16x8(hi);
            }
            for i in 0..4 {
                acc[i] += f32x8::from_i32x8(lanes[i]) * x[i];
            }
        }
        let mut s = ((acc[0] + acc[1]) + (acc[2] + acc[3])).reduce_add();
        for (&d, &x) in dr.iter().zip(qr) {
            s += f32::from(d as i8) * x;
        }
        s * self.scale
    }

    /// `Σ vᵢ·qᵢ` en enteros, sin escalas: quien llama multiplica por
    /// `scale` y por la de `q`. Con `|qᵢ| ≤ i32::MAX / (127·dim)` no
    /// desborda (ver [`i16_query_max`]). De 16 en 16 coordenadas, con una
    /// multiplicación y suma por pares (`vpmaddwd` en AVX2).
    pub fn dot_i16(&self, q: &[i16]) -> i32 {
        let n = self.data.len().min(q.len());
        let (d16, dr) = self.data[..n].as_chunks::<16>();
        let (q16, qr) = q[..n].as_chunks::<16>();
        let mut acc = [i32x8::ZERO; 2];
        for (j, (d, x)) in d16.iter().zip(q16).enumerate() {
            let dv = i16x16::from_i8x16(i8x16::new(cast::<[u8; 16], [i8; 16]>(*d)));
            acc[j & 1] += dv.dot(cast::<[i16; 16], i16x16>(*x));
        }
        let mut s = (acc[0] + acc[1]).reduce_add();
        for (&d, &x) in dr.iter().zip(qr) {
            s += i32::from(d as i8) * i32::from(x);
        }
        s
    }

    /// Las coordenadas sin escalar, ensanchadas a `i16`, para usar este
    /// vector como consulta de [`dot_i16`](Self::dot_i16).
    pub fn widen(&self, out: &mut Vec<i16>) {
        out.clear();
        out.extend(self.data.iter().map(|&b| i16::from(b as i8)));
    }

    /// `‖v‖²` del vector decuantizado. Exacto: suma de enteros.
    pub fn norm_sq(&self) -> f32 {
        let s: i64 = self.data.iter().map(|&b| i64::from(b as i8) * i64::from(b as i8)).sum();
        s as f32 * self.scale * self.scale
    }

    /// `‖v − q‖²`, con `q_norm_sq = ‖q‖²` calculado una vez por consulta.
    pub fn l2_sq(&self, q: &[f32], q_norm_sq: f32) -> f32 {
        (self.norm_sq() + q_norm_sq - 2.0 * self.dot(q)).max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quant::dot;
    use alloc::vec;

    fn sample(dim: usize) -> Vec<f32> {
        (0..dim).map(|i| (((i * 7919) % 1009) as f32 - 504.0) / 311.0).collect()
    }

    #[test]
    fn roundtrip_error_is_at_most_half_a_step() {
        for dim in [1, 7, 384, 768, 1536] {
            let v = sample(dim);
            let bytes = encode(&v, dim).unwrap();
            assert_eq!(bytes.len(), encoded_len(dim));
            let q = Int8::parse(&bytes, dim).unwrap();
            let mut out = vec![0.0f32; dim];
            q.decode(&mut out).unwrap();
            for (a, b) in v.iter().zip(&out) {
                assert!((a - b).abs() <= q.scale * 0.5 + 1e-6, "dim={dim}: {a} vs {b}");
            }
        }
    }

    /// Con [`encode_keeping_norm`] el decuantizado tiene la norma del
    /// original y los mismos enteros que con [`encode`], y su error en la
    /// dirección del propio vector es mucho menor.
    #[test]
    fn keeping_the_norm_shrinks_the_error_along_the_vector() {
        let (mut kept, mut plain) = (0.0f64, 0.0f64);
        let mut r = crate::quant::rng::SplitMix64::new(5);
        for _ in 0..50 {
            let dim = 768;
            let v: Vec<f32> = (0..dim).map(|_| (0..4).map(|_| (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32).sum::<f32>() - 2.0).collect();
            let (a, b) = (encode_keeping_norm(&v, dim).unwrap(), encode(&v, dim).unwrap());
            assert_eq!(a[4..], b[4..]);
            let (a, b) = (Int8::parse(&a, dim).unwrap(), Int8::parse(&b, dim).unwrap());
            let norm_sq = dot(&v, &v);
            assert!((a.norm_sq() / norm_sq - 1.0).abs() < 1e-5);
            kept += f64::from((a.dot(&v) / norm_sq - 1.0).abs());
            plain += f64::from((b.dot(&v) / norm_sq - 1.0).abs());
        }
        assert!(kept * 5.0 < plain, "{kept} frente a {plain}");
        assert_eq!(encode_keeping_norm(&[0.0; 10], 10).unwrap(), encode(&[0.0; 10], 10).unwrap());
        assert_eq!(encode_keeping_norm(&[f32::NAN], 1).unwrap_err(), encode(&[f32::NAN], 1).unwrap_err());
    }

    #[test]
    fn symmetric_and_extremes_saturate_exactly() {
        let v = [-2.0f32, 2.0, 1.0, -1.0, 0.0];
        let bytes = encode(&v, 5).unwrap();
        let data: Vec<i8> = bytes[4..].iter().map(|&b| b as i8).collect();
        assert_eq!(data, vec![-127, 127, 64, -64, 0]);
    }

    #[test]
    fn zero_vector_is_all_zeros() {
        let bytes = encode(&[0.0; 10], 10).unwrap();
        let q = Int8::parse(&bytes, 10).unwrap();
        assert_eq!(q.scale, 0.0);
        assert_eq!(q.dot(&[1.0; 10]), 0.0);
        assert_eq!(q.norm_sq(), 0.0);
    }

    #[test]
    fn dot_fast_is_close_to_dot() {
        for dim in [1usize, 15, 31, 32, 33, 384, 768] {
            let v = sample(dim);
            let bytes = encode(&v, dim).unwrap();
            let q8 = Int8::parse(&bytes, dim).unwrap();
            let q: Vec<f32> = (0..dim).map(|i| ((i * 31 % 97) as f32 - 48.0) / 29.0).collect();
            let (a, b) = (q8.dot(&q), q8.dot_fast(&q));
            assert!((a - b).abs() <= 1e-4 * (1.0 + a.abs()), "dim={dim}: {a} vs {b}");
        }
    }

    /// `dot_i16` es la suma entera exacta, y con la consulta cuantizada se
    /// acerca a `dot`.
    #[test]
    fn dot_i16_is_exact_and_close_to_dot() {
        for dim in [1usize, 15, 16, 17, 33, 384, 768] {
            let v = sample(dim);
            let bytes = encode(&v, dim).unwrap();
            let q8 = Int8::parse(&bytes, dim).unwrap();
            let q: Vec<f32> = (0..dim).map(|i| ((i * 31 % 97) as f32 - 48.0) / 29.0).collect();
            let mut qi = Vec::new();
            let qs = quantize_query(&q, &mut qi);
            let want: i64 = bytes[4..].iter().zip(&qi).map(|(&a, &b)| i64::from(a as i8) * i64::from(b)).sum();
            assert_eq!(i64::from(q8.dot_i16(&qi)), want, "dim={dim}");
            let (a, b) = (q8.dot(&q), q8.dot_i16(&qi) as f32 * q8.scale * qs);
            assert!((a - b).abs() <= 1e-3 * (1.0 + a.abs()), "dim={dim}: {a} vs {b}");
        }
        assert_eq!(i16_query_max(384), i16::MAX);
        let big = 1 << 16;
        assert!(127i64 * i64::from(i16_query_max(big)) * big as i64 <= i64::from(i32::MAX));
    }

    #[test]
    fn dot_and_l2_match_the_decoded_vector() {
        let dim = 768;
        let v = sample(dim);
        let q: Vec<f32> = sample(dim).iter().rev().map(|x| x * 0.5 + 0.1).collect();
        let bytes = encode(&v, dim).unwrap();
        let iv = Int8::parse(&bytes, dim).unwrap();
        let mut dec = vec![0.0f32; dim];
        iv.decode(&mut dec).unwrap();
        let d_ref = dot(&dec, &q);
        assert!((iv.dot(&q) - d_ref).abs() <= 1e-3 * d_ref.abs().max(1.0));
        let l2_ref: f32 = dec.iter().zip(&q).map(|(a, b)| (a - b) * (a - b)).sum();
        let l2 = iv.l2_sq(&q, dot(&q, &q));
        assert!((l2 - l2_ref).abs() <= 1e-3 * l2_ref.max(1.0), "{l2} vs {l2_ref}");
        // Y contra el original sin cuantizar, con la cota de medio paso.
        let bound: f32 = q.iter().map(|x| x.abs()).sum::<f32>() * iv.scale * 0.5;
        assert!((iv.dot(&q) - dot(&v, &q)).abs() <= bound);
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(encode(&[1.0; 3], 4).unwrap_err(), Error::DimensionMismatch { expected: 4, found: 3 });
        assert_eq!(encode(&[f32::INFINITY], 1).unwrap_err(), Error::NonFiniteVector);
        assert_eq!(
            Int8::parse(&[0u8; 5], 2).unwrap_err(),
            Error::CodeLength { expected: 6, found: 5 }
        );
    }
}
