//! Dos capas: un fichero principal pequeño para buscar y, aparte, lo que haga
//! falta para volver al float32 original bit a bit. Un hash por vector en el
//! principal demuestra que lo recuperado es el original.
//!
//! - **Principal** ([`Firmada`], un fichero normal de [`disco`]): la
//!   [`Huella`] del codificador que generó los vectores, y por cada vector su
//!   código PCA y los [`HASH`] primeros bytes del SHA-256 de sus float32.
//!   Basta para buscar.
//! - **Regeneración**: con el texto y el mismo codificador (mismo modelo, mismo
//!   dispositivo, mismo controlador y misma versión del programa) el vector
//!   sale idéntico, y el hash lo confirma. No ocupa disco: el texto ya lo
//!   guarda kioku.
//! - **Restos** ([`RestoAbierto`]): solo los vectores que no se regeneran
//!   exactos, codificados con [`SinPerdida`] sobre el error de la capa
//!   principal. Si el codificador cambia, se guardan aquí los de todos, o se
//!   recalculan y pasan a ser los nuevos originales.
//!
//! El hash comprueba el original, no lo contiene: un vector que ni se
//! regenera ni está en los restos se ha perdido, y [`Recuperador`] lo dice.
//!
//! ```text
//! "PSKR" | versión u8 | dim u32 | n u64 | m u64 | id del principal [32] |
//! hash del cuerpo [32] | cuerpo: modelo (len u32 + bytes) |
//! ids: m × u64, solo si m < n | índice: (bloques + 1) × u64 | vectores
//! ```
//!
//! `m` es cuántos vectores hay en los restos, en orden creciente de id. El
//! índice guarda dónde empieza cada bloque de [`BLOQUE`]; para leer uno se lee
//! su bloque y se salta por las longitudes.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::thread;

use crate::disco::{Abierto, Tipo};
use crate::pca::Pca;
use crate::sha256::sha256;
use crate::sinperdida::{SinPerdida, salta};
use crate::{Codec, Error, filas, longitud};

/// Bytes de hash por vector en el fichero principal.
pub const HASH: usize = 16;
/// Vectores por entrada del índice del fichero de restos.
pub const BLOQUE: usize = 64;
const MAGIA: [u8; 4] = *b"PSKR";
const VERSION: u8 = 2;
/// Hasta el hash del cuerpo; el cuerpo empieza con la longitud del modelo.
const ANTES_DEL_CUERPO: usize = 4 + 1 + 4 + 8 + 8 + 32 + 32;
const CABECERA: usize = ANTES_DEL_CUERPO + 4;

/// Hash de los float32 de `v`, en little endian.
pub fn hash(v: &[f32]) -> [u8; HASH] {
    let b: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    let mut h = [0u8; HASH];
    h.copy_from_slice(&sha256(&b)[..HASH]);
    h
}

fn iguales(a: &[f32], b: &[f32]) -> bool { a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits()) }

/// Qué generó los vectores. Con otra huella, regenerar no da los mismos bits:
/// en la prueba con jina-embeddings-v2, la GPU y la CPU no coinciden en
/// ningún vector, y cada una consigo misma, en todos.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Huella {
    /// SHA-256 de los pesos del modelo.
    pub modelo: [u8; 32],
    /// Dónde se calcula, por ejemplo `"cuda: NVIDIA GeForce RTX 3060"` o `"cpu"`.
    pub dispositivo: String,
    /// Versión del controlador de la GPU, si se usa.
    pub controlador: String,
    /// Programa y versión que ejecuta el modelo, por ejemplo `"ollama 0.32.13"`.
    pub programa: String,
}

impl Huella {
    fn escribe(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.extend_from_slice(&self.modelo);
        for s in [&self.dispositivo, &self.controlador, &self.programa] {
            let l = u16::try_from(s.len()).map_err(|_| Error::Formato("un campo de la huella pasa de 64 KiB"))?;
            out.extend(l.to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        Ok(())
    }

    /// Lee una huella del principio de `b` y devuelve cuántos bytes ocupaba.
    fn lee(b: &[u8]) -> Result<(Self, usize), Error> {
        fn campo(b: &[u8], pos: &mut usize) -> Result<String, Error> {
            let l = b.get(*pos..*pos + 2).map(|s| u16::from_le_bytes([s[0], s[1]]) as usize).ok_or(Error::Formato("huella truncada"))?;
            let s = b.get(*pos + 2..*pos + 2 + l).ok_or(Error::Formato("huella truncada"))?;
            *pos += 2 + l;
            String::from_utf8(s.to_vec()).map_err(|_| Error::Formato("huella con texto que no es UTF-8"))
        }
        let modelo: [u8; 32] = b.get(..32).and_then(|s| s.try_into().ok()).ok_or(Error::Formato("huella truncada"))?;
        let mut pos = 32;
        let dispositivo = campo(b, &mut pos)?;
        let controlador = campo(b, &mut pos)?;
        let programa = campo(b, &mut pos)?;
        Ok((Self { modelo, dispositivo, controlador, programa }, pos))
    }
}

/// Códec de la capa principal: código PCA seguido del hash del original. La
/// huella va en el modelo, una vez por fichero.
pub struct Firmada { pca: Pca, huella: Huella, cab: Vec<u8> }

impl Firmada {
    pub fn new(pca: Pca, huella: Huella) -> Result<Self, Error> {
        let mut cab = Vec::new();
        huella.escribe(&mut cab)?;
        Ok(Self { pca, huella, cab })
    }

    pub fn desde_modelo(dim: usize, m: &[u8]) -> Result<Self, Error> {
        let (huella, n) = Huella::lee(m)?;
        Self::new(Pca::desde_modelo(dim, &m[n..])?, huella)
    }

    pub fn huella(&self) -> &Huella { &self.huella }
}

impl Codec for Firmada {
    fn nombre(&self) -> String { self.pca.nombre().replace("pca", "capas") }
    fn tipo(&self) -> Tipo { Tipo::Firmada }
    fn dim(&self) -> usize { self.pca.dim() }
    fn longitud_fija(&self) -> Option<usize> { self.pca.longitud_fija().map(|l| l + HASH) }

    fn modelo(&self) -> Vec<u8> {
        let mut m = self.cab.clone();
        m.extend(self.pca.modelo());
        m
    }

    fn codifica(&self, v: &[f32], out: &mut Vec<u8>) -> Result<(), Error> {
        self.pca.codifica(v, out)?;
        out.extend_from_slice(&hash(v));
        Ok(())
    }

    /// La reconstrucción aproximada. El hash es del original, así que aquí no
    /// hay nada que comprobar: lo hace [`Recuperador::recupera`].
    fn decodifica(&self, bytes: &[u8], out: &mut [f32]) -> Result<usize, Error> {
        let n = self.pca.decodifica(bytes, out)? + HASH;
        if bytes.len() < n { return Err(Error::Longitud { esperada: n, real: bytes.len() }); }
        Ok(n)
    }
}

/// Lo que devuelve la capa principal para cada vector de `datos`.
fn aproxima(c: &Firmada, datos: &[f32]) -> Result<Vec<f32>, Error> {
    let dim = c.dim();
    let mut out = vec![0f32; datos.len()];
    let mut code = Vec::new();
    for (v, r) in datos.chunks_exact(dim).zip(out.chunks_exact_mut(dim)) {
        code.clear();
        c.pca.codifica(v, &mut code)?;
        c.pca.decodifica(&code, r)?;
    }
    Ok(out)
}

/// Entrena el códec de los restos sobre el error que deja `principal`.
pub fn entrena_resto(principal: &Firmada, datos: &[f32]) -> Result<SinPerdida, Error> {
    SinPerdida::entrena_sobre(datos, &aproxima(principal, datos)?, principal.dim())
}

/// Ids de los vectores de `base` que no salen idénticos en `regenerados`: los
/// que tienen que ir al fichero de restos.
pub fn no_regenerables(base: &[f32], regenerados: &[f32], dim: usize) -> Result<Vec<u64>, Error> {
    filas(base, dim)?;
    longitud(base.len(), regenerados.len())?;
    Ok(base.chunks_exact(dim).zip(regenerados.chunks_exact(dim)).enumerate().filter(|(_, (a, b))| !iguales(a, b)).map(|(i, _)| i as u64).collect())
}

/// Identifica el fichero principal: los restos solo valen con su modelo.
fn id(modelo: &[u8], n: usize) -> [u8; 32] {
    let mut b = modelo.to_vec();
    b.extend((n as u64).to_le_bytes());
    sha256(&b)
}

/// Escribe en `ruta` los restos de los vectores `solo` de `base`, o de todos
/// con `None`, y devuelve el tamaño del fichero. `solo` va en orden creciente
/// y sin repetidos.
pub fn escribe_resto(ruta: &Path, principal: &Firmada, resto: &SinPerdida, base: &[f32], solo: Option<&[u64]>) -> Result<u64, Error> {
    let dim = principal.dim();
    let n = filas(base, dim)?;
    let ids: Vec<u64> = match solo {
        Some(s) => {
            if s.windows(2).any(|w| w[0] >= w[1]) || s.last().is_some_and(|&u| u >= n as u64) { return Err(Error::Formato("ids de los restos fuera de rango o desordenados")); }
            s.to_vec()
        }
        None => (0..n as u64).collect(),
    };
    let m = ids.len();
    let trozo = m.div_ceil(crate::hilos()).next_multiple_of(BLOQUE).max(BLOQUE);
    let trozos = thread::scope(|s| {
        let hs: Vec<_> = ids.chunks(trozo).map(|t| s.spawn(move || {
            let (mut buf, mut largos) = (Vec::new(), Vec::new());
            for b in t.chunks(BLOQUE) {
                let sub: Vec<f32> = b.iter().flat_map(|&i| base[i as usize * dim..(i as usize + 1) * dim].iter().copied()).collect();
                let ini = buf.len();
                for (v, r) in sub.chunks_exact(dim).zip(aproxima(principal, &sub)?.chunks_exact(dim)) { resto.codifica_sobre(v, Some(r), &mut buf)?; }
                largos.push((buf.len() - ini) as u64);
            }
            Ok::<_, Error>((buf, largos))
        })).collect();
        hs.into_iter().map(|h| h.join().map_err(|_| Error::Hilo)?).collect::<Result<Vec<_>, _>>()
    })?;

    let modelo = resto.modelo();
    let lm = u32::try_from(modelo.len()).map_err(|_| Error::Formato("modelo de restos de más de 4 GiB"))?;
    let mut cuerpo = lm.to_le_bytes().to_vec();
    cuerpo.extend_from_slice(&modelo);
    if m < n { cuerpo.extend(ids.iter().flat_map(|i| i.to_le_bytes())); }
    let mut pos = 0u64;
    cuerpo.extend(pos.to_le_bytes());
    for l in trozos.iter().flat_map(|t| &t.1) { pos += l; cuerpo.extend(pos.to_le_bytes()); }

    let mut f = BufWriter::new(File::create(ruta)?);
    f.write_all(&MAGIA)?;
    f.write_all(&[VERSION])?;
    f.write_all(&(dim as u32).to_le_bytes())?;
    f.write_all(&(n as u64).to_le_bytes())?;
    f.write_all(&(m as u64).to_le_bytes())?;
    f.write_all(&id(&principal.modelo(), n))?;
    f.write_all(&sha256(&cuerpo))?;
    f.write_all(&cuerpo)?;
    for t in &trozos { f.write_all(&t.0)?; }
    f.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    Ok(fs::metadata(ruta)?.len())
}

fn u64_en(b: &[u8], i: usize) -> u64 { u64::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3], b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) }

/// Comprueba que `principal` es una capa principal con hashes y devuelve los
/// bytes de cada vector.
fn largo_firmado(principal: &Abierto) -> Result<usize, Error> {
    if principal.codec.tipo() != Tipo::Firmada { return Err(Error::Formato("el fichero principal no lleva hashes")); }
    let largo = principal.codec.longitud_fija().ok_or(Error::Formato("la capa principal no es de longitud fija"))?;
    if principal.n.checked_mul(largo) != Some(principal.vectores.len()) { return Err(Error::Formato("el tamaño no cuadra con n")); }
    Ok(largo)
}

/// El fichero de restos, abierto junto a su principal. En memoria solo están
/// el modelo, los ids y el índice.
pub struct RestoAbierto<'a> {
    principal: &'a Abierto,
    resto: SinPerdida,
    largo: usize,
    /// Ids guardados, en orden; vacío si están todos.
    ids: Vec<u64>,
    m: usize,
    indice: Vec<u64>,
    /// Posición en el fichero del primer vector.
    datos: u64,
    f: File,
}

impl<'a> RestoAbierto<'a> {
    pub fn abre(ruta: &Path, principal: &'a Abierto) -> Result<Self, Error> {
        let largo = largo_firmado(principal)?;
        let (dim, n) = (principal.codec.dim(), principal.n);
        let mut f = File::open(ruta)?;
        let total = f.metadata()?.len();
        let mut cab = [0u8; CABECERA];
        f.read_exact(&mut cab)?;
        if cab[..4] != MAGIA { return Err(Error::Formato("no es un fichero de restos de paskiz")); }
        if cab[4] != VERSION { return Err(Error::Formato("versión de restos desconocida")); }
        let mut esperado = (dim as u32).to_le_bytes().to_vec();
        esperado.extend((n as u64).to_le_bytes());
        if cab[5..17] != esperado[..] || cab[25..57] != id(&principal.codec.modelo(), n) { return Err(Error::Formato("estos restos son de otro fichero principal")); }
        let m = u64_en(&cab, 17);
        if m > n as u64 { return Err(Error::Formato("más restos que vectores")); }
        let m = m as usize;
        let lm = u32::from_le_bytes([cab[89], cab[90], cab[91], cab[92]]) as u64;
        let nids = if m < n { m as u64 } else { 0 };
        let ni = m.div_ceil(BLOQUE) as u64 + 1;
        let cuerpo_len = 4 + lm + 8 * (nids + ni);
        let datos = ANTES_DEL_CUERPO as u64 + cuerpo_len;
        if datos > total { return Err(Error::Formato("fichero de restos truncado")); }
        let mut cuerpo = cab[ANTES_DEL_CUERPO..].to_vec();
        cuerpo.resize(cuerpo_len as usize, 0);
        f.read_exact(&mut cuerpo[4..])?;
        if cab[57..89] != sha256(&cuerpo) { return Err(Error::Formato("el modelo, los ids o el índice de los restos están alterados")); }
        let (lm, nids) = (lm as usize, nids as usize);
        let ids: Vec<u64> = cuerpo[4 + lm..4 + lm + 8 * nids].as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect();
        if ids.windows(2).any(|w| w[0] >= w[1]) || ids.last().is_some_and(|&u| u >= n as u64) { return Err(Error::Formato("ids de restos desordenados o fuera de rango")); }
        let indice: Vec<u64> = cuerpo[4 + lm + 8 * nids..].as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect();
        if indice.windows(2).any(|w| w[0] > w[1]) { return Err(Error::Formato("índice de restos desordenado")); }
        if indice.last().is_none_or(|&u| total - datos != u) { return Err(Error::Formato("el tamaño de los restos no cuadra con su índice")); }
        Ok(Self { principal, resto: SinPerdida::desde_modelo(dim, &cuerpo[4..4 + lm])?, largo, ids, m, indice, datos, f })
    }

    /// Cuántos vectores tienen su resto guardado.
    pub fn guardados(&self) -> usize { self.m }

    /// Bloques de [`BLOQUE`] restos que hay; el último puede ir a medias.
    pub fn bloques(&self) -> usize { self.indice.len() - 1 }

    /// Posición del resto del vector `i` entre los guardados, si está.
    pub fn posicion(&self, i: usize) -> Option<usize> {
        if self.m == self.principal.n { return (i < self.m).then_some(i); }
        self.ids.binary_search(&(i as u64)).ok()
    }

    fn id_en(&self, k: usize) -> usize { if self.ids.is_empty() { k } else { self.ids[k] as usize } }

    fn lee_bloque(&mut self, j: usize) -> Result<Vec<u8>, Error> {
        let mut b = vec![0u8; (self.indice[j + 1] - self.indice[j]) as usize];
        self.f.seek(SeekFrom::Start(self.datos + self.indice[j]))?;
        self.f.read_exact(&mut b)?;
        Ok(b)
    }

    /// Reconstruye en `out` el vector `i`, cuyo resto empieza en `b`, y
    /// comprueba su hash. Devuelve los bytes que ocupaba el resto.
    fn exacto(&self, i: usize, b: &[u8], out: &mut [f32]) -> Result<usize, Error> {
        let code = &self.principal.vectores[i * self.largo..(i + 1) * self.largo];
        let mut r = vec![0f32; out.len()];
        self.principal.codec.decodifica(code, &mut r)?;
        let usados = self.resto.decodifica_sobre(b, Some(&r), out)?;
        if hash(out) != code[self.largo - HASH..] { return Err(Error::Integridad(i)); }
        Ok(usados)
    }

    /// El vector `i` original, bit a bit, con el hash comprobado.
    pub fn recupera(&mut self, i: usize) -> Result<Vec<f32>, Error> {
        let k = self.posicion(i).ok_or(Error::SinResto(i))?;
        let b = self.lee_bloque(k / BLOQUE)?;
        let mut pos = 0;
        for _ in 0..k % BLOQUE { pos += salta(&b[pos..])?; }
        let mut out = vec![0f32; self.principal.codec.dim()];
        self.exacto(i, &b[pos..], &mut out)?;
        Ok(out)
    }

    /// Los ids del bloque `j` y sus vectores, en fila, con los hashes
    /// comprobados.
    pub fn recupera_bloque(&mut self, j: usize) -> Result<(Vec<usize>, Vec<f32>), Error> {
        if j >= self.bloques() { return Err(Error::Formato("ese bloque no existe")); }
        let b = self.lee_bloque(j)?;
        let dim = self.principal.codec.dim();
        let ids: Vec<usize> = (j * BLOQUE..self.m.min((j + 1) * BLOQUE)).map(|k| self.id_en(k)).collect();
        let mut out = vec![0f32; ids.len() * dim];
        let mut pos = 0;
        for (&i, v) in ids.iter().zip(out.chunks_exact_mut(dim)) { pos += self.exacto(i, &b[pos..], v)?; }
        if pos != b.len() { return Err(Error::Formato("bytes de más en un bloque de restos")); }
        Ok((ids, out))
    }
}

/// De dónde salió un vector recuperado.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origen { Regenerado, Resto }

/// Recupera vectores originales: del fichero de restos si están en él y, si
/// no, regenerándolos con el codificador, que tiene que tener la misma huella.
pub struct Recuperador<'a> { principal: &'a Abierto, largo: usize, huella: Huella, resto: Option<RestoAbierto<'a>> }

impl<'a> Recuperador<'a> {
    /// `resto` es el fichero de restos, si lo hay.
    pub fn new(principal: &'a Abierto, resto: Option<&Path>) -> Result<Self, Error> {
        let largo = largo_firmado(principal)?;
        let (huella, _) = Huella::lee(&principal.codec.modelo())?;
        let resto = resto.map(|r| RestoAbierto::abre(r, principal)).transpose()?;
        Ok(Self { principal, largo, huella, resto })
    }

    /// La huella del codificador que generó los vectores del principal.
    pub fn huella(&self) -> &Huella { &self.huella }

    /// Vectores que solo se pueden recuperar regenerándolos.
    pub fn sin_resto(&self) -> usize { self.principal.n - self.resto.as_ref().map_or(0, |r| r.guardados()) }

    /// El vector `i` original, bit a bit. `actual` es la huella del
    /// codificador con el que `regenera` escribiría el vector a partir de su
    /// texto; solo se le llama si el vector no está en los restos y las
    /// huellas coinciden.
    pub fn recupera<F>(&mut self, i: usize, actual: &Huella, regenera: F) -> Result<(Vec<f32>, Origen), Error>
    where F: FnOnce(&mut [f32]) -> Result<(), Error> {
        if i >= self.principal.n { return Err(Error::Formato("ese vector no existe")); }
        if let Some(r) = self.resto.as_mut() && r.posicion(i).is_some() { return Ok((r.recupera(i)?, Origen::Resto)); }
        if *actual != self.huella { return Err(Error::Huella(i)); }
        let mut v = vec![0f32; self.principal.codec.dim()];
        regenera(&mut v)?;
        if hash(&v) != self.principal.vectores[(i + 1) * self.largo - HASH..(i + 1) * self.largo] { return Err(Error::Integridad(i)); }
        Ok((v, Origen::Regenerado))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disco;
    use std::path::PathBuf;

    const DIM: usize = 16;

    fn datos(n: usize) -> Vec<f32> {
        let mut x: Vec<f32> = (0..n).flat_map(|i| {
            let b = ((i * 13) as f32 * 0.3).cos();
            (0..DIM).map(move |d| ((i * 31 + d * 17) as f32 * 0.7).sin() * 0.05 / (1.0 + d as f32) + 0.03 * b)
        }).collect();
        // Casos raros, que también tienen que volver exactos.
        x[3] = 0.0; x[4] = -0.0; x[5] = 1.0e-40; x[6] = f32::INFINITY; x[7] = f32::NAN; x[DIM] = f32::MAX;
        x
    }

    fn huella(dispositivo: &str) -> Huella {
        Huella { modelo: sha256(b"pesos"), dispositivo: dispositivo.into(), controlador: "580.1".into(), programa: "prueba 1".into() }
    }

    struct Ficheros(PathBuf, PathBuf);
    impl Ficheros {
        fn nuevos(nombre: &str, x: &[f32], solo: Option<&[u64]>) -> Self {
            let r = |t| std::env::temp_dir().join(format!("paskiz-{nombre}-{}.{t}", std::process::id()));
            let f = Self(r("pskz"), r("pskr"));
            let p = Firmada::new(Pca::entrena(&x[2 * DIM..], DIM, 40, 10).unwrap(), huella("gpu")).unwrap();
            let s = entrena_resto(&p, x).unwrap();
            disco::escribe(&f.0, &p, x).unwrap();
            escribe_resto(&f.1, &p, &s, x, solo).unwrap();
            f
        }
        fn altera(&self, desde_el_final: usize) {
            let mut b = fs::read(&self.1).unwrap();
            let i = b.len() - desde_el_final;
            b[i] ^= 0x10;
            fs::write(&self.1, b).unwrap();
        }
    }
    impl Drop for Ficheros {
        fn drop(&mut self) { for r in [&self.0, &self.1] { fs::remove_file(r).unwrap(); } }
    }

    #[test]
    fn las_dos_capas_devuelven_el_original_bit_a_bit() {
        // 200 no es múltiplo de BLOQUE: el último va a medias.
        let x = datos(200);
        let f = Ficheros::nuevos("capas", &x, None);
        let a = disco::abre(&f.0).unwrap();
        assert_eq!(a.vectores.len(), 200 * (5 + HASH));
        let mut r = RestoAbierto::abre(&f.1, &a).unwrap();
        assert_eq!(r.guardados(), 200);
        for i in [199, 0, 1, 63, 64, 130] { assert!(iguales(&r.recupera(i).unwrap(), &x[i * DIM..(i + 1) * DIM]), "vector {i}"); }
        let mut todo = Vec::new();
        for j in 0..r.bloques() {
            let (ids, v) = r.recupera_bloque(j).unwrap();
            assert_eq!(ids, (j * BLOQUE..(200).min((j + 1) * BLOQUE)).collect::<Vec<_>>());
            todo.extend(v);
        }
        assert!(iguales(&todo, &x));
        assert!(r.recupera(200).is_err());
    }

    #[test]
    fn solo_van_a_los_restos_los_que_no_se_regeneran() {
        let x = datos(200);
        // Lo que da el codificador al regenerar: igual salvo en cinco
        // vectores, en los que cambia el último bit de una dimensión.
        let mut regen = x.clone();
        for i in [2, 64, 65, 120, 199] { regen[i * DIM + 9] = f32::from_bits(regen[i * DIM + 9].to_bits() ^ 1); }
        let faltan = no_regenerables(&x, &regen, DIM).unwrap();
        assert_eq!(faltan, [2, 64, 65, 120, 199]);
        let f = Ficheros::nuevos("disperso", &x, Some(&faltan));
        let completo = Ficheros::nuevos("completo", &x, None);
        // El modelo de los restos va en los dos; la diferencia son los 195
        // vectores que el disperso no guarda, de más de 8 B cada uno.
        let tam = |r: &PathBuf| fs::metadata(r).unwrap().len();
        assert!(tam(&f.1) + 195 * 8 < tam(&completo.1), "{} frente a {}", tam(&f.1), tam(&completo.1));
        let a = disco::abre(&f.0).unwrap();
        let mut r = Recuperador::new(&a, Some(&f.1)).unwrap();
        assert_eq!(*r.huella(), huella("gpu"));
        assert_eq!(r.sin_resto(), 195);
        for i in 0..200 {
            let (v, o) = r.recupera(i, &huella("gpu"), |out| { out.copy_from_slice(&regen[i * DIM..(i + 1) * DIM]); Ok(()) }).unwrap();
            assert!(iguales(&v, &x[i * DIM..(i + 1) * DIM]), "vector {i}");
            assert_eq!(o, if faltan.contains(&(i as u64)) { Origen::Resto } else { Origen::Regenerado }, "vector {i}");
        }
        // Con otro codificador no se regenera: solo vuelven los de los restos.
        let cpu = huella("cpu");
        assert!(matches!(r.recupera(3, &cpu, |_| unreachable!()), Err(Error::Huella(3))));
        assert_eq!(r.recupera(64, &cpu, |_| unreachable!()).unwrap().1, Origen::Resto);
        // Sin fichero de restos, lo que no se regenera exacto se detecta.
        let mut solo = Recuperador::new(&a, None).unwrap();
        assert!(matches!(solo.recupera(2, &huella("gpu"), |out| { out.copy_from_slice(&regen[2 * DIM..3 * DIM]); Ok(()) }), Err(Error::Integridad(2))));
        let mut rr = RestoAbierto::abre(&f.1, &a).unwrap();
        assert!(matches!(rr.recupera(3), Err(Error::SinResto(3))));
        assert_eq!(rr.recupera_bloque(0).unwrap().0, [2, 64, 65, 120, 199]);
    }

    #[test]
    fn detecta_un_resto_un_hash_o_un_codigo_alterados() {
        let x = datos(200);
        let f = Ficheros::nuevos("alterado", &x, None);
        let mut a = disco::abre(&f.0).unwrap();
        let largo = 5 + HASH;
        for pos in [10 * largo, 20 * largo + 5] { a.vectores[pos] ^= 1; }
        {
            let mut r = RestoAbierto::abre(&f.1, &a).unwrap();
            for i in [10, 20] { assert!(r.recupera(i).is_err(), "vector {i}"); }
            assert!(r.recupera(11).is_ok());
        }
        f.altera(20);
        let mut r = RestoAbierto::abre(&f.1, &a).unwrap();
        assert!(r.recupera(199).is_err());
        assert!(r.recupera(150).is_ok());
    }

    #[test]
    fn rechaza_restos_de_otro_principal_truncados_o_con_el_modelo_alterado() {
        let x = datos(200);
        let (f, g) = (Ficheros::nuevos("uno", &x, None), Ficheros::nuevos("otro", &x[..150 * DIM], None));
        let a = disco::abre(&f.0).unwrap();
        assert!(matches!(RestoAbierto::abre(&g.1, &a), Err(Error::Formato(_))));
        let b = fs::read(&f.1).unwrap();
        fs::write(&f.1, &b[..b.len() - 1]).unwrap();
        assert!(matches!(RestoAbierto::abre(&f.1, &a), Err(Error::Formato(_))));
        fs::write(&f.1, &b).unwrap();
        f.altera(b.len() - CABECERA - 9);
        assert!(matches!(RestoAbierto::abre(&f.1, &a), Err(Error::Formato(_))));
        let p = Firmada::new(Pca::entrena(&x[2 * DIM..], DIM, 40, 10).unwrap(), huella("gpu")).unwrap();
        let s = entrena_resto(&p, &x).unwrap();
        assert!(escribe_resto(&g.1, &p, &s, &x, Some(&[5, 3])).is_err());
        assert!(escribe_resto(&g.1, &p, &s, &x, Some(&[200])).is_err());
    }
}
