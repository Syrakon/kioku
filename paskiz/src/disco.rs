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
    let mut e = Escritor::crea(ruta, codec, filas(base, codec.dim())?)?;
    e.añade(base)?;
    e.cierra()
}

/// Escribe un fichero con la base por bloques, para bases que no caben en
/// memoria. `n` va en la cabecera, así que hay que saberlo antes; [`cierra`]
/// falla si no llegaron exactamente `n` vectores.
///
/// [`cierra`]: Escritor::cierra
pub struct Escritor<'a> { ruta: &'a Path, codec: &'a dyn Codec, f: BufWriter<File>, n: usize, escritos: usize }

impl<'a> Escritor<'a> {
    pub fn crea(ruta: &'a Path, codec: &'a dyn Codec, n: usize) -> Result<Self, Error> {
        let modelo = codec.modelo();
        let mut f = BufWriter::new(File::create(ruta)?);
        f.write_all(&MAGIA)?;
        f.write_all(&[VERSION, codec.tipo() as u8])?;
        f.write_all(&(codec.dim() as u32).to_le_bytes())?;
        f.write_all(&(n as u64).to_le_bytes())?;
        f.write_all(&(modelo.len() as u32).to_le_bytes())?;
        f.write_all(&modelo)?;
        Ok(Escritor { ruta, codec, f, n, escritos: 0 })
    }

    /// Codifica el bloque en trozos, uno por hilo, y lo escribe en orden.
    pub fn añade(&mut self, bloque: &[f32]) -> Result<(), Error> {
        let (codec, dim) = (self.codec, self.codec.dim());
        let n = filas(bloque, dim)?;
        if self.escritos + n > self.n { return Err(Error::Formato("más vectores de los anunciados en la cabecera")); }
        let trozo = n.div_ceil(crate::hilos()).max(1) * dim;
        let trozos = thread::scope(|s| {
            let hs: Vec<_> = bloque.chunks(trozo).map(|t| s.spawn(move || {
                let mut buf = Vec::new();
                for v in t.chunks_exact(dim) { codec.codifica(v, &mut buf)?; }
                Ok::<_, Error>(buf)
            })).collect();
            hs.into_iter().map(|h| h.join().map_err(|_| Error::Hilo)?).collect::<Result<Vec<_>, _>>()
        })?;
        for t in &trozos { self.f.write_all(t)?; }
        self.escritos += n;
        Ok(())
    }

    /// Vuelca a disco y devuelve el tamaño del fichero según el sistema de
    /// ficheros.
    pub fn cierra(self) -> Result<u64, Error> {
        if self.escritos != self.n { return Err(Error::Formato("menos vectores de los anunciados en la cabecera")); }
        self.f.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        Ok(fs::metadata(self.ruta)?.len())
    }
}

/// Un fichero abierto: su códec y los bytes de los vectores.
pub struct Abierto { pub codec: Box<dyn Codec>, pub n: usize, pub vectores: Vec<u8> }

impl Abierto {
    /// Reconstruye los vectores `inicio..fin`, en fila. Solo para códecs de
    /// longitud fija, que permiten saltar al primero.
    pub fn reconstruye_rango(&self, inicio: usize, fin: usize) -> Result<Vec<f32>, Error> {
        let dim = self.codec.dim();
        let l = self.codec.longitud_fija().ok_or(Error::Formato("el códec no es de longitud fija"))?;
        if l * self.n != self.vectores.len() { return Err(Error::Formato("el tamaño no cuadra con n")); }
        if inicio > fin || fin > self.n { return Err(Error::Formato("rango fuera del fichero")); }
        let bytes = &self.vectores[inicio * l..fin * l];
        let mut out = vec![0f32; (fin - inicio) * dim];
        let filas = (fin - inicio).div_ceil(crate::hilos()).max(1);
        let codec = self.codec.as_ref();
        thread::scope(|s| {
            let hs: Vec<_> = out.chunks_mut(filas * dim).zip(bytes.chunks(filas * l)).map(|(o, b)| s.spawn(move || {
                for (r, c) in o.chunks_exact_mut(dim).zip(b.chunks_exact(l)) { codec.decodifica(c, r)?; }
                Ok::<_, Error>(())
            })).collect();
            hs.into_iter().try_for_each(|h| h.join().map_err(|_| Error::Hilo)?)
        })?;
        Ok(out)
    }

    /// Reconstruye todos los vectores, en fila.
    pub fn reconstruye(&self) -> Result<Vec<f32>, Error> {
        if self.codec.longitud_fija().is_some() { return self.reconstruye_rango(0, self.n); }
        let dim = self.codec.dim();
        let mut out = vec![0f32; self.n * dim];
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
        let ruta2 = ruta.with_extension("bloques");
        let mut e = Escritor::crea(&ruta2, &c, 50).unwrap();
        for b in base.chunks(dim * 17) { e.añade(b).unwrap(); }
        assert_eq!(e.cierra().unwrap(), tam);
        assert_eq!(fs::read(&ruta2).unwrap(), fs::read(&ruta).unwrap());
        fs::remove_file(&ruta2).unwrap();
        // 8 dimensiones a 3 bits son 3 B por vector; el modelo, 1 + 8 * 8 * 4.
        assert_eq!(tam, (CABECERA + 1 + 8 * 8 * 4 + 50 * 3) as u64);
        let a = abre(&ruta).unwrap();
        fs::remove_file(&ruta).unwrap();
        let rec = a.reconstruye().unwrap();
        assert_eq!(a.reconstruye_rango(10, 20).unwrap(), rec[10 * dim..20 * dim]);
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
