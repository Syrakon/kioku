//! Desglose de la línea sin pérdida: bits por dimensión de cada parte del código.
//!
//! `cargo run --release --example desglose -- <base.fvecs> [n_entreno] [n_medida]`
//!
//! Entrena con los `n_entreno` primeros (20.000) y mide sobre los `n_medida`
//! siguientes (20.000), para no medir sobre lo mismo que se entrenó.

use std::env;
use std::error::Error;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::time::Instant;

use paskiz::Codec;
use paskiz::sinperdida::SinPerdida;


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

fn main() -> Result<(), Box<dyn Error>> {
    let a: Vec<String> = env::args().collect();
    if a.len() < 2 { eprintln!("uso: desglose <base.fvecs> [n_entreno = 20000] [n_medida = 20000]"); std::process::exit(2); }
    let ne: usize = a.get(2).map(|s| s.parse()).transpose()?.unwrap_or(20_000);
    let nm: usize = a.get(3).map(|s| s.parse()).transpose()?.unwrap_or(20_000);
    let (dim, mut base) = lee_fvecs(&a[1], ne + nm)?;
    paskiz::medida::normaliza(&mut base, dim);
    let (entreno, medida) = base.split_at((ne * dim).min(base.len()));
    for pred in [false, true] {
        let t = Instant::now();
        let c = SinPerdida::entrena(entreno, dim, pred)?;
        let d = c.desglose(medida)?;
        let total: f64 = d.iter().map(|x| x.1).sum();
        let partes: Vec<String> = d.iter().map(|(n, b)| format!("{n} {b:.3}")).collect();
        println!("{:<8} total {total:.3} bits/dim (x{:.3})  {}  [{:.1} s]", c.nombre(), 32.0 / total, partes.join("  "), t.elapsed().as_secs_f64());
    }
    Ok(())
}
