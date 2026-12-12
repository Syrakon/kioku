//! paskiz: reducir el tamaño en disco de cada vector de embedding sin bajar
//! el recall de la búsqueda de [`RECALL_MIN`].
//!
//! Lo que se mide son los bytes que ocupa cada vector en un fichero real
//! ([`disco`]), con cabecera y modelo incluidos. Los [`TRAMOS`] son los
//! múltiplos de reducción frente a float32 por los que hay que ir pasando:
//! x2, x4, x6 y x8 de camino; x10 es el objetivo mínimo y x16 el máximo.
//!
//! Sin pérdida no se pasa de ~x1,30: en arxiv 768D la mantisa de float32 es
//! ruido casi puro. La pérdida se permite en el fichero de búsqueda y se vigila
//! con el recall@10 sobre lo leído, contra el top-10 exacto en float32. Para no
//! perder la precisión, [`capas`] guarda el resto en un fichero aparte.
#![forbid(unsafe_code)]

pub mod bf16;
pub mod bits;
pub mod capas;
pub mod disco;
pub mod eig;
pub mod escalar;
pub mod medida;
pub mod pca;
pub mod rango;
pub mod sha256;
pub mod sinperdida;

use core::fmt;
use std::io;

/// Recall@10 mínimo para que un tamaño cuente.
pub const RECALL_MIN: f64 = 0.93;

/// Un tramo de reducción del tamaño en disco, como múltiplo de float32.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tramo { pub nombre: &'static str, pub ratio: f64, pub papel: &'static str }

impl Tramo {
    /// Bytes por vector que hay que alcanzar a `dim`.
    pub fn bytes(&self, dim: usize) -> f64 { (4 * dim) as f64 / self.ratio }
}

pub const TRAMOS: [Tramo; 6] = [
    Tramo { nombre: "x2", ratio: 2.0, papel: "tramo" },
    Tramo { nombre: "x4", ratio: 4.0, papel: "tramo" },
    Tramo { nombre: "x6", ratio: 6.0, papel: "tramo" },
    Tramo { nombre: "x8", ratio: 8.0, papel: "tramo" },
    Tramo { nombre: "x10", ratio: 10.0, papel: "objetivo mínimo" },
    Tramo { nombre: "x16", ratio: 16.0, papel: "objetivo máximo" },
];

/// Tramos superados con `bytes` por vector a `dim` y un recall dado.
pub fn superados(dim: usize, bytes: f64, recall: f64) -> impl Iterator<Item = &'static Tramo> {
    TRAMOS.iter().filter(move |t| bytes <= t.bytes(dim) && recall >= RECALL_MIN)
}

#[derive(Debug)]
pub enum Error {
    /// `dim` es cero o los datos no son múltiplo de `dim`.
    Dim { dim: usize, len: usize },
    /// Sin vectores para entrenar.
    Vacio,
    /// Bits por dimensión fuera de 1..=8.
    Bits(u8),
    /// Un búfer no tiene el tamaño esperado.
    Longitud { esperada: usize, real: usize },
    /// El fichero o el modelo no tienen el formato de paskiz.
    Formato(&'static str),
    /// Un hilo de la medida terminó con pánico.
    Hilo,
    /// La descomposición propia no convergió.
    Convergencia,
    /// Lo reconstruido para este vector no coincide con su hash.
    Integridad(usize),
    /// El vector no está en los restos y el codificador actual no es el que
    /// lo generó, así que regenerarlo no daría los mismos bits.
    Huella(usize),
    /// El vector no tiene su resto guardado.
    SinResto(usize),
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Dim { dim, len } => write!(f, "{len} floats no son múltiplo de dim = {dim}"),
            Error::Vacio => write!(f, "no hay vectores para entrenar"),
            Error::Bits(b) => write!(f, "{b} bits por dimensión; se admiten de 1 a 8"),
            Error::Longitud { esperada, real } => write!(f, "búfer de {real}, se esperaba {esperada}"),
            Error::Formato(m) => write!(f, "formato: {m}"),
            Error::Hilo => write!(f, "un hilo de la medida terminó con pánico"),
            Error::Convergencia => write!(f, "la descomposición propia no convergió"),
            Error::Integridad(i) => write!(f, "el vector {i} no coincide con su hash: hay datos alterados"),
            Error::Huella(i) => write!(f, "el vector {i} solo se recupera regenerándolo, y el codificador actual no es el que lo generó"),
            Error::SinResto(i) => write!(f, "el vector {i} no tiene resto guardado"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let Error::Io(e) = self { Some(e) } else { None }
    }
}

impl From<io::Error> for Error { fn from(e: io::Error) -> Self { Error::Io(e) } }

/// Hilos para entrenar, codificar y medir: `PASKIZ_HILOS` si está y es un
/// número mayor que cero; si no, la mitad de los núcleos, para no dejar la
/// máquina sin CPU.
pub fn hilos() -> usize {
    std::env::var("PASKIZ_HILOS").ok().and_then(|v| v.parse().ok()).filter(|&h| h > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()).div_ceil(2))
}

/// Comprueba que `datos` son vectores de `dim` y devuelve cuántos hay.
pub fn filas(datos: &[f32], dim: usize) -> Result<usize, Error> {
    if dim == 0 || !datos.len().is_multiple_of(dim) { return Err(Error::Dim { dim, len: datos.len() }); }
    Ok(datos.len() / dim)
}

pub(crate) fn longitud(esperada: usize, real: usize) -> Result<(), Error> {
    if esperada == real { Ok(()) } else { Err(Error::Longitud { esperada, real }) }
}

/// Un códec de vectores. La representación en disco de cada vector puede
/// tener longitud variable; el modelo (tablas entrenadas) va una sola vez en
/// la cabecera del fichero.
pub trait Codec: Send + Sync {
    fn nombre(&self) -> String;
    /// Identificador del códec en el fichero ([`disco::Tipo`]).
    fn tipo(&self) -> disco::Tipo;
    fn dim(&self) -> usize;
    /// Bytes de cada vector si todos ocupan lo mismo. Permite leer y escribir
    /// en paralelo y, en disco, acceso aleatorio sin índice.
    fn longitud_fija(&self) -> Option<usize> { None }
    /// Si lo que se lee de vuelta es idéntico, bit a bit, a lo que se escribió.
    /// La medida lo comprueba.
    fn sin_perdida(&self) -> bool { false }
    /// El modelo serializado, que [`disco::abre`] vuelve a cargar.
    fn modelo(&self) -> Vec<u8>;
    /// Añade a `out` la representación en disco de `v`.
    fn codifica(&self, v: &[f32], out: &mut Vec<u8>) -> Result<(), Error>;
    /// Reconstruye en `out` el vector que empieza en `bytes` y devuelve
    /// cuántos bytes ocupaba.
    fn decodifica(&self, bytes: &[u8], out: &mut [f32]) -> Result<usize, Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn un_tramo_exige_bytes_y_recall() {
        // 768D: x8 son 384 B y x10 son 307,2 B.
        let n: Vec<_> = superados(768, 384.0, 0.95).map(|t| t.nombre).collect();
        assert_eq!(n, ["x2", "x4", "x6", "x8"]);
        assert_eq!(superados(768, 100.0, 0.92).count(), 0);
        assert_eq!(TRAMOS[4].bytes(768), 307.2);
    }
}
