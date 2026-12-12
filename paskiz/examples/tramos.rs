//! Tamaño en disco por vector y tramos superados, con datos reales.
//!
//! `cargo run --release --example tramos -- <base.fvecs> <consultas.fvecs> [n_base] [n_entreno]`
//!
//! Lee los `n_base` primeros vectores (100.000 por defecto), calcula el top-10
//! exacto por coseno y entrena cada códec con los `n_entreno` primeros
//! (20.000). Cada códec escribe la base en un fichero temporal; se mide el
//! fichero y el recall@10 sobre lo que se lee de vuelta.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::time::Instant;

use paskiz::bf16::Bf16;
use paskiz::escalar::Escalar;
use paskiz::pca::Pca;
use paskiz::sinperdida::SinPerdida;
use paskiz::medida::{self, Resultado};
use paskiz::{Codec, RECALL_MIN, TRAMOS, superados};

const K: usize = 10;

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
    if a.len() < 3 {
        eprintln!("uso: tramos <base.fvecs> <consultas.fvecs> [n_base = 100000] [n_entreno = 20000]");
        std::process::exit(2);
    }
    let nb: usize = a.get(3).map(|s| s.parse()).transpose()?.unwrap_or(100_000);
    let ne: usize = a.get(4).map(|s| s.parse()).transpose()?.unwrap_or(20_000);
    let (dim, mut base) = lee_fvecs(&a[1], nb)?;
    let (dq, mut consultas) = lee_fvecs(&a[2], usize::MAX)?;
    if dq != dim { return Err(format!("consultas de {dq}D, base de {dim}D").into()); }
    medida::normaliza(&mut base, dim);
    medida::normaliza(&mut consultas, dim);
    let n = base.len() / dim;
    let entreno = &base[..ne.min(n) * dim];
    let t = Instant::now();
    let verdad = medida::top_k(&base, &consultas, dim, K)?;
    println!("{n} vectores de {dim}D, {} consultas, verdad en {:.1} s\n", consultas.len() / dim, t.elapsed().as_secs_f64());

    let mut codecs: Vec<Box<dyn Codec>> = vec![Box::new(Bf16::new(dim)?)];
    for b in [8, 5, 4, 3, 2, 1] { codecs.push(Box::new(Escalar::entrena(entreno, dim, b, 20)?)); }
    // L2: presupuestos en bits por dimensión; x10 son 3,2 y x16, 2.
    // PASKIZ_BPD=3,2.75 cambia la lista de presupuestos.
    let bpds: Vec<f64> = match env::var("PASKIZ_BPD") {
        Ok(v) => v.split(',').map(|x| x.trim().parse()).collect::<Result<_, _>>()?,
        Err(_) => vec![4.0, 3.5, 3.2, 3.0, 2.5, 2.0, 1.5, 1.0],
    };
    for bpd in bpds {
        let t = Instant::now();
        let c = Pca::entrena(entreno, dim, (bpd * dim as f64).round() as usize, 20)?;
        eprintln!("{} entrenado en {:.1} s", c.nombre(), t.elapsed().as_secs_f64());
        codecs.push(Box::new(c));
    }
    // Línea sin pérdida: solo contexto, y con predicción lineal.
    for pred in [false, true] {
        let t = Instant::now();
        let c = SinPerdida::entrena(entreno, dim, pred)?;
        eprintln!("{} entrenado en {:.1} s", c.nombre(), t.elapsed().as_secs_f64());
        codecs.push(Box::new(c));
    }
    // PASKIZ_SOLO=pca,lloyd-4b deja solo los códecs cuyo nombre empiece así.
    if let Ok(solo) = env::var("PASKIZ_SOLO") {
        let p: Vec<&str> = solo.split(',').collect();
        codecs.retain(|c| p.iter().any(|x| c.nombre().starts_with(x)));
    }

    println!("float32: {} B por vector\n", 4 * dim);
    println!("{:<12} {:>12} {:>9} {:>7} {:>8} {:>10} {:>6}  tramos", "códec", "fichero", "B/vec", "ratio", "recall", "GB a 1000M", "s");
    let mut res: Vec<Resultado> = Vec::new();
    for c in &codecs {
        let ruta = env::temp_dir().join(format!("paskiz-{}-{}.pskz", c.nombre(), std::process::id()));
        let r = medida::evalua(c.as_ref(), &ruta, &base, &consultas, &verdad, K)?;
        fs::remove_file(&ruta)?;
        let t: Vec<_> = superados(dim, r.bytes(), r.recall).map(|t| t.nombre).collect();
        println!("{:<12} {:>12} {:>9.2} {:>7.2} {:>8.4} {:>10.1} {:>6.1}  {}", r.nombre, r.disco, r.bytes(), r.ratio(), r.recall, r.gb_con(1_000_000_000), r.segundos, t.join(" "));
        res.push(r);
    }

    // Por tramo: el fichero más pequeño que mantiene el recall.
    let mejor = res.iter().filter(|r| r.recall >= RECALL_MIN).min_by(|x, y| x.bytes().total_cmp(&y.bytes()));
    println!("\ntramo  objetivo B/vec  más pequeño con recall ≥ {RECALL_MIN}   estado");
    for t in &TRAMOS {
        let obj = t.bytes(dim);
        let estado = match mejor {
            Some(r) if r.bytes() <= obj => "superado".to_string(),
            Some(r) => format!("faltan {:.1} B", r.bytes() - obj),
            None => "sin códec válido".to_string(),
        };
        let m = mejor.map_or("-".to_string(), |r| format!("{} ({:.2} B)", r.nombre, r.bytes()));
        let papel = if t.papel == "tramo" { String::new() } else { format!("  [{}]", t.papel) };
        println!("{:<6} {:>15.1}  {:<30} {estado}{papel}", t.nombre, obj, m);
    }
    Ok(())
}
