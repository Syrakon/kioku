//! Fichero de paskiz: lo que se mide es su tamaño.
//!
//! ```text
//! "PSKZ" | versión u8 | tipo u8 | dim u32 | n u64 | modelo: len u32 + bytes | vectores
//! ```
//!
//! Enteros en little endian. Los vectores van seguidos, cada uno con la
//! longitud que le dé su códec. Por ahora todos los códecs son de longitud
//! fija y el acceso aleatorio sale de multiplicar; uno de longitud variable
//! tendrá que añadir su índice de posiciones, y ese índice cuenta como disco.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::thread;

use crate::bf16::Bf16;
use crate::capas::Firmada;
use crate::escalar::Escalar;
use crate::pca::Pca;
use crate::sinperdida::SinPerdida;
use crate::{Codec, Error, filas};

pub const MAGIA: [u8; 4] = *b"PSKZ";
/// La 2 guarda en 16 bits la rotación del modelo PCA.
pub const VERSION: u8 = 2;
/// Bytes de cabecera, sin el modelo.
pub const CABECERA: usize = 4 + 1 + 1 + 4 + 8 + 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Tipo { Bf16 = 1, Escalar = 2, Pca = 3, SinPerdida = 4, Firmada = 5 }

impl Tipo {
    fn de(b: u8) -> Result<Self, Error> {
        match b { 1 => Ok(Tipo::Bf16), 2 => Ok(Tipo::Escalar), 3 => Ok(Tipo::Pca), 4 => Ok(Tipo::SinPerdida), 5 => Ok(Tipo::Firmada), _ => Err(Error::Formato("tipo de códec desconocido")) }
    }
}

/// Codifica `base` con `codec` y la escribe en `ruta`. Devuelve el tamaño del
/// fichero según el sistema de ficheros.
pub fn escribe(ruta: &Path, codec: &dyn Codec, base: &[f32]) -> Result<u64, Error> {
    let dim = codec.dim();
    let n = filas(base, dim)?;
    let modelo = codec.modelo();
    let mut f = BufWriter::new(File::create(ruta)?);
    f.write_all(&MAGIA)?;
    f.write_all(&[VERSION, codec.tipo() as u8])?;
    f.write_all(&(dim as u32).to_le_bytes())?;
    f.write_all(&(n as u64).to_le_bytes())?;
    f.write_all(&(modelo.len() as u32).to_le_bytes())?;
    f.write_all(&modelo)?;
    // Se codifica en trozos, uno por hilo, y se escribe en orden.
    let hilos = crate::hilos();
    let trozo = n.div_ceil(hilos).max(1) * dim;
    let trozos = thread::scope(|s| {
        let hs: Vec<_> = base.chunks(trozo).map(|t| s.spawn(move || {
            let mut buf = Vec::new();
            for v in t.chunks_exact(dim) { codec.codifica(v, &mut buf)?; }
            Ok::<_, Error>(buf)
        })).collect();
        hs.into_iter().map(|h| h.join().map_err(|_| Error::Hilo)?).collect::<Result<Vec<_>, _>>()
    })?;
    for t in &trozos { f.write_all(t)?; }
    f.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    Ok(fs::metadata(ruta)?.len())
}

/// Un fichero abierto: su códec y los bytes de los vectores.
pub struct Abierto { pub codec: Box<dyn Codec>, pub n: usize, pub vectores: Vec<u8> }

impl Abierto {
    /// Reconstruye todos los vectores, en fila.
    pub fn reconstruye(&self) -> Result<Vec<f32>, Error> {
        let dim = self.codec.dim();
        let mut out = vec![0f32; self.n * dim];
        if let Some(l) = self.codec.longitud_fija() {
            if l * self.n != self.vectores.len() { return Err(Error::Formato("el tamaño no cuadra con n")); }
            let hilos = crate::hilos();
            let filas = self.n.div_ceil(hilos).max(1);
            let codec = self.codec.as_ref();
            thread::scope(|s| {
                let hs: Vec<_> = out.chunks_mut(filas * dim).zip(self.vectores.chunks(filas * l)).map(|(o, b)| s.spawn(move || {
                    for (r, c) in o.chunks_exact_mut(dim).zip(b.chunks_exact(l)) { codec.decodifica(c, r)?; }
                    Ok::<_, Error>(())
                })).collect();
                hs.into_iter().try_for_each(|h| h.join().map_err(|_| Error::Hilo)?)
            })?;
            return Ok(out);
        }
        let mut pos = 0;
        for r in out.chunks_exact_mut(dim) {
            let resto = self.vectores.get(pos..).ok_or(Error::Formato("vectores truncados"))?;
            pos += self.codec.decodifica(resto, r)?;
        }
        if pos != self.vectores.len() { return Err(Error::Formato("bytes de más tras el último vector")); }
        Ok(out)
    }
}

fn u32_en(b: &[u8], i: usize) -> Result<u32, Error> {
    b.get(i..i + 4).and_then(|s| s.try_into().ok()).map(u32::from_le_bytes).ok_or(Error::Formato("cabecera truncada"))
}

/// Lee un fichero escrito por [`escribe`].
pub fn abre(ruta: &Path) -> Result<Abierto, Error> {
    let b = fs::read(ruta)?;
    if b.len() < CABECERA || b[..4] != MAGIA { return Err(Error::Formato("no es un fichero de paskiz")); }
    if b[4] != VERSION { return Err(Error::Formato("versión desconocida")); }
    let tipo = Tipo::de(b[5])?;
    let dim = u32_en(&b, 6)? as usize;
    if dim == 0 { return Err(Error::Formato("dim = 0")); }
    let n = b.get(10..18).and_then(|s| s.try_into().ok()).map(u64::from_le_bytes).ok_or(Error::Formato("cabecera truncada"))?;
    let n = usize::try_from(n).map_err(|_| Error::Formato("n no cabe en usize"))?;
    let lm = u32_en(&b, 18)? as usize;
    let modelo = b.get(CABECERA..CABECERA + lm).ok_or(Error::Formato("modelo truncado"))?;
    let codec: Box<dyn Codec> = match tipo {
        Tipo::Bf16 => Box::new(Bf16::new(dim)?),
        Tipo::Escalar => Box::new(Escalar::desde_modelo(dim, modelo)?),
        Tipo::Pca => Box::new(Pca::desde_modelo(dim, modelo)?),
        Tipo::Firmada => Box::new(Firmada::desde_modelo(dim, modelo)?),
        Tipo::SinPerdida => Box::new(SinPerdida::desde_modelo(dim, modelo)?),
    };
    Ok(Abierto { codec, n, vectores: b[CABECERA + lm..].to_vec() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_fichero_mide_cabecera_modelo_y_vectores() {
        let dim = 8;
        let base: Vec<f32> = (0..dim * 50).map(|i| ((i as f32) * 0.37).cos()).collect();
        let c = Escalar::entrena(&base, dim, 3, 10).unwrap();
        let ruta = std::env::temp_dir().join(format!("paskiz-test-{}.pskz", std::process::id()));
        let tam = escribe(&ruta, &c, &base).unwrap();
        // 8 dimensiones a 3 bits son 3 B por vector; el modelo, 1 + 8 * 8 * 4.
        assert_eq!(tam, (CABECERA + 1 + 8 * 8 * 4 + 50 * 3) as u64);
        let a = abre(&ruta).unwrap();
        fs::remove_file(&ruta).unwrap();
        let rec = a.reconstruye().unwrap();
        let mut directo = vec![0f32; dim];
        let mut buf = Vec::new();
        c.codifica(&base[..dim], &mut buf).unwrap();
        c.decodifica(&buf, &mut directo).unwrap();
        assert_eq!(&rec[..dim], &directo[..]);
    }

    #[test]
    fn rechaza_lo_que_no_es_suyo() {
        let ruta = std::env::temp_dir().join(format!("paskiz-basura-{}.pskz", std::process::id()));
        fs::write(&ruta, b"no soy un fichero de paskiz, aunque mida lo bastante").unwrap();
        let r = abre(&ruta);
        fs::remove_file(&ruta).unwrap();
        assert!(matches!(r, Err(Error::Formato(_))));
    }
}
