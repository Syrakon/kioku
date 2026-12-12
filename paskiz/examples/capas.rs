//! Las dos capas sobre datos reales: tamaño del fichero principal y del de
//! restos, recall del principal y vuelta exacta de todos los vectores.
//!
//! `cargo run --release --example capas -- <base.fvecs> <consultas.fvecs> [n_base] [n_entreno]`
//!
//! `PASKIZ_BPD=3,2.75` cambia los presupuestos del código, en bits por
//! dimensión y sin contar el hash. `PASKIZ_TMP` es el directorio de los
//! ficheros, que se borran al acabar.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::PathBuf;
use std::thread;
use std::time::Instant;

use paskiz::capas::{self, Firmada, Huella, RestoAbierto};
use paskiz::pca::Pca;
use paskiz::{RECALL_MIN, disco, medida, superados};

fn lee_fvecs(ruta: &str, max: usize) -> io::Result<(usize, Vec<f32>)> {
    let mut f = BufReader::new(File::open(ruta)?);
    let (mut cab, mut fila, mut datos, mut dim) = ([0u8; 4], Vec::new(), Vec::new(), 0usize);
    for _ in 0..max {
        match f.read_exact(&mut cab) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let d = u32::from_le_bytes(cab) as usize;
        if dim == 0 { dim = d; fila = vec![0u8; 4 * d]; }
        else if d != dim { return Err(io::Error::other(format!("{ruta}: dim {d} tras {dim}"))); }
        f.read_exact(&mut fila)?;
        datos.extend(fila.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)));
    }
    if dim == 0 { return Err(io::Error::other(format!("{ruta}: vacío"))); }
    Ok((dim, datos))
}

/// Recupera todos los bloques con `hilos()` lectores y compara bit a bit.
fn comprueba(resto: &std::path::Path, principal: &disco::Abierto, base: &[f32], dim: usize) -> Result<(), paskiz::Error> {
    let hilos = paskiz::hilos();
    thread::scope(|s| {
        let hs: Vec<_> = (0..hilos).map(|h| s.spawn(move || {
            let mut r = RestoAbierto::abre(resto, principal)?;
            for j in (h..r.bloques()).step_by(hilos) {
                let (ids, v) = r.recupera_bloque(j)?;
                for (&i, v) in ids.iter().zip(v.chunks_exact(dim)) {
                    if !v.iter().zip(&base[i * dim..(i + 1) * dim]).all(|(a, b)| a.to_bits() == b.to_bits()) { return Err(paskiz::Error::Integridad(i)); }
                }
            }
            Ok(())
        })).collect();
        hs.into_iter().try_for_each(|h| h.join().map_err(|_| paskiz::Error::Hilo)?)
    })
}

fn main() -> Result<(), Box<dyn Error>> {
    let a: Vec<String> = env::args().collect();
    if a.len() < 3 { eprintln!("uso: capas <base.fvecs> <consultas.fvecs> [n_base = 100000] [n_entreno = 20000]"); std::process::exit(2); }
    let nb: usize = a.get(3).map(|s| s.parse()).transpose()?.unwrap_or(100_000);
    let ne: usize = a.get(4).map(|s| s.parse()).transpose()?.unwrap_or(20_000);
    let bpds: Vec<f64> = env::var("PASKIZ_BPD").unwrap_or_else(|_| "2.75".into()).split(',').map(|x| x.trim().parse()).collect::<Result<_, _>>()?;
    let dir = env::var_os("PASKIZ_TMP").map_or_else(env::temp_dir, PathBuf::from);
    let (dim, mut base) = lee_fvecs(&a[1], nb)?;
    let (dq, mut consultas) = lee_fvecs(&a[2], usize::MAX)?;
    if dq != dim { return Err(format!("consultas de {dq}D, base de {dim}D").into()); }
    medida::normaliza(&mut base, dim);
    medida::normaliza(&mut consultas, dim);
    let n = base.len() / dim;
    let entreno = &base[..ne.min(n) * dim];
    let verdad = medida::top_k(&base, &consultas, dim, 10)?;
    println!("{n} vectores de {dim}D, {} consultas, recall mínimo {RECALL_MIN}", consultas.len() / dim);
    println!("{:<12} {:>11} {:>7} {:>8} {:>11} {:>11} {:>7}  tramos del principal", "capa", "principal B", "ratio", "recall", "resto B", "total B", "ratio");
    for bpd in bpds {
        let t = Instant::now();
        let p = Firmada::new(Pca::entrena(entreno, dim, (bpd * dim as f64).round() as usize, 20)?, Huella::default())?;
        let ruta = |x| dir.join(format!("paskiz-capas-{}.{x}", std::process::id()));
        let (rp, rr) = (ruta("pskz"), ruta("pskr"));
        let r = medida::evalua(&p, &rp, &base, &consultas, &verdad, 10)?;
        let s = capas::entrena_resto(&p, entreno)?;
        let resto = capas::escribe_resto(&rr, &p, &s, &base, None)? as f64 / n as f64;
        comprueba(&rr, &disco::abre(&rp)?, &base, dim)?;
        fs::remove_file(&rp)?;
        fs::remove_file(&rr)?;
        let total = r.bytes() + resto;
        let tr: Vec<_> = superados(dim, r.bytes(), r.recall).map(|t| t.nombre).collect();
        println!("{:<12} {:>11.2} {:>7.2} {:>8.4} {resto:>11.2} {total:>11.2} {:>7.3}  {}  [exactos los {n}; {:.0} s]", r.nombre, r.bytes(), r.ratio(), r.recall, (4 * dim) as f64 / total, tr.join(" "), t.elapsed().as_secs_f64());
    }
    Ok(())
}
