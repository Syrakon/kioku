//! Medida: tamaño del fichero en disco y recall por fuerza bruta sobre lo que
//! se lee de él, sin índice delante, para aislar la representación.

use std::path::Path;
use std::thread;
use std::time::Instant;

use crate::{Codec, Error, disco, filas};

#[inline]
pub fn punto(a: &[f32], b: &[f32]) -> f32 {
    let mut s = [0f32; 8];
    let ((ca, ra), (cb, rb)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    for (x, y) in ca.iter().zip(cb) { for i in 0..8 { s[i] += x[i] * y[i]; } }
    s.iter().sum::<f32>() + ra.iter().zip(rb).map(|(x, y)| x * y).sum::<f32>()
}

/// Lleva cada vector a norma 1; los nulos se quedan como están.
pub fn normaliza(datos: &mut [f32], dim: usize) {
    for v in datos.chunks_exact_mut(dim) {
        let n = punto(v, v).sqrt();
        if n > 0.0 { v.iter_mut().for_each(|x| *x /= n); }
    }
}

fn mejores(base: &[f32], q: &[f32], dim: usize, k: usize) -> Vec<u32> {
    let mut top: Vec<(f32, u32)> = Vec::with_capacity(k + 1);
    for (i, v) in base.chunks_exact(dim).enumerate() {
        let s = punto(q, v);
        if top.len() < k || top.last().is_some_and(|e| s > e.0) {
            let p = top.partition_point(|e| e.0 >= s);
            top.insert(p, (s, i as u32));
            top.truncate(k);
        }
    }
    top.into_iter().map(|e| e.1).collect()
}

/// Los `k` vectores de `base` con mayor producto escalar con cada consulta,
/// de mayor a menor. Reparte las consultas entre todos los hilos.
pub fn top_k(base: &[f32], consultas: &[f32], dim: usize, k: usize) -> Result<Vec<Vec<u32>>, Error> {
    filas(base, dim)?;
    let nq = filas(consultas, dim)?;
    let hilos = crate::hilos().clamp(1, nq.max(1));
    let trozo = nq.div_ceil(hilos).max(1) * dim;
    thread::scope(|s| {
        let hs: Vec<_> = consultas.chunks(trozo)
            .map(|qs| s.spawn(move || qs.chunks_exact(dim).map(|q| mejores(base, q, dim, k)).collect::<Vec<_>>()))
            .collect();
        let mut out = Vec::with_capacity(nq);
        for h in hs { out.extend(h.join().map_err(|_| Error::Hilo)?); }
        Ok(out)
    })
}

/// Fracción de los `k` primeros de `verdad` que aparecen en los `k` primeros
/// de `hallado`, de media sobre las consultas.
pub fn recall(verdad: &[Vec<u32>], hallado: &[Vec<u32>], k: usize) -> f64 {
    let aciertos: usize = verdad.iter().zip(hallado)
        .map(|(v, h)| { let h = &h[..k.min(h.len())]; v.iter().take(k).filter(|x| h.contains(x)).count() })
        .sum();
    aciertos as f64 / (k * verdad.len().max(1)) as f64
}

#[derive(Clone, Debug)]
pub struct Resultado {
    pub nombre: String,
    pub dim: usize,
    pub n: usize,
    /// Tamaño del fichero, con cabecera y modelo.
    pub disco: u64,
    /// Parte del fichero que no crece con `n`: cabecera y modelo.
    pub fijo: u64,
    pub recall: f64,
    pub segundos: f64,
}

impl Resultado {
    /// Bytes de disco por vector, con la cabecera y el modelo repartidos.
    pub fn bytes(&self) -> f64 { self.disco as f64 / self.n as f64 }
    /// Reducción frente a float32 sin cabecera.
    pub fn ratio(&self) -> f64 { (4 * self.dim) as f64 / self.bytes() }
    /// GB del fichero con `n` vectores, si cada vector ocupa lo mismo que aquí.
    pub fn gb_con(&self, n: u64) -> f64 {
        let por_vector = (self.disco - self.fijo) as f64 / self.n as f64;
        (self.fijo as f64 + por_vector * n as f64) / 1e9
    }
}

/// Escribe `base` con `codec` en `ruta`, mide el fichero, lo vuelve a leer,
/// busca las consultas sobre lo leído y compara con `verdad`. `consultas`
/// tienen que venir normalizadas, como la base con la que se calculó
/// `verdad`. El fichero se queda en `ruta`.
pub fn evalua(codec: &dyn Codec, ruta: &Path, base: &[f32], consultas: &[f32], verdad: &[Vec<u32>], k: usize) -> Result<Resultado, Error> {
    let t = Instant::now();
    let dim = codec.dim();
    let n = filas(base, dim)?;
    let disco = disco::escribe(ruta, codec, base)?;
    let mut rec = disco::abre(ruta)?.reconstruye()?;
    if codec.sin_perdida() && !rec.iter().zip(base).all(|(a, b)| a.to_bits() == b.to_bits()) {
        return Err(Error::Formato("el códec se declara sin pérdida y lo leído no es idéntico"));
    }
    normaliza(&mut rec, dim);
    let hallado = top_k(&rec, consultas, dim, k)?;
    let fijo = (disco::CABECERA + codec.modelo().len()) as u64;
    Ok(Resultado { nombre: codec.nombre(), dim, n, disco, fijo, recall: recall(verdad, &hallado, k), segundos: t.elapsed().as_secs_f64() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_k_ordena_por_producto_escalar() {
        let base = [1.0, 0.0, 0.0, 1.0, 0.7, 0.7, -1.0, 0.0];
        let q = [1.0, 0.1, 0.0, 1.0];
        assert_eq!(top_k(&base, &q, 2, 2).unwrap(), vec![vec![0, 2], vec![1, 2]]);
    }

    #[test]
    fn recall_cuenta_coincidencias_sin_orden() {
        let v = vec![vec![1, 2, 3, 4]];
        assert_eq!(recall(&v, &[vec![4, 3, 9, 8]], 4), 0.5);
    }
}
