//! Prototipo: HNSW en RAM sobre los int8 rotados, contra la verdad exacta.
//!
//! ```text
//! cargo run --release --example hnsw -- <datos> <hilos> <m> <ef_construction> <ef,ef,...>
//! ```
//!
//! `<datos>` es el directorio de `bench/rivales/preparar.py`
//! (`una_base.fvecs`, `consultas.fvecs`, `verdad.ivecs`). Una línea JSON por
//! `ef`, con recall@10 y consultas/s en un hilo.

use std::path::Path;
use std::time::Instant;

use kioku::collection::hnsw::{Codes, Hnsw, Params, Scratch};
use kioku::collection::DEFAULT_SEED;
use kioku::quant::{int8, Rotation};
use kioku::Metric;

type R<T> = Result<T, String>;

const K: usize = 10;
const PASSES: usize = 3;

fn read_vecs(path: &Path) -> R<(usize, Vec<[u8; 4]>)> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let words: Vec<[u8; 4]> = bytes.as_chunks::<4>().0.to_vec();
    let dim = words.first().map(|w| i32::from_le_bytes(*w)).ok_or("vacío")?;
    let dim = usize::try_from(dim).map_err(|e| e.to_string())?;
    if dim == 0 || !words.len().is_multiple_of(dim + 1) {
        return Err(format!("{}: tamaño no múltiplo de la fila", path.display()));
    }
    Ok((dim, words.chunks_exact(dim + 1).flat_map(|r| r[1..].iter().copied()).collect()))
}

fn fvecs(path: &Path) -> R<(usize, Vec<Vec<f32>>)> {
    let (dim, w) = read_vecs(path)?;
    Ok((dim, w.chunks_exact(dim).map(|r| r.iter().map(|x| f32::from_le_bytes(*x)).collect()).collect()))
}

fn ivecs(path: &Path) -> R<Vec<Vec<i32>>> {
    let (dim, w) = read_vecs(path)?;
    Ok(w.chunks_exact(dim).map(|r| r.iter().map(|x| i32::from_le_bytes(*x)).collect()).collect())
}

fn rss_mib() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines().find_map(|l| l.strip_prefix("VmRSS:")).and_then(|r| r.trim().trim_end_matches(" kB").trim().parse::<u64>().ok()).map_or(0, |kb| kb / 1024)
}

/// Normaliza y rota, como hace la colección con coseno.
fn prepare(rot: &Rotation, v: &[f32]) -> R<Vec<f32>> {
    let mut v = v.to_vec();
    kioku::quant::normalize(&mut v);
    rot.apply_vec(&v).map_err(|e| format!("{e:?}"))
}

fn run() -> R<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, data, threads, m, efc, efs] = args.as_slice() else {
        return Err("uso: hnsw <datos> <hilos> <m> <ef_construction> <ef,ef,...>".into());
    };
    let data = Path::new(data);
    let num = |s: &str| s.parse::<usize>().map_err(|e| format!("{s}: {e}"));
    let (threads, m, efc) = (num(threads)?, num(m)?, num(efc)?);
    let efs: Vec<usize> = efs.split(',').map(num).collect::<R<_>>()?;

    let (dim, rows) = fvecs(&data.join("una_base.fvecs"))?;
    let (_, queries) = fvecs(&data.join("consultas.fvecs"))?;
    let truth = ivecs(&data.join("verdad.ivecs"))?;
    let rot = Rotation::new(dim, DEFAULT_SEED).map_err(|e| format!("{e:?}"))?;
    let pdim = rot.padded_dim();
    let mut vecs = Vec::with_capacity(rows.len() * int8::encoded_len(pdim));
    for r in &rows {
        vecs.extend(int8::encode(&prepare(&rot, r)?, pdim).map_err(|e| format!("{e:?}"))?);
    }
    drop(rows);
    let qs: Vec<Vec<f32>> = queries.iter().map(|q| prepare(&rot, q)).collect::<R<_>>()?;

    // El grafo se guarda junto a los datos y se reutiliza si ya existe y
    // se puede leer (si no, por ejemplo con un formato anterior, se rehace).
    let t = Instant::now();
    let cache = data.join(format!("hnsw-m{m}-efc{efc}.bin"));
    let g = match std::fs::read(&cache).ok().and_then(|bytes| Hnsw::from_bytes(&bytes).ok()) {
        Some(g) => g,
        None => {
            let p = Params { m, ef_construction: efc, ..Params::default() };
            let g = Hnsw::build(&vecs, pdim, Metric::Cosine, &p, threads).map_err(|e| format!("{e:?}"))?;
            std::fs::write(&cache, g.to_bytes()).map_err(|e| format!("{}: {e}", cache.display()))?;
            g
        }
    };
    println!(
        "{{\"build_s\": {:.1}, \"n\": {}, \"graph_mib\": {:.1}, \"vecs_mib\": {:.1}, \"rss_mib\": {}}}",
        t.elapsed().as_secs_f64(),
        g.len(),
        g.bytes() as f64 / 1048576.0,
        vecs.len() as f64 / 1048576.0,
        rss_mib()
    );

    // `HNSW_BITS=1`: recorre el grafo con los códigos de 1 bit.
    let codes = if std::env::var_os("HNSW_BITS").is_some() {
        let nc = std::env::var("HNSW_NC").ok().and_then(|s| s.parse().ok()).unwrap_or(256);
        let t = Instant::now();
        let c = Codes::build(&vecs, pdim, Metric::Cosine, nc, 7, threads).map_err(|e| format!("{e:?}"))?;
        eprintln!("códigos: {nc} centroides en {:.1} s", t.elapsed().as_secs_f64());
        println!("{{\"codes_mib\": {:.1}, \"concentration\": {:.3}}}", c.bytes() as f64 / 1048576.0, c.concentration());
        Some(c)
    } else {
        None
    };
    let find = |q: &[f32], ef: usize, st: &mut Scratch| match &codes {
        Some(c) => {
            // Estimación con los bits y puntuación exacta con el int8.
            let len = int8::encoded_len(pdim);
            let mut found: Vec<(u32, f32)> = g
                .walk(c, q, ef, st)
                .into_iter()
                .map(|(i, _)| {
                    let at = i as usize * len;
                    let s = int8::Int8::parse(&vecs[at..at + len], pdim).map_or(f32::NEG_INFINITY, |v| v.dot_fast(q));
                    (i, s)
                })
                .collect();
            found.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
            found.truncate(K);
            found
        }
        None => g.search(&vecs, pdim, q, K, ef, st),
    };
    let mut st = Scratch::new(g.len());
    for ef in efs {
        st.evals = 0;
        let mut hits = 0usize;
        for (q, t) in qs.iter().zip(&truth) {
            let got = find(q, ef, &mut st);
            hits += got.iter().filter(|(i, _)| t[..K].contains(&(*i as i32))).count();
        }
        let t = Instant::now();
        for _ in 0..PASSES {
            for q in &qs {
                std::hint::black_box(find(q, ef, &mut st));
            }
        }
        let qps = (PASSES * qs.len()) as f64 / t.elapsed().as_secs_f64();
        println!("{{\"ef\": {ef}, \"recall\": {:.4}, \"qps\": {qps:.0}, \"evals\": {}}}", hits as f64 / (qs.len() * K) as f64, st.evals / ((PASSES + 1) * qs.len()) as u64);
        st.evals = 0;
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hnsw: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
