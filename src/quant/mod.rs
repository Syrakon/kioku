//! Cuantización de vectores: lo que convierte un embedding `f32` en los bytes
//! que guarda kioku y lo que estima distancias a partir de esos bytes.
//!
//! Tres piezas, todas sin estado residente salvo una semilla:
//!
//! - [`Rotation`]: rotación aleatoria **estructurada** (signos aleatorios +
//!   Hadamard rápida por bloques + mezcla entre bloques). Ortogonal, O(D log D)
//!   por vector, y lo único que se guarda de ella es la semilla. Una matriz
//!   densa serían `D² × 4` bytes en RAM por base abierta.
//! - [`rabitq`]: código de 1 bit por coordenada más dos `f32`. Es la
//!   representación que se escanea; el producto escalar se estima con popcount
//!   y con cota de error conocida.
//! - [`exrabitq`]: RaBitQ extendido, 2 a 4 bits por coordenada sobre el
//!   código de 1 bit. Afina la estimación de los candidatos del escaneo.
//! - [`int8`]: cuantización escalar simétrica por vector. Es la que se lee
//!   para re-rankear los candidatos.
//!
//! Ver `docs/diseno-vectorial.md` §4. Todo aquí es `core` + `alloc`: ni
//! `sqrt` viene de `std` (ver `fmath`), para que el mismo vector dé los mismos
//! bytes en un binario `no_std` que en uno con `std`.

pub mod exrabitq;
pub(crate) mod fmath;
pub mod int4;
pub mod int8;
pub mod rabitq;
pub(crate) mod rng;
mod rotation;

pub use rotation::Rotation;

use crate::{Error, Result};

/// Dimensión máxima admitida. Muy por encima de cualquier modelo de embedding
/// actual (3.072 el mayor habitual), y lo bastante baja para que ninguna
/// cuenta intermedia en `u32` pueda desbordar.
pub const MAX_DIM: usize = 1 << 16;

/// Ancho de una palabra de bits del código RaBitQ. La dimensión se rellena
/// con ceros hasta un múltiplo de esto.
pub const WORD_BITS: usize = 64;

/// Dimensión tras el relleno: el múltiplo de [`WORD_BITS`] más pequeño que
/// cabe `dim`. Para 384, 768, 1024, 1536 y 3072 no hay relleno.
pub const fn padded_dim(dim: usize) -> usize {
    dim.div_ceil(WORD_BITS) * WORD_BITS
}

/// Métrica de una colección. Fijada al crearla (`diseno-vectorial.md` §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    /// Coseno. Los vectores se normalizan al insertar, así que se calcula
    /// como producto escalar.
    Cosine,
    /// Producto escalar sin normalizar.
    Dot,
    /// Distancia euclídea (al cuadrado).
    L2,
}

/// Comprueba que `dim` esté en `1..=MAX_DIM`.
pub(crate) fn check_dim(dim: usize) -> Result<()> {
    if dim == 0 || dim > MAX_DIM {
        return Err(Error::InvalidDimension { dim: dim as u32 });
    }
    Ok(())
}

/// Comprueba longitud y finitud de un vector de entrada.
pub(crate) fn check_vector(v: &[f32], dim: usize) -> Result<()> {
    if v.len() != dim {
        return Err(Error::DimensionMismatch { expected: dim as u32, found: v.len() as u32 });
    }
    if v.iter().any(|x| !x.is_finite()) {
        return Err(Error::NonFiniteVector);
    }
    Ok(())
}

/// Producto escalar `f32` con ocho acumuladores. Los ocho no son por gusto:
/// una suma `f32` en un solo acumulador no la vectoriza el compilador (el
/// orden de las sumas es parte del resultado), y ocho cadenas independientes
/// sí. El orden queda fijado por este código, así que el resultado es
/// determinista entre plataformas.
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let (ac, ar) = a.as_chunks::<8>();
    let (bc, br) = b.as_chunks::<8>();
    let mut acc = [0.0f32; 8];
    for (x, y) in ac.iter().zip(bc) {
        for l in 0..8 {
            acc[l] += x[l] * y[l];
        }
    }
    let mut s = ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    for (x, y) in ar.iter().zip(br) {
        s += x * y;
    }
    s
}

/// Producto escalar `f32` para ordenar, no para guardar: cuatro registros de
/// ocho carriles (`f32x8`), así que las sumas no esperan unas a otras. Da
/// otro redondeo que [`dot`] (otro orden de sumas), y por eso solo se usa
/// donde el valor no se guarda ni se devuelve: elegir las listas IVF de una
/// consulta y la corrección `⟨c, q⟩` de la estimación RaBitQ.
pub fn dot_fast(a: &[f32], b: &[f32]) -> f32 {
    use wide::f32x8;
    let n = a.len().min(b.len());
    let (ac, ar) = a[..n].as_chunks::<32>();
    let (bc, br) = b[..n].as_chunks::<32>();
    let mut acc = [f32x8::ZERO; 4];
    for (x, y) in ac.iter().zip(bc) {
        let x: [f32x8; 4] = wide::bytemuck::cast(*x);
        let y: [f32x8; 4] = wide::bytemuck::cast(*y);
        for i in 0..4 {
            acc[i] += x[i] * y[i];
        }
    }
    let mut s = ((acc[0] + acc[1]) + (acc[2] + acc[3])).reduce_add();
    for (x, y) in ar.iter().zip(br) {
        s += x * y;
    }
    s
}

/// Norma euclídea al cuadrado, acumulada en `f64`: se usa para factores que
/// se guardan, donde la precisión importa más que la velocidad.
pub(crate) fn norm_sq_f64(v: &[f32]) -> f64 {
    v.iter().map(|&x| f64::from(x) * f64::from(x)).sum()
}

/// Normaliza `v` a norma 1 en el sitio, para la métrica [`Metric::Cosine`].
/// Devuelve `false` y deja `v` intacto si su norma es cero: el coseno con el
/// vector nulo no está definido y quien llama decide qué hacer.
pub fn normalize(v: &mut [f32]) -> bool {
    let n = fmath::sqrt_f64(norm_sq_f64(v));
    if !n.is_finite() || n <= 0.0 {
        return false;
    }
    let inv = 1.0 / n;
    for x in v.iter_mut() {
        *x = (f64::from(*x) * inv) as f32;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn padding_is_to_the_next_word() {
        assert_eq!(padded_dim(1), 64);
        assert_eq!(padded_dim(64), 64);
        assert_eq!(padded_dim(65), 128);
        for d in [384, 768, 1024, 1536, 3072] {
            assert_eq!(padded_dim(d), d, "las dimensiones habituales no se rellenan");
        }
    }

    #[test]
    fn dot_matches_the_naive_sum_closely() {
        let a: Vec<f32> = (0..1000).map(|i| ((i * 37 % 101) as f32 - 50.0) / 13.0).collect();
        let b: Vec<f32> = (0..1000).map(|i| ((i * 53 % 97) as f32 - 48.0) / 7.0).collect();
        let naive: f64 = a.iter().zip(&b).map(|(x, y)| f64::from(*x) * f64::from(*y)).sum();
        let fast = f64::from(dot(&a, &b));
        assert!((naive - fast).abs() < 1e-3 * naive.abs().max(1.0), "{naive} vs {fast}");
    }

    #[test]
    fn dot_fast_is_close_to_dot_at_every_length() {
        for n in [0usize, 1, 7, 31, 32, 33, 384, 1000] {
            let a: Vec<f32> = (0..n).map(|i| ((i * 37 % 101) as f32 - 50.0) / 17.0).collect();
            let b: Vec<f32> = (0..n).map(|i| ((i * 53 % 89) as f32 - 44.0) / 13.0).collect();
            let (slow, fast) = (dot(&a, &b), dot_fast(&a, &b));
            assert!((slow - fast).abs() <= 1e-4 * (1.0 + slow.abs()), "n={n}: {slow} vs {fast}");
        }
    }

    #[test]
    fn dot_handles_lengths_that_are_not_multiples_of_eight() {
        for n in 0..20 {
            let a = vec![1.0f32; n];
            assert_eq!(dot(&a, &a), n as f32);
        }
    }

    #[test]
    fn normalize_gives_unit_norm_and_refuses_the_zero_vector() {
        let mut v = vec![3.0f32, 4.0];
        assert!(normalize(&mut v));
        assert!((v[0] - 0.6).abs() < 1e-7 && (v[1] - 0.8).abs() < 1e-7);
        let mut z = vec![0.0f32; 5];
        assert!(!normalize(&mut z));
        assert_eq!(z, vec![0.0f32; 5]);
    }

    #[test]
    fn vector_checks() {
        assert_eq!(check_dim(0), Err(Error::InvalidDimension { dim: 0 }));
        assert!(check_dim(MAX_DIM).is_ok());
        assert_eq!(
            check_vector(&[1.0, 2.0], 3),
            Err(Error::DimensionMismatch { expected: 3, found: 2 })
        );
        assert_eq!(check_vector(&[1.0, f32::NAN], 2), Err(Error::NonFiniteVector));
        assert_eq!(check_vector(&[f32::INFINITY], 1), Err(Error::NonFiniteVector));
    }
}
