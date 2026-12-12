//! L2: rotación PCA y reparto de bits por varianza.
//!
//! Cada vector se centra y se proyecta sobre las componentes principales de
//! los datos de entrenamiento. La rotación es ortogonal: no cambia distancias
//! ni productos escalares, solo concentra la energía en las primeras
//! componentes. Luego los bits del presupuesto se reparten de forma voraz
//! entre componentes: el siguiente bit va a la que más error cuadrático quita.
//! Cada componente se cuantiza con Lloyd-Max a los bits que le tocan, de 0 a
//! 8. Las de 0 bits no se guardan y se reconstruyen como cero.
//!
//! El presupuesto es en bits por vector, así que el tamaño se ajusta bit a bit
//! y no solo a múltiplos de `dim`.

use std::thread;

use crate::disco::Tipo;
use crate::escalar::{lloyd, medios};
use crate::medida::punto;
use crate::{Codec, Error, bits, eig, filas, longitud};

/// Error cuadrático relativo de Lloyd-Max sobre una gaussiana, por bits.
/// Solo decide el reparto; el cuantizador real se entrena con los datos.
const DISTORSION: [f64; 9] = [1.0, 0.3634, 0.1175, 0.03454, 0.009497, 0.002499, 0.000642, 0.000163, 0.0000411];

pub struct Pca {
    dim: usize,
    presupuesto: usize,
    media: Vec<f32>,
    /// Bits de cada componente, en orden de varianza decreciente.
    bits: Vec<u8>,
    /// Filas de la rotación de las componentes con bits, en ese orden.
    /// Redondeadas al entrenar a enteros de 16 bits ([`a_i16`]), que es como
    /// van en el modelo.
    rot: Vec<f32>,
    /// Niveles y umbrales de cada componente con bits, seguidos.
    niveles: Vec<Vec<f32>>,
    umbrales: Vec<Vec<f32>>,
}

/// Un elemento de la rotación, que está en [-1, 1], en coma fija. A igual
/// tamaño que bf16 el error es mucho menor: casi todos rondan 1/√dim.
#[inline]
fn a_i16(x: f32) -> i16 { (x * i16::MAX as f32).round() as i16 }

#[inline]
fn de_i16(x: i16) -> f32 { x as f32 / i16::MAX as f32 }

/// Reparte `presupuesto` bits entre componentes de varianza `var`, de mayor a
/// menor, con un máximo de 8 por componente.
pub fn reparte(var: &[f64], presupuesto: usize) -> Vec<u8> {
    let mut b = vec![0u8; var.len()];
    for _ in 0..presupuesto.min(8 * var.len()) {
        let mejor = (0..var.len()).filter(|&i| b[i] < 8).max_by(|&x, &y| {
            let g = |i: usize| var[i].max(0.0) * (DISTORSION[b[i] as usize] - DISTORSION[b[i] as usize + 1]);
            g(x).total_cmp(&g(y))
        });
        match mejor { Some(i) => b[i] += 1, None => break }
    }
    b
}

impl Pca {
    /// Entrena con `datos`, vectores de `dim` en fila, para `presupuesto` bits
    /// por vector.
    pub fn entrena(datos: &[f32], dim: usize, presupuesto: usize, iter: usize) -> Result<Self, Error> {
        let n = filas(datos, dim)?;
        if n == 0 { return Err(Error::Vacio); }
        let mut media = vec![0f64; dim];
        for v in datos.chunks_exact(dim) { for (m, x) in media.iter_mut().zip(v) { *m += *x as f64; } }
        media.iter_mut().for_each(|m| *m /= n as f64);
        let media: Vec<f32> = media.iter().map(|&m| m as f32).collect();
        let centrados: Vec<f32> = datos.chunks_exact(dim).flat_map(|v| v.iter().zip(&media).map(|(x, m)| x - m)).collect();
        let cov = covarianza(&centrados, dim, n)?;
        let (var, vec) = eig::simetrica(&cov, dim)?;
        let bits = reparte(&var, presupuesto);
        let activas: Vec<usize> = (0..dim).filter(|&i| bits[i] > 0).collect();
        let rot: Vec<f32> = activas.iter().flat_map(|&i| vec[i * dim..(i + 1) * dim].iter().map(|&x| de_i16(a_i16(x as f32)))).collect();
        // Proyección de los datos de entrenamiento sobre cada componente activa.
        let mut col = vec![0f32; n];
        let (mut niveles, mut umbrales) = (Vec::new(), Vec::new());
        for (k, &i) in activas.iter().enumerate() {
            let fila = &rot[k * dim..(k + 1) * dim];
            for (c, v) in col.iter_mut().zip(centrados.chunks_exact(dim)) { *c = punto(fila, v); }
            let c = lloyd(&mut col, 1 << bits[i], iter);
            umbrales.push(medios(&c));
            niveles.push(c);
        }
        Ok(Self { dim, presupuesto, media, bits, rot, niveles, umbrales })
    }

    pub fn desde_modelo(dim: usize, m: &[u8]) -> Result<Self, Error> {
        let mut r = Lector { b: m, pos: 0 };
        let presupuesto = r.u32()? as usize;
        let media = r.f32s(dim)?;
        let bits = r.bytes(dim)?.to_vec();
        if bits.iter().any(|&b| b > 8) { return Err(Error::Formato("más de 8 bits en una componente")); }
        let activas = bits.iter().filter(|&&b| b > 0).count();
        let rot = r.bytes(2 * activas * dim)?.as_chunks::<2>().0.iter().map(|c| de_i16(i16::from_le_bytes(*c))).collect();
        let niveles: Vec<Vec<f32>> = bits.iter().filter(|&&b| b > 0).map(|&b| r.f32s(1 << b)).collect::<Result<_, _>>()?;
        if r.pos != m.len() { return Err(Error::Formato("bytes de más en el modelo PCA")); }
        let umbrales = niveles.iter().map(|c| medios(c)).collect();
        Ok(Self { dim, presupuesto, media, bits, rot, niveles, umbrales })
    }

    /// Bits que recibe cada componente, en orden de varianza.
    pub fn bits(&self) -> &[u8] { &self.bits }
}

struct Lector<'a> { b: &'a [u8], pos: usize }

impl<'a> Lector<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let s = self.b.get(self.pos..self.pos + n).ok_or(Error::Formato("modelo PCA truncado"))?;
        self.pos += n;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32, Error> {
        let s = self.bytes(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn f32s(&mut self, n: usize) -> Result<Vec<f32>, Error> {
        Ok(self.bytes(4 * n)?.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect())
    }
}

/// Covarianza en f64 de `n` filas centradas, repartida entre hilos por filas
/// de la matriz.
pub(crate) fn covarianza(x: &[f32], dim: usize, n: usize) -> Result<Vec<f64>, Error> {
    // Traspuesta: cada dimensión, una fila contigua de `n` valores.
    let mut t = vec![0f32; dim * n];
    for (r, v) in x.chunks_exact(dim).enumerate() { for (d, &e) in v.iter().enumerate() { t[d * n + r] = e; } }
    let hilos = crate::hilos().min(dim);
    let mut cov = vec![0f64; dim * dim];
    thread::scope(|s| {
        let t = &t;
        let hs: Vec<_> = (0..hilos).map(|h| s.spawn(move || {
            (h..dim).step_by(hilos).map(|i| {
                let fi = &t[i * n..(i + 1) * n];
                (i, (0..=i).map(|j| punto(fi, &t[j * n..(j + 1) * n]) as f64 / n as f64).collect::<Vec<_>>())
            }).collect::<Vec<_>>()
        })).collect();
        for h in hs {
            for (i, fila) in h.join().map_err(|_| Error::Hilo)? {
                for (j, c) in fila.into_iter().enumerate() { cov[i * dim + j] = c; cov[j * dim + i] = c; }
            }
        }
        Ok(cov)
    })
}

impl Codec for Pca {
    fn nombre(&self) -> String { format!("pca-{:.2}b", self.presupuesto as f64 / self.dim as f64) }
    fn tipo(&self) -> Tipo { Tipo::Pca }
    fn dim(&self) -> usize { self.dim }
    fn longitud_fija(&self) -> Option<usize> { Some(self.presupuesto.div_ceil(8)) }

    fn modelo(&self) -> Vec<u8> {
        let mut m = (self.presupuesto as u32).to_le_bytes().to_vec();
        m.extend(self.media.iter().flat_map(|x| x.to_le_bytes()));
        m.extend_from_slice(&self.bits);
        m.extend(self.rot.iter().flat_map(|x| a_i16(*x).to_le_bytes()));
        for c in &self.niveles { m.extend(c.iter().flat_map(|x| x.to_le_bytes())); }
        m
    }

    fn codifica(&self, v: &[f32], out: &mut Vec<u8>) -> Result<(), Error> {
        longitud(self.dim, v.len())?;
        let c: Vec<f32> = v.iter().zip(&self.media).map(|(x, m)| x - m).collect();
        let ini = out.len();
        out.resize(ini + self.presupuesto.div_ceil(8), 0);
        let out = &mut out[ini..];
        let mut pos = 0;
        for (k, &b) in self.bits.iter().filter(|&&b| b > 0).enumerate() {
            let y = punto(&self.rot[k * self.dim..(k + 1) * self.dim], &c);
            let q = self.umbrales[k].partition_point(|&t| t < y);
            bits::escribe_en(out, pos, b, q as u8);
            pos += b as usize;
        }
        Ok(())
    }

    fn decodifica(&self, bytes: &[u8], out: &mut [f32]) -> Result<usize, Error> {
        longitud(self.dim, out.len())?;
        let n = self.presupuesto.div_ceil(8);
        let code = bytes.get(..n).ok_or(Error::Longitud { esperada: n, real: bytes.len() })?;
        out.copy_from_slice(&self.media);
        let mut pos = 0;
        for (k, &b) in self.bits.iter().filter(|&&b| b > 0).enumerate() {
            let y = self.niveles[k][bits::lee_en(code, pos, b) as usize];
            pos += b as usize;
            for (o, r) in out.iter_mut().zip(&self.rot[k * self.dim..(k + 1) * self.dim]) { *o += y * r; }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn datos(n: usize, dim: usize) -> Vec<f32> {
        // Varianza decreciente por dimensión y algo de correlación.
        (0..n).flat_map(|i| (0..dim).map(move |d| {
            let a = ((i * 31 + d * 17) as f32 * 0.7).sin();
            let b = ((i * 13) as f32 * 0.3).cos();
            a / (1.0 + d as f32) + 0.5 * b
        })).collect()
    }

    #[test]
    fn el_reparto_da_mas_bits_a_mas_varianza_y_gasta_el_presupuesto() {
        let b = reparte(&[16.0, 4.0, 1.0, 0.01], 9);
        assert_eq!(b.iter().map(|&x| x as usize).sum::<usize>(), 9);
        assert!(b.windows(2).all(|w| w[0] >= w[1]), "{b:?}");
        assert_eq!(reparte(&[1.0; 2], 100), [8, 8]);
    }

    #[test]
    fn mas_presupuesto_menos_error_y_el_modelo_vuelve_igual() {
        let (n, dim) = (800, 12);
        let x = datos(n, dim);
        let err = |p| {
            let c = Pca::entrena(&x, dim, p, 15).unwrap();
            let d = Pca::desde_modelo(dim, &c.modelo()).unwrap();
            let (mut code, mut r, mut r2) = (Vec::new(), vec![0f32; dim], vec![0f32; dim]);
            let mut e = 0.0;
            for v in x.chunks_exact(dim) {
                code.clear();
                c.codifica(v, &mut code).unwrap();
                assert_eq!(code.len(), p.div_ceil(8));
                c.decodifica(&code, &mut r).unwrap();
                d.decodifica(&code, &mut r2).unwrap();
                assert_eq!(r, r2);
                e += v.iter().zip(&r).map(|(a, b)| (a - b) * (a - b)).sum::<f32>();
            }
            e
        };
        let e: Vec<f32> = [12, 24, 36, 60].into_iter().map(err).collect();
        assert!(e.windows(2).all(|w| w[1] < w[0]), "{e:?}");
    }
}
