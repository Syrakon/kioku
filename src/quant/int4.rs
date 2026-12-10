//! Cuantización escalar de 4 bits por vector, sacada del int8: el primer
//! filtro del re-rank del grafo (`collection/graph.rs`). No sustituye al
//! int8: con MiniLM a D = 384, ni 7 bits ordenan los 10 mejores igual que
//! él, porque las puntuaciones de los vecinos están a ~0,005 unas de otras.
//! Sirve para elegir, con una cota de error, los pocos candidatos cuyo int8
//! hay que leer.
//!
//! Formato: `[escala f32 LE][‖v‖² f32 LE][dim / 2 bytes]`, con
//! `x_i ≈ escala · (u_i − 8)` y `u_i ∈ [1, 15]`: simétrico como el int8.
//! En cada bloque de 32 coordenadas, el byte `j` lleva la `j` en el nibble
//! bajo y la `16 + j` en el alto, para desempaquetar 16 de golpe.

use alloc::vec::Vec;

use wide::bytemuck::cast;
use wide::{i16x16, i32x8, i8x16};

use super::fmath;
use super::int8::Int8;
use crate::{Error, Result};

const QMAX: f32 = 7.0;
const HEAD: usize = 8;

/// Longitud codificada para una dimensión (múltiplo de 32).
pub const fn encoded_len(dim: usize) -> usize {
    HEAD + dim / 2
}

/// Codifica el vector int8 `v` en `out`. `v.dim()` tiene que ser múltiplo
/// de 32.
pub fn encode_from_int8(v: &Int8<'_>, out: &mut Vec<u8>) -> Result<()> {
    let dim = v.dim();
    if !dim.is_multiple_of(32) {
        return Err(Error::CodeLength { expected: dim.next_multiple_of(32) as u32, found: dim as u32 });
    }
    let mut c = Vec::new();
    v.widen(&mut c);
    let m = c.iter().fold(0i16, |a, &x| a.max(x.abs()));
    let k = if m > 0 { QMAX / f32::from(m) } else { 0.0 };
    let scale = if m > 0 { v.scale * f32::from(m) / QMAX } else { 0.0 };
    out.extend_from_slice(&scale.to_le_bytes());
    out.extend_from_slice(&v.norm_sq().to_le_bytes());
    let u = |x: i16| (fmath::round_i32(f32::from(x) * k).clamp(-7, 7) + 8) as u8;
    for block in c.as_chunks::<32>().0 {
        let (lo, hi) = block.split_at(16);
        out.extend(lo.iter().zip(hi).map(|(&a, &b)| u(a) | (u(b) << 4)));
    }
    Ok(())
}

/// Vista de un vector de 4 bits guardado.
#[derive(Debug, Clone, Copy)]
pub struct Int4<'a> {
    pub scale: f32,
    pub norm_sq: f32,
    data: &'a [u8],
}

impl<'a> Int4<'a> {
    pub fn parse(bytes: &'a [u8], dim: usize) -> Result<Self> {
        if bytes.len() != encoded_len(dim) || !dim.is_multiple_of(32) {
            return Err(Error::CodeLength { expected: encoded_len(dim) as u32, found: bytes.len() as u32 });
        }
        let (head, data) = bytes.split_at(HEAD);
        let (w, _) = head.as_chunks::<4>();
        let [s, n] = [w[0], w[1]].map(f32::from_le_bytes);
        Ok(Self { scale: s, norm_sq: n, data })
    }

    /// `Σ uᵢ·qᵢ` en enteros, con `uᵢ ∈ [0, 15]` sin restar el 8: quien
    /// llama resta `8·Σqᵢ` y multiplica por las escalas. `q` es la consulta
    /// de [`int8::quantize_query`](super::int8::quantize_query): con ella no
    /// desborda, porque 15 < 127.
    pub fn dot_i16_biased(&self, q: &[i16]) -> i32 {
        let (d16, _) = self.data.as_chunks::<16>();
        let (q32, _) = q.as_chunks::<32>();
        let mask = i16x16::splat(0x0F);
        let mut acc = [i32x8::ZERO; 2];
        for (d, x) in d16.iter().zip(q32) {
            let w = i16x16::from_i8x16(i8x16::new(cast::<[u8; 16], [i8; 16]>(*d)));
            let [lo, hi]: [i16x16; 2] = cast(*x);
            acc[0] += (w & mask).dot(lo);
            acc[1] += ((w >> 4_i32) & mask).dot(hi);
        }
        (acc[0] + acc[1]).reduce_add()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quant::int8;

    fn sample(dim: usize, seed: usize) -> Vec<f32> {
        (0..dim).map(|i| (((i + seed) * 37 % 101) as f32 - 50.0) / 31.0).collect()
    }

    /// El producto con la consulta `i16` es la suma entera exacta, y
    /// descontado el sesgo se acerca al del int8 dentro del error de
    /// redondeo.
    #[test]
    fn dot_matches_the_int8_within_the_rounding_error() {
        for dim in [32usize, 64, 384, 768] {
            let bytes = int8::encode(&sample(dim, 3), dim).unwrap();
            let v8 = Int8::parse(&bytes, dim).unwrap();
            let mut enc = Vec::new();
            encode_from_int8(&v8, &mut enc).unwrap();
            let v4 = Int4::parse(&enc, dim).unwrap();
            assert_eq!(v4.norm_sq, v8.norm_sq());

            let q = sample(dim, 11);
            let mut qi = Vec::new();
            let qs = int8::quantize_query(&q, &mut qi);
            let mut u = Vec::new();
            for block in enc[HEAD..].as_chunks::<16>().0 {
                u.extend(block.iter().map(|b| i64::from(b & 0x0F)));
                u.extend(block.iter().map(|b| i64::from(b >> 4)));
            }
            let want: i64 = u.iter().zip(&qi).map(|(&a, &b)| a * i64::from(b)).sum();
            assert_eq!(i64::from(v4.dot_i16_biased(&qi)), want, "dim={dim}");

            let qsum: i32 = qi.iter().map(|&x| i32::from(x)).sum();
            let est = (v4.dot_i16_biased(&qi) - 8 * qsum) as f32 * v4.scale * qs;
            let exact = v8.dot(&q);
            let bound = v4.scale / 2.0 * q.iter().map(|x| x.abs()).sum::<f32>() + 1e-3;
            assert!((est - exact).abs() <= bound, "dim={dim}: {est} vs {exact}, cota {bound}");
        }
        let bytes = int8::encode(&sample(48, 0), 48).unwrap();
        assert!(encode_from_int8(&Int8::parse(&bytes, 48).unwrap(), &mut Vec::new()).is_err());
    }

    /// Un vector nulo da escala 0 y producto 0.
    #[test]
    fn zero_vector() {
        let bytes = int8::encode(&[0.0; 64], 64).unwrap();
        let mut enc = Vec::new();
        encode_from_int8(&Int8::parse(&bytes, 64).unwrap(), &mut enc).unwrap();
        let v4 = Int4::parse(&enc, 64).unwrap();
        assert_eq!(v4.scale, 0.0);
    }
}
