//! Rotación aleatoria estructurada (`diseno-vectorial.md` §4.1).
//!
//! RaBitQ necesita una rotación aleatoria ortogonal `R` aplicada igual a los
//! datos y a las consultas: reparte la energía del vector entre todas las
//! coordenadas, de modo que el signo de cada una lleve información. La
//! matriz densa de referencia cuesta `D² × 4` bytes (2,3 MB a D = 768) y
//! `D²` multiplicaciones por vector. Esta cuesta 8 bytes (la semilla) y
//! O(D log D).
//!
//! Sobre el vector rellenado a `n = padded_dim(D)` (múltiplo de 64), con `m`
//! la mayor potencia de dos `≤ n`, se aplican [`ROUNDS`] rondas de:
//!
//! 1. Cambio de signo aleatorio de cada coordenada (diagonal ±1).
//! 2. Transformada de Walsh-Hadamard normalizada sobre un bloque de `m`
//!    coordenadas: el primero en las rondas pares, el último en las impares.
//! 3. Si `n ≠ m`, un paso de Kac: cada par `(x_i, x_{i+n/2})` se gira 45°.
//!
//! Cada paso es ortogonal, así que la composición también: conserva normas y
//! productos escalares. Los pasos 2 y 3 son lo que hace que un bloque que no
//! es potencia de dos (768 = 512 + 256) se mezcle entero y no por mitades.
//! Que la mezcla baste se mide, no se supone: `tests/quant.rs` compara el
//! error de RaBitQ con esta rotación contra una densa de Gram-Schmidt.

use alloc::vec::Vec;

use super::rng::SplitMix64;
use super::{check_dim, check_vector, fmath, padded_dim};
use crate::{Error, Result};

/// Número de rondas. Cuatro es lo que usa la implementación de referencia de
/// RaBitQ para su rotación FHT-Kac; menos deja coordenadas mal mezcladas
/// cuando `n` no es potencia de dos.
pub const ROUNDS: usize = 4;

/// Rotación definida por `(dim, seed)`. No guarda nada más: los signos se
/// regeneran de la semilla en cada aplicación, que cuesta `n / 64`
/// llamadas al generador por ronda, despreciable frente a la transformada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rotation {
    dim: usize,
    padded: usize,
    block: usize,
    seed: u64,
}

impl Rotation {
    pub fn new(dim: usize, seed: u64) -> Result<Self> {
        check_dim(dim)?;
        let padded = padded_dim(dim);
        // Mayor potencia de dos ≤ padded. padded ≥ 64, así que existe.
        let block = 1usize << (usize::BITS - 1 - padded.leading_zeros());
        Ok(Self { dim, padded, block, seed })
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Longitud de la salida: la dimensión rellenada.
    pub fn padded_dim(&self) -> usize {
        self.padded
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Rota `input` (longitud `dim`) y escribe el resultado en `out`
    /// (longitud `padded_dim`). Rechaza `NaN`/infinitos.
    pub fn apply(&self, input: &[f32], out: &mut [f32]) -> Result<()> {
        check_vector(input, self.dim)?;
        if out.len() != self.padded {
            return Err(Error::DimensionMismatch {
                expected: self.padded as u32,
                found: out.len() as u32,
            });
        }
        out[..self.dim].copy_from_slice(input);
        out[self.dim..].fill(0.0);
        self.rotate_in_place(out);
        Ok(())
    }

    /// Igual que [`apply`](Self::apply), devolviendo un `Vec` nuevo.
    pub fn apply_vec(&self, input: &[f32]) -> Result<Vec<f32>> {
        let mut out = alloc::vec![0.0f32; self.padded];
        self.apply(input, &mut out)?;
        Ok(out)
    }

    fn rotate_in_place(&self, x: &mut [f32]) {
        let n = self.padded;
        let m = self.block;
        let words = n / 64;
        let mut rng = SplitMix64::new(self.seed);
        for round in 0..ROUNDS {
            for w in 0..words {
                let signs = rng.next_u64();
                let base = w * 64;
                for b in 0..64 {
                    if (signs >> b) & 1 == 1 {
                        x[base + b] = -x[base + b];
                    }
                }
            }
            if round % 2 == 0 {
                fwht(&mut x[..m]);
            } else {
                fwht(&mut x[n - m..]);
            }
            if n != m {
                kac(x);
            }
        }
    }
}

/// Walsh-Hadamard normalizada (`H / √m`), en el sitio. `x.len()` es potencia
/// de dos.
fn fwht(x: &mut [f32]) {
    let n = x.len();
    let mut h = 1;
    while h < n {
        for chunk in x.chunks_mut(2 * h) {
            let (lo, hi) = chunk.split_at_mut(h);
            for (a, b) in lo.iter_mut().zip(hi.iter_mut()) {
                let (u, v) = (*a, *b);
                *a = u + v;
                *b = u - v;
            }
        }
        h *= 2;
    }
    let s = 1.0 / fmath::sqrt(n as f32);
    for v in x.iter_mut() {
        *v *= s;
    }
}

/// Paso de Kac: gira 45° cada par `(x_i, x_{i+n/2})`. `n` es par.
fn kac(x: &mut [f32]) {
    let half = x.len() / 2;
    let (lo, hi) = x.split_at_mut(half);
    let s = core::f32::consts::FRAC_1_SQRT_2;
    for (a, b) in lo.iter_mut().zip(hi.iter_mut()) {
        let (u, v) = (*a, *b);
        *a = (u + v) * s;
        *b = (u - v) * s;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quant::dot;
    use alloc::vec;

    fn vector(dim: usize, salt: u64) -> Vec<f32> {
        let mut r = SplitMix64::new(salt);
        (0..dim).map(|_| ((r.next_u64() >> 40) as f32 / (1u64 << 24) as f32) - 0.5).collect()
    }

    #[test]
    fn block_is_the_largest_power_of_two() {
        for (d, padded, block) in [(1, 64, 64), (384, 384, 256), (768, 768, 512), (1024, 1024, 1024), (1536, 1536, 1024), (3072, 3072, 2048)] {
            let r = Rotation::new(d, 1).unwrap();
            assert_eq!((r.padded_dim(), r.block), (padded, block), "d={d}");
        }
    }

    #[test]
    fn preserves_norms_and_inner_products() {
        for d in [1, 3, 63, 64, 65, 100, 384, 768, 1000, 1536] {
            let r = Rotation::new(d, 0xC0FFEE ^ d as u64).unwrap();
            let a = vector(d, 1);
            let b = vector(d, 2);
            let ra = r.apply_vec(&a).unwrap();
            let rb = r.apply_vec(&b).unwrap();
            let (na, nra) = (dot(&a, &a), dot(&ra, &ra));
            assert!((na - nra).abs() <= 1e-4 * na.max(1.0), "d={d}: |a|² {na} vs {nra}");
            let (ab, rab) = (dot(&a, &b), dot(&ra, &rb));
            assert!((ab - rab).abs() <= 1e-4 * na.max(1.0), "d={d}: <a,b> {ab} vs {rab}");
        }
    }

    #[test]
    fn is_deterministic_and_depends_on_the_seed() {
        let a = vector(768, 9);
        let r1 = Rotation::new(768, 42).unwrap();
        let r2 = Rotation::new(768, 43).unwrap();
        assert_eq!(r1.apply_vec(&a).unwrap(), r1.apply_vec(&a).unwrap());
        assert_ne!(r1.apply_vec(&a).unwrap(), r2.apply_vec(&a).unwrap());
    }

    /// Un vector concentrado en una sola coordenada tiene que salir repartido:
    /// es exactamente para lo que existe la rotación.
    #[test]
    fn spreads_a_one_hot_vector() {
        for d in [384, 768, 1024] {
            let r = Rotation::new(d, 7).unwrap();
            let mut e = vec![0.0f32; d];
            e[d / 3] = 1.0;
            let out = r.apply_vec(&e).unwrap();
            let max = out.iter().fold(0.0f32, |m, &v| m.max(fmath::abs(v)));
            // Repartido uniformemente cada coordenada valdría 1/√d; se exige
            // que ninguna se lleve más de 8× eso.
            assert!(max < 8.0 / fmath::sqrt(d as f32), "d={d}: max {max}");
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(Rotation::new(0, 1), Err(Error::InvalidDimension { dim: 0 }));
        let r = Rotation::new(10, 1).unwrap();
        let mut out = vec![0.0f32; 64];
        assert_eq!(
            r.apply(&[0.0; 9], &mut out),
            Err(Error::DimensionMismatch { expected: 10, found: 9 })
        );
        assert_eq!(
            r.apply(&[0.0; 10], &mut out[..63]),
            Err(Error::DimensionMismatch { expected: 64, found: 63 })
        );
        let mut bad = [0.0f32; 10];
        bad[3] = f32::NAN;
        assert_eq!(r.apply(&bad, &mut out), Err(Error::NonFiniteVector));
    }
}
