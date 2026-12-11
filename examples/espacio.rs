//! Desglose del espacio de una base por namespace: registros, bytes de clave
//! y de valor, frente al tamaño del fichero.
//!
//! `cargo run --release --example espacio -- <base.kioku>`

use kioku::storage::FileStorage;
use kioku::Collection;

const NAMES: [&str; 15] =
    ["?", "META", "CENTROIDS", "CODES", "VECS", "PAYLOAD", "SOURCES", "SOURCE_URI", "SOURCE_IDS", "LISTS", "TERMS", "POSTINGS", "GRAPH", "REGION", "SOURCE_RANGE"];

fn main() -> Result<(), String> {
    let path = std::env::args().nth(1).ok_or("falta la ruta de la base")?;
    let file = std::fs::metadata(&path).map_err(|e| format!("{e:?}"))?.len();
    let c = Collection::open(Box::new(FileStorage::open(path.as_ref()).map_err(|e| format!("{e:?}"))?)).map_err(|e| format!("{e:?}"))?;
    let tx = c.db().begin_read();
    let mut n = 0u64;
    let mut cur = tx.scan(9, &[], &[0xff; 9]).map_err(|e| format!("{e:?}"))?;
    while cur.next().map_err(|e| format!("{e:?}"))?.is_some() {
        n += 1;
    }
    let n = n.max(1);
    println!("fichero {file} B, {n} vectores (LISTS), {:.1} B/vector, {} bits", file as f64 / n as f64, c.code_bits().map_err(|e| format!("{e:?}"))?);
    println!("{:<11} {:>9} {:>11} {:>12} {:>9}", "ns", "registros", "claves B", "valores B", "B/vector");
    let mut total = 0u64;
    for (ns, name) in NAMES.iter().enumerate().skip(1) {
        let (mut k, mut v, mut r) = (0u64, 0u64, 0u64);
        let mut cur = tx.scan(ns as u8, &[], &[0xff; 64]).map_err(|e| format!("{e:?}"))?;
        while let Some((key, val)) = cur.next().map_err(|e| format!("{e:?}"))? {
            k += key.len() as u64;
            v += val.len() as u64;
            r += 1;
        }
        if r > 0 {
            total += k + v;
            println!("{name:<11} {r:>9} {k:>11} {v:>12} {:>9.1}", (k + v) as f64 / n as f64);
        }
    }
    println!("datos {total} B ({:.1} B/vector); resto {:.1} B/vector", total as f64 / n as f64, (file - total) as f64 / n as f64);
    Ok(())
}
