//! Cuantización escalar por dimensión con niveles de Lloyd-Max: para cada
//! dimensión, `2^bits` niveles que minimizan el error cuadrático sobre los
//! datos de entrenamiento (k-means en 1D). Línea base L1.

use crate::disco::Tipo;
use crate::{Codec, Error, bits, filas, longitud};

pub struct Escalar {
    dim: usize,
    bits: u8,
    /// `dim` filas de `2^bits` niveles, crecientes.
    niveles: Vec<f32>,
    /// `dim` filas de `2^bits - 1` umbrales: puntos medios entre niveles.
    umbrales: Vec<f32>,
}

impl Escalar {
    /// Entrena con `datos`, vectores de `dim` en fila, `iter` pasadas de Lloyd.
    pub fn entrena(datos: &[f32], dim: usize, bits: u8, iter: usize) -> Result<Self, Error> {
        if !(1..=8).contains(&bits) { return Err(Error::Bits(bits)); }
        let n = filas(datos, dim)?;
        if n == 0 { return Err(Error::Vacio); }
        let l = 1usize << bits;
        let mut niveles = Vec::with_capacity(dim * l);
        let mut umbrales = Vec::with_capacity(dim * (l - 1));
        let mut col = vec![0f32; n];
        for d in 0..dim {
            for (i, c) in col.iter_mut().enumerate() { *c = datos[i * dim + d]; }
            let c = lloyd(&mut col, l, iter);
            umbrales.extend(medios(&c));
            niveles.extend(c);
        }
        Ok(Self { dim, bits, niveles, umbrales })
    }

    /// Carga el modelo que escribió [`Codec::modelo`]: bits y niveles.
    pub fn desde_modelo(dim: usize, m: &[u8]) -> Result<Self, Error> {
        let (&bits, resto) = m.split_first().ok_or(Error::Formato("modelo escalar vacío"))?;
        if !(1..=8).contains(&bits) { return Err(Error::Bits(bits)); }
        let l = 1usize << bits;
        longitud(dim * l * 4, resto.len())?;
        let niveles: Vec<f32> = resto.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
        let umbrales = niveles.chunks_exact(l).flat_map(medios).collect();
        Ok(Self { dim, bits, niveles, umbrales })
    }

    /// Bytes de cada vector en disco.
    pub fn bytes(&self) -> usize { bits::bytes(self.dim, self.bits) }
}

pub(crate) fn medios(c: &[f32]) -> Vec<f32> { c.windows(2).map(|w| 0.5 * (w[0] + w[1])).collect() }

/// `l` niveles crecientes de Lloyd-Max para los valores de `col`, que se
/// ordenan aquí. `col` no puede venir vacío.
pub(crate) fn lloyd(col: &mut [f32], l: usize, iter: usize) -> Vec<f32> {
    let n = col.len();
    col.sort_unstable_by(f32::total_cmp);
    // Arranque en los cuantiles centrales de cada tramo.
    let mut c: Vec<f32> = (0..l).map(|j| col[((2 * j + 1) * n / (2 * l)).min(n - 1)]).collect();
    let (mut suma, mut cuenta) = (vec![0f64; l], vec![0usize; l]);
    let mut u = medios(&c);
    for _ in 0..iter {
        suma.fill(0.0);
        cuenta.fill(0);
        let mut j = 0;
        for &x in col.iter() {
            while j < l - 1 && x > u[j] { j += 1; }
            suma[j] += x as f64;
            cuenta[j] += 1;
        }
        for k in 0..l { if cuenta[k] > 0 { c[k] = (suma[k] / cuenta[k] as f64) as f32; } }
        u = medios(&c);
    }
    c
}

impl Codec for Escalar {
    fn nombre(&self) -> String { format!("lloyd-{}b", self.bits) }
    fn tipo(&self) -> Tipo { Tipo::Escalar }
    fn dim(&self) -> usize { self.dim }
    fn longitud_fija(&self) -> Option<usize> { Some(self.bytes()) }

    fn modelo(&self) -> Vec<u8> {
        let mut m = vec![self.bits];
        m.extend(self.niveles.iter().flat_map(|x| x.to_le_bytes()));
        m
    }

    fn codifica(&self, v: &[f32], out: &mut Vec<u8>) -> Result<(), Error> {
        longitud(self.dim, v.len())?;
        let ini = out.len();
        out.resize(ini + self.bytes(), 0);
        let out = &mut out[ini..];
        let m = (1usize << self.bits) - 1;
        for (d, &x) in v.iter().enumerate() {
            let k = self.umbrales[d * m..(d + 1) * m].partition_point(|&t| t < x);
            bits::escribe(out, self.bits, d, k as u8);
        }
        Ok(())
    }

    fn decodifica(&self, bytes: &[u8], out: &mut [f32]) -> Result<usize, Error> {
        longitud(self.dim, out.len())?;
        let n = self.bytes();
        let code = bytes.get(..n).ok_or(Error::Longitud { esperada: n, real: bytes.len() })?;
        let l = 1usize << self.bits;
        for (d, o) in out.iter_mut().enumerate() {
            *o = self.niveles[d * l + bits::lee(code, self.bits, d) as usize];
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn con_tantos_niveles_como_valores_reconstruye_exacto() {
        // Dos dimensiones; la primera toma 4 valores, la segunda 2.
        let datos: Vec<f32> = (0..400).flat_map(|i| [(i % 4) as f32, -((i % 2) as f32)]).collect();
        let c = Escalar::entrena(&datos, 2, 2, 20).unwrap();
        let (mut code, mut back) = (Vec::new(), [0f32; 2]);
        for v in [[0.0, 0.0], [3.0, -1.0], [2.0, -1.0], [1.0, 0.0]] {
            code.clear();
            c.codifica(&v, &mut code).unwrap();
            c.decodifica(&code, &mut back).unwrap();
            assert_eq!(back, v);
        }
    }

    #[test]
    fn mas_bits_menos_error() {
        let datos: Vec<f32> = (0..4000).map(|i| ((i as f32) * 0.618).sin()).collect();
        let err = |b| {
            let c = Escalar::entrena(&datos, 8, b, 15).unwrap();
            let (mut code, mut back) = (Vec::new(), [0f32; 8]);
            datos.as_chunks::<8>().0.iter().map(|v| {
                code.clear();
                c.codifica(v, &mut code).unwrap();
                c.decodifica(&code, &mut back).unwrap();
                v.iter().zip(back).map(|(a, b)| (a - b) * (a - b)).sum::<f32>()
            }).sum::<f32>()
        };
        let e: Vec<f32> = (1..=6).map(err).collect();
        assert!(e.windows(2).all(|w| w[1] < w[0]), "{e:?}");
    }

    #[test]
    fn rechaza_bits_fuera_de_rango() {
        assert!(matches!(Escalar::entrena(&[0.0; 4], 2, 9, 1), Err(Error::Bits(9))));
        assert!(matches!(Escalar::entrena(&[], 2, 4, 1), Err(Error::Vacio)));
    }

    #[test]
    fn el_modelo_vuelve_igual() {
        let datos: Vec<f32> = (0..600).map(|i| ((i as f32) * 0.21).sin()).collect();
        let c = Escalar::entrena(&datos, 6, 4, 10).unwrap();
        let d = Escalar::desde_modelo(6, &c.modelo()).unwrap();
        assert_eq!((d.bits, &d.niveles, &d.umbrales), (c.bits, &c.niveles, &c.umbrales));
    }
}
