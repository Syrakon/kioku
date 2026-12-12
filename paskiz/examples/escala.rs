//! La capa principal a escala: tamaño en disco y recall@10 con bases que no
//! caben en memoria. La base se lee por bloques tres veces como mucho: una
//! para la verdad exacta y la codificación, y una por presupuesto para buscar
//! sobre lo codificado.
//!
//! `cargo run --release --example escala -- <base.fvecs> <consultas.fvecs> [n_base] [n_entreno]`
//!
//! `PASKIZ_BPD=3,2.75` son los presupuestos del código en bits por dimensión,
//! sin contar el hash. `PASKIZ_TMP` es el directorio de los ficheros
//! codificados, que se borran al acabar; con 10M de vectores ocupan varios GB
//! cada uno, así que no conviene dejarlo en un /tmp en memoria.
//!
//! El fichero de restos no se mide aquí: su tamaño por vector y la vuelta
//! exacta no dependen de cuántos vectores haya, y `examples/capas.rs` ya los
//! comprueba.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::PathBuf;
use std::time::Instant;

use paskiz::capas::{Firmada, Huella};
use paskiz::disco::{self, Escritor};
use paskiz::medida::{self, TopK};
use paskiz::pca::Pca;
use paskiz::{Codec, RECALL_MIN, superados};

/// Vectores por bloque: 100k a 1024D son 410 MB en float32.
const BLOQUE: usize = 100_000;

/// Lector de .fvecs por bloques, con `dim` y `n` sacados del tamaño.
struct Fvecs { f: BufReader<File>, dim: usize, n: usize, leidos: usize, fila: Vec<u8> }

impl Fvecs {
    fn abre(ruta: &str, max: usize) -> io::Result<Self> {
        let mut f = BufReader::with_capacity(1 << 22, File::open(ruta)?);
        let mut cab = [0u8; 4];
        f.read_exact(&mut cab)?;
        let dim = u32::from_le_bytes(cab) as usize;
        if dim == 0 { return Err(io::Error::other(format!("{ruta}: dim = 0"))); }
        let largo = fs::metadata(ruta)?.len() as usize;
        if !largo.is_multiple_of(4 + 4 * dim) { return Err(io::Error::other(format!("{ruta}: {largo} B no son filas de {dim}D"))); }
        let mut r = Fvecs { f, dim, n: (largo / (4 + 4 * dim)).min(max), leidos: 0, fila: vec![0u8; 4 * dim] };
        r.f.seek_relative(-4)?;
        Ok(r)
    }

    /// Los siguientes `max` vectores como mucho; vacío al acabar.
    fn bloque(&mut self, max: usize) -> io::Result<Vec<f32>> {
        let m = max.min(self.n - self.leidos);
        let mut out = Vec::with_capacity(m * self.dim);
        let mut cab = [0u8; 4];
        for _ in 0..m {
            self.f.read_exact(&mut cab)?;
            if u32::from_le_bytes(cab) as usize != self.dim { return Err(io::Error::other(format!("fila {} con otra dimensión", self.leidos))); }
            self.f.read_exact(&mut self.fila)?;
            out.extend(self.fila.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)));
            self.leidos += 1;
        }
        Ok(out)
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let a: Vec<String> = env::args().collect();
    if a.len() < 3 { eprintln!("uso: escala <base.fvecs> <consultas.fvecs> [n_base = todos] [n_entreno = 20000]"); std::process::exit(2); }
    let nb: usize = a.get(3).map(|s| s.parse()).transpose()?.unwrap_or(usize::MAX);
    let ne: usize = a.get(4).map(|s| s.parse()).transpose()?.unwrap_or(20_000);
    let bpds: Vec<f64> = env::var("PASKIZ_BPD").unwrap_or_else(|_| "3,2.75".into()).split(',').map(|x| x.trim().parse()).collect::<Result<_, _>>()?;
    let dir = env::var_os("PASKIZ_TMP").map_or_else(env::temp_dir, PathBuf::from);
    let t0 = Instant::now();

    let mut cq = Fvecs::abre(&a[2], usize::MAX)?;
    let mut consultas = cq.bloque(usize::MAX)?;
    let mut base = Fvecs::abre(&a[1], nb)?;
    let (dim, n) = (base.dim, base.n);
    if cq.dim != dim { return Err(format!("consultas de {}D, base de {dim}D", cq.dim).into()); }
    medida::normaliza(&mut consultas, dim);
    println!("{n} vectores de {dim}D, {} consultas, entreno con {}, recall mínimo {RECALL_MIN}", consultas.len() / dim, ne.min(n));

    // El entreno son los primeros vectores, como en `capas`.
    let mut entreno = Fvecs::abre(&a[1], ne.min(n))?.bloque(usize::MAX)?;
    medida::normaliza(&mut entreno, dim);
    let codecs = bpds.iter().map(|&bpd| Firmada::new(Pca::entrena(&entreno, dim, (bpd * dim as f64).round() as usize, 20)?, Huella::default()))
        .collect::<Result<Vec<_>, _>>()?;
    drop(entreno);
    println!("[{:.0} s] entrenados {} códecs", t0.elapsed().as_secs_f64(), codecs.len());

    let ruta = |i: usize| dir.join(format!("paskiz-escala-{}-{i}.pskz", std::process::id()));
    let rutas: Vec<_> = (0..codecs.len()).map(ruta).collect();
    let mut escritores = codecs.iter().zip(&rutas).map(|(c, r)| Escritor::crea(r, c, n)).collect::<Result<Vec<_>, _>>()?;
    let mut verdad = TopK::new(&consultas, dim, 10)?;
    loop {
        let mut b = base.bloque(BLOQUE)?;
        if b.is_empty() { break; }
        medida::normaliza(&mut b, dim);
        verdad.acumula(&b)?;
        for e in &mut escritores { e.añade(&b)?; }
        if base.leidos.is_multiple_of(10 * BLOQUE) { println!("[{:.0} s] verdad y código: {} de {n}", t0.elapsed().as_secs_f64(), base.leidos); }
    }
    let tamaños = escritores.into_iter().map(Escritor::cierra).collect::<Result<Vec<_>, _>>()?;
    let verdad = verdad.fin();
    println!("[{:.0} s] verdad exacta y códigos escritos", t0.elapsed().as_secs_f64());

    println!("{:<12} {:>11} {:>7} {:>8}  tramos", "capa", "B/vector", "ratio", "recall");
    for ((c, r), tam) in codecs.iter().zip(&rutas).zip(tamaños) {
        let abierto = disco::abre(r)?;
        let mut hallado = TopK::new(&consultas, dim, 10)?;
        for i in (0..n).step_by(BLOQUE) {
            let mut rec = abierto.reconstruye_rango(i, (i + BLOQUE).min(n))?;
            medida::normaliza(&mut rec, dim);
            hallado.acumula(&rec)?;
        }
        drop(abierto);
        fs::remove_file(r)?;
        let recall = medida::recall(&verdad, &hallado.fin(), 10);
        let bytes = tam as f64 / n as f64;
        let tr: Vec<_> = superados(dim, bytes, recall).map(|t| t.nombre).collect();
        println!("{:<12} {bytes:>11.2} {:>7.2} {recall:>8.4}  {}  [{:.0} s]", c.nombre(), (4 * dim) as f64 / bytes, tr.join(" "), t0.elapsed().as_secs_f64());
    }
    Ok(())
}
