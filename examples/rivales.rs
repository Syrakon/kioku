//! Lado kioku del benchmark contra sqlite-vec y LanceDB (`bench/rivales/`).
//!
//! Lee los datos que escribe `bench/rivales/preparar.py` y publica una línea
//! JSON por fase, con las mismas claves que `bench/rivales/motores.py`:
//!
//! ```text
//! cargo run --release --example rivales -- build una    <datos> <trabajo>
//! cargo run --release --example rivales -- query una    <datos> <trabajo> [nprobe]
//! cargo run --release --example rivales -- build muchas <datos> <trabajo>
//! cargo run --release --example rivales -- query muchas <datos> <trabajo>
//! ```
//!
//! Cada fase va en su propio proceso, para que el `VmRSS` de la consulta sea
//! el de abrir y buscar, y no el de construir. Lo orquesta
//! `bench/rivales/correr.py`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kioku::collection::{required_page_size, DEFAULT_CACHE_PAGES};
use kioku::storage::FileStorage;
use kioku::{Chunk, Collection, CollectionOpts, IndexKind, Metric, Options, SearchOpts, SourceRef, Sync, TrainOpts};

type R<T> = Result<T, String>;

const K: usize = 10;
/// Pasadas medidas sobre las consultas, tras una de calentamiento.
const PASSES: usize = 3;
const MUCHAS_BASES: usize = 1_000;
const MUCHAS_N: usize = 200;

fn io<E: std::fmt::Display>(what: &str) -> impl Fn(E) -> String + '_ {
    move |e| format!("{what}: {e}")
}

fn kk(e: kioku::Error) -> String {
    format!("kioku: {e:?}")
}

/// Lee un fichero fvecs o ivecs: filas de `dim: i32` seguidas de `dim`
/// valores de 4 bytes.
fn read_vecs(path: &Path) -> R<(usize, Vec<[u8; 4]>)> {
    let bytes = std::fs::read(path).map_err(io(&path.display().to_string()))?;
    let words: Vec<[u8; 4]> = bytes.as_chunks::<4>().0.to_vec();
    let dim = words.first().map(|w| i32::from_le_bytes(*w)).ok_or_else(|| format!("{} vacío", path.display()))?;
    let dim = usize::try_from(dim).map_err(io("dimensión"))?;
    if dim == 0 || !words.len().is_multiple_of(dim + 1) {
        return Err(format!("{}: tamaño no múltiplo de la fila", path.display()));
    }
    let body = words.chunks_exact(dim + 1).flat_map(|row| row[1..].iter().copied()).collect();
    Ok((dim, body))
}

fn fvecs(path: &Path) -> R<(usize, Vec<Vec<f32>>)> {
    let (dim, words) = read_vecs(path)?;
    Ok((dim, words.chunks_exact(dim).map(|r| r.iter().map(|w| f32::from_le_bytes(*w)).collect()).collect()))
}

/// Un fvecs leído por tandas, sin cargarlo entero: a 1M y 3.072D son
/// 12,3 GB, y `fvecs` llega a tener en RAM tres copias.
struct FvecsStream {
    r: BufReader<File>,
    dim: usize,
    name: String,
}

impl FvecsStream {
    fn open(path: &Path) -> R<Self> {
        let name = path.display().to_string();
        let mut r = BufReader::with_capacity(1 << 20, File::open(path).map_err(io(&name))?);
        let mut head = [0u8; 4];
        r.read_exact(&mut head).map_err(io(&name))?;
        let dim = usize::try_from(i32::from_le_bytes(head)).map_err(io("dimensión"))?;
        if dim == 0 {
            return Err(format!("{name}: dimensión 0"));
        }
        r.seek(SeekFrom::Start(0)).map_err(io(&name))?;
        Ok(Self { r, dim, name })
    }

    /// Hasta `n` filas; vacío al final del fichero.
    fn batch(&mut self, n: usize) -> R<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(n);
        let mut row = vec![0u8; self.dim * 4];
        while out.len() < n && !self.r.fill_buf().map_err(io(&self.name))?.is_empty() {
            let mut head = [0u8; 4];
            self.r.read_exact(&mut head).map_err(io(&self.name))?;
            if usize::try_from(i32::from_le_bytes(head)).ok() != Some(self.dim) {
                return Err(format!("{}: fila {} con otra dimensión", self.name, out.len()));
            }
            self.r.read_exact(&mut row).map_err(io(&self.name))?;
            out.push(row.as_chunks::<4>().0.iter().map(|w| f32::from_le_bytes(*w)).collect());
        }
        Ok(out)
    }
}

fn ivecs(path: &Path) -> R<(usize, Vec<Vec<i32>>)> {
    let (dim, words) = read_vecs(path)?;
    Ok((dim, words.chunks_exact(dim).map(|r| r.iter().map(|w| i32::from_le_bytes(*w)).collect()).collect()))
}

fn rss_bytes() -> u64 {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else { return 0 };
    let kb = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|r| r.trim().trim_end_matches(" kB").trim().parse::<u64>().ok());
    kb.map_or(0, |kb| kb * 1024)
}

fn dir_bytes(path: &Path) -> R<u64> {
    let mut total = 0;
    for e in std::fs::read_dir(path).map_err(io("read_dir"))? {
        let e = e.map_err(io("read_dir"))?;
        let meta = e.metadata().map_err(io("metadata"))?;
        total += if meta.is_dir() { dir_bytes(&e.path())? } else { meta.len() };
    }
    Ok(total)
}

fn engine(dim: usize, sync: Sync) -> Options {
    Options { page_size: required_page_size(dim as u32), sync, cache_pages: DEFAULT_CACHE_PAGES, ..Options::default() }
}

/// Crea una colección con las filas de `batches`, cada tanda en una fuente
/// sin texto, y devuelve sus ids en el orden de las filas. Sin fsync por
/// transacción: los otros dos motores cargan también en bloque.
fn fill<B: AsRef<[Vec<f32>]>>(path: &Path, dim: usize, batches: impl IntoIterator<Item = R<B>>) -> R<(Collection, Vec<u64>)> {
    if path.exists() {
        std::fs::remove_file(path).map_err(io("remove_file"))?;
    }
    let storage = FileStorage::open(path).map_err(kk)?;
    // `KIOKU_METRIC`: `l2` para datos euclídeos como SIFT; coseno por defecto.
    let metric = match std::env::var("KIOKU_METRIC").as_deref() {
        Ok("l2") => Metric::L2,
        Ok("cosine") | Err(_) => Metric::Cosine,
        Ok(other) => return Err(format!("KIOKU_METRIC: {other} no es l2 ni cosine")),
    };
    let mut opts = CollectionOpts::new("all-MiniLM-L6-v2", dim as u32, metric);
    // `KIOKU_BITS`: bits por coordenada del código RaBitQ; sin ella, los de
    // `exrabitq::default_bits`.
    if let Ok(b) = std::env::var("KIOKU_BITS") {
        opts.code_bits = b.parse().map_err(io("KIOKU_BITS"))?;
    }
    let c = Collection::create_with(Box::new(storage), opts, engine(dim, Sync::Never)).map_err(kk)?;
    let mut ids = Vec::new();
    for (s, batch) in batches.into_iter().enumerate() {
        let batch = batch?;
        let chunks: Vec<Chunk<'_>> = batch.as_ref().iter().map(|v| Chunk { embedding: v, text: "", span: (0, 0) }).collect();
        let uri = format!("doc{s}");
        ids.extend(c.insert(&SourceRef { uri: &uri, content_hash: [0; 32], indexed_at: 0 }, &chunks).map_err(kk)?);
    }
    Ok((c, ids))
}

/// `KIOKU_RERANK_RAM`: bytes máximos de int8 en RAM; 0 lee cada candidato
/// del almacenamiento. Al construir, también decide si `train` sube los bits
/// del código (`TrainOpts::disk_bits`).
fn rerank_ram(c: &Collection) -> R<()> {
    if let Ok(m) = std::env::var("KIOKU_RERANK_RAM") {
        c.set_rerank_ram_max(m.parse().map_err(io("KIOKU_RERANK_RAM"))?);
    }
    Ok(())
}

fn una_path(work: &Path) -> PathBuf {
    work.join("una.kioku")
}

fn build_una(data: &Path, work: &Path) -> R<String> {
    let mut base = FvecsStream::open(&data.join("una_base.fvecs"))?;
    let dim = base.dim;
    let t = Instant::now();
    let batches = std::iter::from_fn(|| match base.batch(1000) {
        Ok(b) if b.is_empty() => None,
        r => Some(r),
    });
    let (c, ids) = fill(&una_path(work), dim, batches)?;
    // `KIOKU_INDEX`: `ivf` o `graph` fuerzan el índice; sin ella, `Auto`.
    let index = match std::env::var("KIOKU_INDEX").as_deref() {
        Ok("ivf") => IndexKind::Ivf,
        Ok("graph") => IndexKind::Graph,
        Ok(other) => return Err(format!("KIOKU_INDEX: {other} no es ivf ni graph")),
        Err(_) => IndexKind::Auto,
    };
    rerank_ram(&c)?;
    let report = c.train(&TrainOpts { index, ..TrainOpts::default() }).map_err(kk)?;
    let build = t.elapsed();
    drop(c);
    let ids_bytes: Vec<u8> = ids.iter().flat_map(|i| i.to_le_bytes()).collect();
    std::fs::write(work.join("una.ids"), ids_bytes).map_err(io("ids"))?;
    let disk = std::fs::metadata(una_path(work)).map_err(io("metadata"))?.len();
    Ok(format!(
        "{{\"build_s\": {:.3}, \"disk_bytes\": {disk}, \"vectors\": {}, \"nlist\": {}, \"index\": \"{:?}\", \"code_bits\": {}}}",
        build.as_secs_f64(),
        ids.len(),
        report.nlist,
        report.index,
        report.code_bits
    ))
}

/// Percentiles de latencia en µs, como claves JSON `"pNN_us"` separadas por comas.
fn percentiles(mut lat: Vec<Duration>) -> String {
    lat.sort_unstable();
    let at = |p: usize| lat.get((lat.len() * p / 100).min(lat.len().saturating_sub(1))).map_or(0.0, |d| d.as_secs_f64() * 1e6);
    [50, 90, 95, 99].iter().map(|&p| format!("\"p{p}_us\": {:.1}", at(p))).collect::<Vec<_>>().join(", ")
}

fn query_una(data: &Path, work: &Path, nprobe: Option<u32>) -> R<String> {
    let (_, queries) = fvecs(&data.join("consultas.fvecs"))?;
    let (_, truth) = ivecs(&data.join("verdad.ivecs"))?;
    let ids = std::fs::read(work.join("una.ids")).map_err(io("ids"))?;
    let row_of: HashMap<u64, usize> = ids
        .as_chunks::<8>()
        .0
        .iter()
        .enumerate()
        .map(|(row, b)| (u64::from_le_bytes(*b), row))
        .collect();

    let rss0 = rss_bytes();
    let storage = FileStorage::open(&una_path(work)).map_err(kk)?;
    let c = Collection::open(Box::new(storage)).map_err(kk)?;
    rerank_ram(&c)?;
    let rss_open = rss_bytes();
    // `KIOKU_EF`: anchura de la búsqueda en el grafo, si la base lo tiene.
    let ef = std::env::var("KIOKU_EF").ok().map(|s| s.parse::<u32>().map_err(io("KIOKU_EF"))).transpose()?;
    let opts = SearchOpts { k: K, min_score: Some(f32::NEG_INFINITY), nprobe, ef };

    let mut hits = 0usize;
    #[cfg(feature = "profile")]
    kioku::profile::reset();
    for (q, t) in queries.iter().zip(&truth) {
        let got = c.search(q, &opts).map_err(kk)?;
        hits += got.iter().filter(|h| row_of.get(&h.id).is_some_and(|&r| t.contains(&(r as i32)))).count();
    }
    let recall = hits as f64 / (queries.len() * K) as f64;
    #[cfg(feature = "profile")]
    {
        let prof = kioku::profile::take();
        let n = queries.len() as f64;
        eprintln!("re-rank: {:.1} vectores por consulta", prof.count(kioku::profile::Count::Reranked) as f64 / n);
        eprintln!("candidatos: {:.1} por consulta", prof.count(kioku::profile::Count::Candidates) as f64 / n);
        eprintln!("afinados: {:.1} por consulta", prof.count(kioku::profile::Count::Refined) as f64 / n);
        for p in kioku::profile::Phase::ALL {
            eprintln!("  {}: {:.1} µs", p.name(), prof.nanos(p) as f64 / n / 1000.0);
        }
    }

    let mut lat = Vec::with_capacity(queries.len() * PASSES);
    let t = Instant::now();
    for _ in 0..PASSES {
        for q in &queries {
            let s = Instant::now();
            c.search(q, &opts).map_err(kk)?;
            lat.push(s.elapsed());
        }
    }
    let qps = lat.len() as f64 / t.elapsed().as_secs_f64();
    let rss_end = rss_bytes();
    Ok(format!(
        "{{\"recall\": {recall:.4}, \"qps\": {qps:.1}, {}, \"rss_base\": {rss0}, \"rss_open\": {rss_open}, \"rss_end\": {rss_end}}}",
        percentiles(lat)
    ))
}

fn muchas_path(work: &Path, i: usize) -> PathBuf {
    work.join("muchas").join(format!("{i}.kioku"))
}

fn build_muchas(data: &Path, work: &Path) -> R<String> {
    let (dim, rows) = fvecs(&data.join("muchas_base.fvecs"))?;
    if rows.len() != MUCHAS_BASES * MUCHAS_N {
        return Err(format!("muchas_base tiene {} vectores, no {}", rows.len(), MUCHAS_BASES * MUCHAS_N));
    }
    std::fs::create_dir_all(work.join("muchas")).map_err(io("create_dir"))?;
    let t = Instant::now();
    for (i, base) in rows.chunks(MUCHAS_N).enumerate() {
        fill(&muchas_path(work, i), dim, base.chunks(1000).map(Ok))?;
    }
    let build = t.elapsed();
    let disk = dir_bytes(&work.join("muchas"))?;
    Ok(format!("{{\"build_s\": {:.3}, \"disk_bytes\": {disk}, \"vectors\": {}}}", build.as_secs_f64(), rows.len()))
}

fn query_muchas(data: &Path, work: &Path) -> R<String> {
    let (_, queries) = fvecs(&data.join("consultas.fvecs"))?;
    let (_, order) = ivecs(&data.join("muchas_orden.ivecs"))?;
    let rss0 = rss_bytes();
    let mut bases = Vec::with_capacity(MUCHAS_BASES);
    for i in 0..MUCHAS_BASES {
        let storage = FileStorage::open(&muchas_path(work, i)).map_err(kk)?;
        bases.push(Collection::open(Box::new(storage)).map_err(kk)?);
    }
    let rss_open = rss_bytes();
    let opts = SearchOpts { k: K, min_score: Some(f32::NEG_INFINITY), nprobe: None, ef: None };
    let mut lat = Vec::with_capacity(order.len());
    let t = Instant::now();
    for pair in &order {
        let (b, q) = (pair[0] as usize, pair[1] as usize);
        let s = Instant::now();
        bases[b].search(&queries[q], &opts).map_err(kk)?;
        lat.push(s.elapsed());
    }
    let qps = lat.len() as f64 / t.elapsed().as_secs_f64();
    let rss_end = rss_bytes();
    Ok(format!(
        "{{\"qps\": {qps:.1}, {}, \"rss_base\": {rss0}, \"rss_open\": {rss_open}, \"rss_end\": {rss_end}}}",
        percentiles(lat)
    ))
}

fn run() -> R<String> {
    let args: Vec<String> = std::env::args().collect();
    let [_, phase, scenario, data, work, rest @ ..] = args.as_slice() else {
        return Err("uso: rivales build|query una|muchas <datos> <trabajo> [nprobe]".into());
    };
    let (data, work) = (Path::new(data), Path::new(work));
    std::fs::create_dir_all(work).map_err(io("create_dir"))?;
    let nprobe = rest.first().map(|n| n.parse::<u32>().map_err(io("nprobe"))).transpose()?;
    match (phase.as_str(), scenario.as_str()) {
        ("build", "una") => build_una(data, work),
        ("query", "una") => query_una(data, work, nprobe),
        ("build", "muchas") => build_muchas(data, work),
        ("query", "muchas") => query_muchas(data, work),
        _ => Err(format!("fase o escenario desconocidos: {phase} {scenario}")),
    }
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(line) => {
            println!("{line}");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rivales: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
