//! Regeneración frente a restos, con embeddings reales: cuántos vectores
//! vuelven idénticos al recalcularlos desde su texto y cuánto ocupa entonces
//! guardar el resto de los que no.
//!
//! `cargo run --release --example regenera -- <original.fvecs> <regenerado.fvecs>... [-- bits_por_dim]`
//!
//! `original.fvecs` son los vectores tal como se guardaron; cada
//! `regenerado.fvecs`, los mismos textos pasados otra vez por el codificador,
//! en el mismo orden. Para cada uno: los que no coinciden van al fichero de
//! restos y después se recuperan todos, bit a bit y con el hash comprobado.
//! Los vectores no se normalizan: se comparan tal cual.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::time::Instant;

use paskiz::capas::{self, Firmada, Huella, Origen, Recuperador};
use paskiz::pca::Pca;
use paskiz::{Codec, disco};

fn lee_fvecs(ruta: &str) -> io::Result<(usize, Vec<f32>)> {
    let mut f = BufReader::new(File::open(ruta)?);
    let (mut cab, mut fila, mut datos, mut dim) = ([0u8; 4], Vec::new(), Vec::new(), 0usize);
    loop {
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
    let a: Vec<String> = env::args().skip(1).collect();
    let (rutas, bpd) = match a.iter().position(|x| x == "--") {
        Some(p) => (&a[..p], a.get(p + 1).map(|s| s.parse()).transpose()?.unwrap_or(2.75)),
        None => (&a[..], 2.75f64),
    };
    if rutas.len() < 2 { eprintln!("uso: regenera <original.fvecs> <regenerado.fvecs>... [-- bits_por_dim = 2.75]"); std::process::exit(2); }
    let (dim, base) = lee_fvecs(&rutas[0])?;
    let n = base.len() / dim;
    // La huella da igual aquí: el que regenera es el fichero que se pasa.
    let huella = Huella { programa: "examples/regenera".into(), ..Huella::default() };
    let p = Firmada::new(Pca::entrena(&base, dim, (bpd * dim as f64).round() as usize, 20)?, huella.clone())?;
    let s = capas::entrena_resto(&p, &base)?;
    let dir = env::temp_dir();
    let (rp, rr) = (dir.join(format!("paskiz-regen-{}.pskz", std::process::id())), dir.join(format!("paskiz-regen-{}.pskr", std::process::id())));
    let principal = disco::escribe(&rp, &p, &base)?;
    let modelo = (disco::CABECERA + p.modelo().len()) as u64;
    let por_vector = (principal - modelo) as f64 / n as f64;
    println!("{n} vectores de {dim}D; principal {por_vector:.2} B/vector sin el modelo (x{:.2}), modelo {modelo} B", (4 * dim) as f64 / por_vector);
    println!("{:<40} {:>10} {:>10} {:>12} {:>9}", "regenerado", "idénticos", "en restos", "restos B/vec", "total");
    let a = disco::abre(&rp)?;
    for ruta in &rutas[1..] {
        let t = Instant::now();
        let (dr, regen) = lee_fvecs(ruta)?;
        if dr != dim || regen.len() != base.len() { return Err(format!("{ruta}: no son los mismos vectores que el original").into()); }
        let faltan = capas::no_regenerables(&base, &regen, dim)?;
        let resto = capas::escribe_resto(&rr, &p, &s, &base, Some(&faltan))?;
        // Lo que el resto añade por vector, sin su cabecera ni su modelo, que
        // con pocos vectores pesan más que todo lo demás.
        let fijo = 93 + s.modelo().len() as u64 + 8 * (faltan.len() < n) as u64 * faltan.len() as u64;
        let resto_vec = resto.saturating_sub(fijo) as f64 / n as f64;
        let mut r = Recuperador::new(&a, Some(&rr))?;
        let mut origenes = [0usize; 2];
        for i in 0..n {
            let (v, o) = r.recupera(i, &huella, |out| { out.copy_from_slice(&regen[i * dim..(i + 1) * dim]); Ok(()) })?;
            if !v.iter().zip(&base[i * dim..(i + 1) * dim]).all(|(x, y)| x.to_bits() == y.to_bits()) { return Err(paskiz::Error::Integridad(i).into()); }
            origenes[(o == Origen::Resto) as usize] += 1;
        }
        fs::remove_file(&rr)?;
        let total = por_vector + resto_vec;
        println!("{:<40} {:>9.2}% {:>10} {resto_vec:>12.2} {:>9}  [{} regenerados y {} de restos, exactos; {:.1} s]", ruta.rsplit('/').next().unwrap_or(ruta), 100.0 * (n - faltan.len()) as f64 / n as f64, faltan.len(), format!("x{:.2}", (4 * dim) as f64 / total), origenes[0], origenes[1], t.elapsed().as_secs_f64());
    }
    fs::remove_file(&rp)?;
    Ok(())
}
