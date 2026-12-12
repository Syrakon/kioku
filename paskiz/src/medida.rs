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

/// Los `k` mejores de una consulta, de mayor a menor producto escalar.
#[derive(Clone)]
struct Mejores { k: usize, top: Vec<(f32, u32)> }

impl Mejores {
    fn mira(&mut self, q: &[f32], bloque: &[f32], dim: usize, inicio: usize) {
        for (i, v) in bloque.chunks_exact(dim).enumerate() {
            let s = punto(q, v);
            if self.top.len() < self.k || self.top.last().is_some_and(|e| s > e.0) {
                let p = self.top.partition_point(|e| e.0 >= s);
                self.top.insert(p, (s, (inicio + i) as u32));
                self.top.truncate(self.k);
            }
        }
    }
}

/// Vectores de la base que se comparan con todas las consultas de un hilo
/// antes de pasar a los siguientes: 256 a 1024D son 1 MB, que cabe en la
/// caché L2, y así la base se lee de memoria una vez por hilo y no una vez
/// por consulta.
const TESELA: usize = 256;

/// Top-k exacto por producto escalar sobre una base que llega por bloques,
/// para bases que no caben en memoria. Los ids son la posición global.
pub struct TopK<'a> { consultas: &'a [f32], dim: usize, mejores: Vec<Mejores>, vistos: usize }

impl<'a> TopK<'a> {
    pub fn new(consultas: &'a [f32], dim: usize, k: usize) -> Result<Self, Error> {
        let nq = filas(consultas, dim)?;
        Ok(TopK { consultas, dim, mejores: vec![Mejores { k, top: Vec::with_capacity(k + 1) }; nq], vistos: 0 })
    }

    /// Añade el bloque siguiente de la base, que va detrás de los ya vistos.
    /// Reparte las consultas entre todos los hilos.
    pub fn acumula(&mut self, bloque: &[f32]) -> Result<(), Error> {
        let (dim, inicio) = (self.dim, self.vistos);
        let n = filas(bloque, dim)?;
        if inicio + n > u32::MAX as usize { return Err(Error::Formato("más de u32::MAX vectores")); }
        let nq = self.mejores.len();
        let hilos = crate::hilos().clamp(1, nq.max(1));
        let trozo = nq.div_ceil(hilos).max(1);
        thread::scope(|s| {
            let hs: Vec<_> = self.mejores.chunks_mut(trozo).zip(self.consultas.chunks(trozo * dim)).map(|(ms, qs)| s.spawn(move || {
                for (t, tesela) in bloque.chunks(TESELA * dim).enumerate() {
                    for (m, q) in ms.iter_mut().zip(qs.chunks_exact(dim)) { m.mira(q, tesela, dim, inicio + t * TESELA); }
                }
            })).collect();
            hs.into_iter().try_for_each(|h| h.join().map_err(|_| Error::Hilo))
        })?;
        self.vistos += n;
        Ok(())
    }

    pub fn fin(self) -> Vec<Vec<u32>> { self.mejores.into_iter().map(|m| m.top.into_iter().map(|e| e.1).collect()).collect() }
}

/// Los `k` vectores de `base` con mayor producto escalar con cada consulta,
/// de mayor a menor. Reparte las consultas entre todos los hilos.
pub fn top_k(base: &[f32], consultas: &[f32], dim: usize, k: usize) -> Result<Vec<Vec<u32>>, Error> {
    filas(base, dim)?;
    let mut t = TopK::new(consultas, dim, k)?;
    t.acumula(base)?;
    Ok(t.fin())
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
    fn por_bloques_da_lo_mismo_que_de_una_vez() {
        let dim = 4;
        let base: Vec<f32> = (0..dim * 1000).map(|i| ((i as f32) * 0.71).sin()).collect();
        let q: Vec<f32> = (0..dim * 7).map(|i| ((i as f32) * 1.3).cos()).collect();
        let mut t = TopK::new(&q, dim, 5).unwrap();
        for b in base.chunks(dim * 333) { t.acumula(b).unwrap(); }
        let mut ref_ = Vec::new();
        for q in q.chunks_exact(dim) {
            let mut v: Vec<(f32, u32)> = base.chunks_exact(dim).enumerate().map(|(i, b)| (punto(q, b), i as u32)).collect();
            v.sort_by(|a, b| b.0.total_cmp(&a.0));
            ref_.push(v.iter().take(5).map(|e| e.1).collect::<Vec<_>>());
        }
        assert_eq!(t.fin(), ref_);
    }

    #[test]
    fn recall_cuenta_coincidencias_sin_orden() {
        let v = vec![vec![1, 2, 3, 4]];
        assert_eq!(recall(&v, &[vec![4, 3, 9, 8]], 4), 0.5);
    }
}
