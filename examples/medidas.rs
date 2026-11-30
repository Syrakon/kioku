//! Fase 4 de `docs/diseno-vectorial.md`: las medidas que sustituyen a los
//! *estimado* del diseño.
//!
//! ```text
//! cargo run --release --example medidas            # D = 384, 768, 1024
//! cargo run --release --example medidas -- 768     # solo una dimensión
//! KIOKU_N=20000 cargo run --release --example medidas
//! ```
//!
//! Para cada dimensión mide:
//!
//! - **Disco**: bytes de fichero por vector, con y sin re-rank, sin texto.
//! - **Consulta**: latencia p50/p99 y lecturas al almacenamiento (llamadas a
//!   `read_at` y bytes) por consulta, en plano y en IVF, con la caché de
//!   páginas por defecto (4 páginas) y el fichero ya en la caché del sistema
//!   operativo. Las lecturas son las que llegarían al disco con la caché del
//!   sistema fría.
//! - **RAM por base abierta**: `VmRSS` de un proceso hijo recién arrancado
//!   que abre `RAM_BASES` bases, en frío (recién abiertas) y en caliente
//!   (tras una búsqueda en cada una), dividido entre el número de bases. Un
//!   proceso por medición, por lo que explica `tests/ram_size.rs`: en el
//!   mismo proceso el asignador reaprovecha arena y el número sale
//!   imposiblemente bajo.
//!
//! Los datos son sintéticos con la misma estructura que `tests/ivf.rs`
//! (racimos en 16 dimensiones intrínsecas proyectados a `D`, más ruido). El
//! recall con embeddings reales queda para cuando griu elija modelo: aquí se
//! mide coste, que depende de `D` y `N`, no de qué significan los vectores.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kioku::collection::ivf::default_nprobe;
use kioku::collection::required_page_size;
use kioku::storage::FileStorage;
use kioku::{Chunk, Collection, CollectionOpts, Metric, Options, SearchOpts, SourceRef, Storage, Sync, TrainOpts};

/// Vectores de la base grande. 100.000 es el tamaño del criterio de la
/// fase 3 y el orden de magnitud de una base de proyecto de griu.
const DEFAULT_N: usize = 100_000;
/// Tamaño del umbral plano → IVF: se mide también ahí para la fase 5.
const THRESHOLD_N: usize = 20_000;
const QUERIES: usize = 200;
const K: usize = 10;
/// Bases abiertas a la vez en el hijo de RAM, y vectores en cada una.
const RAM_BASES: usize = 64;
const RAM_VECTORS: usize = 2_000;

enum Fail {
    Kioku(kioku::Error),
    Io(std::io::Error),
    Msg(String),
}

impl From<kioku::Error> for Fail {
    fn from(e: kioku::Error) -> Self {
        Fail::Kioku(e)
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail::Io(e)
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Kioku(e) => write!(f, "kioku: {e:?}"),
            Fail::Io(e) => write!(f, "E/S: {e}"),
            Fail::Msg(m) => f.write_str(m),
        }
    }
}

type R<T> = Result<T, Fail>;

// --- Datos -----------------------------------------------------------------

struct Gen(u64);

impl Gen {
    fn uniform(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    fn normal(&mut self) -> f64 {
        let (u1, u2) = (self.uniform(), self.uniform());
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }
}

/// Los mismos parámetros que `tests/ivf.rs::lowrank`: 16 dimensiones
/// intrínsecas, 1.000 racimos, dispersión 0,5 y ruido 0,1.
struct LowRank {
    proj: Vec<Vec<f32>>,
    centers: Vec<Vec<f64>>,
    g: Gen,
}

impl LowRank {
    const INTRINSIC: usize = 16;
    const CLUSTERS: usize = 1000;
    const SPREAD: f64 = 0.5;
    const NOISE: f64 = 0.1;

    fn new(dim: usize, seed: u64) -> Self {
        let mut g = Gen(seed);
        let proj = (0..dim).map(|_| (0..Self::INTRINSIC).map(|_| g.normal() as f32).collect()).collect();
        let centers = (0..Self::CLUSTERS).map(|_| (0..Self::INTRINSIC).map(|_| g.normal()).collect()).collect();
        Self { proj, centers, g }
    }

    /// Mismos racimos y proyección que `new(dim, seed)`, con otra secuencia
    /// de puntos: las consultas salen de la distribución de los datos sin
    /// coincidir con ninguno.
    fn other_stream(dim: usize, seed: u64, stream: u64) -> Self {
        let mut s = Self::new(dim, seed);
        s.g = Gen(stream);
        s
    }

    fn point(&mut self) -> Vec<f32> {
        let c = (self.g.uniform() * Self::CLUSTERS as f64) as usize % Self::CLUSTERS;
        let z: Vec<f32> = (0..Self::INTRINSIC)
            .map(|i| (self.centers[c][i] + Self::SPREAD * self.g.normal()) as f32)
            .collect();
        let mut out = Vec::with_capacity(self.proj.len());
        for row in &self.proj {
            let x: f32 = row.iter().zip(&z).map(|(a, b)| a * b).sum();
            out.push((f64::from(x) + Self::NOISE * self.g.normal()) as f32);
        }
        out
    }
}

// --- Almacenamiento que cuenta lecturas ------------------------------------

struct Counting {
    inner: FileStorage,
    reads: AtomicU64,
    bytes: AtomicU64,
}

impl Counting {
    fn new(inner: FileStorage) -> Self {
        Self { inner, reads: AtomicU64::new(0), bytes: AtomicU64::new(0) }
    }

    fn snapshot(&self) -> (u64, u64) {
        (self.reads.load(Ordering::Relaxed), self.bytes.load(Ordering::Relaxed))
    }
}

impl Storage for Counting {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> kioku::Result<()> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.inner.read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> kioku::Result<()> {
        self.inner.write_at(offset, buf)
    }

    fn sync(&self) -> kioku::Result<()> {
        self.inner.sync()
    }

    fn len(&self) -> kioku::Result<u64> {
        self.inner.len()
    }

    fn truncate(&self, len: u64) -> kioku::Result<()> {
        self.inner.truncate(len)
    }
}

// --- Construcción ----------------------------------------------------------

fn engine(dim: usize) -> Options {
    // Sin fsync al construir: el tamaño del fichero y lo que se lee luego no
    // dependen de la sincronización, y con `Commit` el banco tarda minutos
    // en esperar al disco.
    Options { page_size: required_page_size(dim as u32), sync: Sync::Never, ..Options::default() }
}

fn fresh_file(path: &Path) -> R<FileStorage> {
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(FileStorage::open(path)?)
}

/// Crea una colección en `path` con `n` vectores de `data`, en fuentes de
/// 1.000 vectores, y devuelve el tiempo de llenado.
fn build(path: &Path, dim: usize, n: usize, rerank: bool, data: &mut LowRank) -> R<Duration> {
    let opts = CollectionOpts { rerank, ..CollectionOpts::new("sintetico", dim as u32, Metric::Cosine) };
    let c = Collection::create_with(Box::new(fresh_file(path)?), opts, engine(dim))?;
    let t = Instant::now();
    let mut done = 0;
    while done < n {
        let batch: Vec<Vec<f32>> = (0..(n - done).min(1000)).map(|_| data.point()).collect();
        let chunks: Vec<Chunk<'_>> = batch.iter().map(|v| Chunk { embedding: v, text: "", span: (0, 0) }).collect();
        let uri = format!("doc{done}");
        c.insert(&SourceRef { uri: &uri, content_hash: [0; 32], indexed_at: 0 }, &chunks)?;
        done += batch.len();
    }
    Ok(t.elapsed())
}

fn file_len(path: &Path) -> R<u64> {
    Ok(std::fs::metadata(path)?.len())
}

// --- Consultas -------------------------------------------------------------

struct QueryStats {
    p50: Duration,
    p99: Duration,
    reads: f64,
    kib: f64,
    ids: Vec<Vec<u64>>,
}

fn run_queries(c: &Collection, counter: &Counting, queries: &[Vec<f32>], nprobe: Option<u32>) -> R<QueryStats> {
    let opts = SearchOpts { k: K, min_score: None, nprobe };
    // Una pasada de calentamiento: la caché del sistema operativo ya tiene
    // el fichero; esta deja la caché de páginas de la base en régimen.
    for q in queries.iter().take(10) {
        c.search(q, &opts)?;
    }
    let (r0, b0) = counter.snapshot();
    let mut times = Vec::with_capacity(queries.len());
    let mut ids = Vec::with_capacity(queries.len());
    for q in queries {
        let t = Instant::now();
        let hits = c.search(q, &opts)?;
        times.push(t.elapsed());
        ids.push(hits.iter().map(|h| h.id).collect());
    }
    let (r1, b1) = counter.snapshot();
    times.sort();
    let pct = |p: f64| times[((times.len() as f64 * p) as usize).min(times.len() - 1)];
    let n = queries.len() as f64;
    Ok(QueryStats {
        p50: pct(0.50),
        p99: pct(0.99),
        reads: (r1 - r0) as f64 / n,
        kib: (b1 - b0) as f64 / n / 1024.0,
        ids,
    })
}

fn recall(got: &[Vec<u64>], truth: &[Vec<u64>]) -> f64 {
    let hit: usize = got.iter().zip(truth).map(|(g, t)| g.iter().filter(|id| t.contains(id)).count()).sum();
    let total: usize = truth.iter().map(Vec::len).sum();
    hit as f64 / total.max(1) as f64
}

fn ms(d: Duration) -> String {
    format!("{:.2} ms", d.as_secs_f64() * 1000.0)
}

/// Plano frente a IVF sobre una base de `n` vectores ya construida en `path`.
fn measure_queries(path: &Path, dim: usize, n: usize) -> R<()> {
    let counter = Arc::new(Counting::new(FileStorage::open(path)?));
    let c = Collection::open_with(Box::new(counter.clone()), engine(dim))?;
    let mut qgen = LowRank::other_stream(dim, 7, 0x5EED);
    let queries: Vec<Vec<f32>> = (0..QUERIES).map(|_| qgen.point()).collect();

    let flat = run_queries(&c, &counter, &queries, None)?;
    println!(
        "  N={n:>6} plana: p50 {} p99 {}  {:.1} lecturas ({:.0} KiB) por consulta",
        ms(flat.p50),
        ms(flat.p99),
        flat.reads,
        flat.kib
    );

    let t = Instant::now();
    let report = c.train(&TrainOpts::default())?;
    let train = t.elapsed();
    let nprobe = default_nprobe(report.nlist);
    println!("  N={n:>6} entrenar: {} (nlist {}, mayor lista {})", ms(train), report.nlist, report.largest_list);
    for probe in [8, nprobe] {
        let ivf = run_queries(&c, &counter, &queries, Some(probe))?;
        println!(
            "  N={n:>6} IVF nprobe {probe:>3}: p50 {} p99 {}  {:.1} lecturas ({:.0} KiB)  recall@{K} {:.3}",
            ms(ivf.p50),
            ms(ivf.p99),
            ivf.reads,
            ivf.kib,
            recall(&ivf.ids, &flat.ids)
        );
    }
    let after = file_len(path)?;
    c.db().reclaim_tail()?;
    let reclaimed = file_len(path)?;
    // `train` reescribe todos los códigos en una transacción: con
    // copy-on-write las páginas viejas quedan libres para escrituras
    // posteriores, pero el fichero no encoge salvo lo que haya en la cola.
    println!(
        "  N={n:>6} fichero tras entrenar: {:.0} B/vector, {:.0} tras reclaim_tail",
        after as f64 / n as f64,
        reclaimed as f64 / n as f64
    );
    Ok(())
}

// --- RAM -------------------------------------------------------------------

fn rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let rest = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let kb: u64 = rest.trim().trim_end_matches(" kB").trim().parse().ok()?;
    Some(kb * 1024)
}

fn ram_path(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("{i}.kioku"))
}

/// Hijo: abre las bases de `dir`, publica RSS en frío y en caliente.
fn ram_child(dir: &Path, dim: usize) -> R<()> {
    let base = rss_bytes().ok_or_else(|| Fail::Msg("sin /proc/self/status".into()))?;
    let mut open = Vec::with_capacity(RAM_BASES);
    for i in 0..RAM_BASES {
        open.push(Collection::open_with(Box::new(FileStorage::open(&ram_path(dir, i))?), engine(dim))?);
    }
    let cold = rss_bytes().unwrap_or(base).saturating_sub(base);
    let q = LowRank::new(dim, 99).point();
    for c in &open {
        c.search(&q, &SearchOpts { k: K, min_score: None, nprobe: None })?;
    }
    let warm = rss_bytes().unwrap_or(base).saturating_sub(base);
    println!("KIOKU_RAM cold={cold} warm={warm}");
    Ok(())
}

fn ram_in_child(dir: &Path, dim: usize) -> R<(f64, f64)> {
    let out = std::process::Command::new(std::env::current_exe()?)
        .arg("ram-child")
        .arg(dir)
        .arg(dim.to_string())
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find_map(|l| l.strip_prefix("KIOKU_RAM ")).ok_or_else(|| {
        Fail::Msg(format!("el hijo no publicó resultado ({}): {}", out.status, String::from_utf8_lossy(&out.stderr)))
    })?;
    let field = |name: &str| -> R<f64> {
        line.split_whitespace()
            .find_map(|f| f.strip_prefix(name))
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v as f64 / RAM_BASES as f64)
            .ok_or_else(|| Fail::Msg(format!("campo {name} ausente en {line:?}")))
    };
    Ok((field("cold=")?, field("warm=")?))
}

fn measure_ram(work: &Path, dim: usize) -> R<()> {
    for trained in [false, true] {
        let dir = work.join(format!("ram-{dim}-{}", if trained { "ivf" } else { "plana" }));
        std::fs::create_dir_all(&dir)?;
        for i in 0..RAM_BASES {
            let path = ram_path(&dir, i);
            let mut data = LowRank::new(dim, 1000 + i as u64);
            build(&path, dim, RAM_VECTORS, true, &mut data)?;
            if trained {
                let c = Collection::open_with(Box::new(FileStorage::open(&path)?), engine(dim))?;
                c.train(&TrainOpts::default())?;
            }
        }
        let (cold, warm) = ram_in_child(&dir, dim)?;
        println!(
            "  RAM por base abierta ({}, {RAM_BASES} bases de {RAM_VECTORS}): fría {:.1} KiB, tras buscar {:.1} KiB",
            if trained { "IVF" } else { "plana" },
            cold / 1024.0,
            warm / 1024.0
        );
    }
    Ok(())
}

// --- Principal -------------------------------------------------------------

fn measure_dim(work: &Path, dim: usize, n: usize) -> R<()> {
    println!(
        "D = {dim} (página {} B, padded {})",
        required_page_size(dim as u32),
        kioku::quant::padded_dim(dim)
    );

    let small = work.join(format!("sin-rerank-{dim}.kioku"));
    build(&small, dim, THRESHOLD_N, false, &mut LowRank::new(dim, 7))?;
    println!("  disco sin re-rank: {:.0} B/vector", file_len(&small)? as f64 / THRESHOLD_N as f64);
    std::fs::remove_file(&small)?;

    for size in [THRESHOLD_N, n] {
        let path = work.join(format!("base-{dim}-{size}.kioku"));
        let fill = build(&path, dim, size, true, &mut LowRank::new(dim, 7))?;
        println!(
            "  N={size:>6} disco con re-rank: {:.0} B/vector (llenar {:.1} s)",
            file_len(&path)? as f64 / size as f64,
            fill.as_secs_f64()
        );
        measure_queries(&path, dim, size)?;
        std::fs::remove_file(&path)?;
        if size == n {
            break;
        }
    }

    measure_ram(work, dim)?;
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("medidas: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> R<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("ram-child") {
        let dir = args.get(2).ok_or_else(|| Fail::Msg("falta el directorio".into()))?;
        let dim = args.get(3).and_then(|d| d.parse().ok()).ok_or_else(|| Fail::Msg("falta D".into()))?;
        return ram_child(Path::new(dir), dim);
    }

    let n = match std::env::var("KIOKU_N") {
        Ok(v) => v.parse().map_err(|_| Fail::Msg(format!("KIOKU_N no es un número: {v}")))?,
        Err(_) => DEFAULT_N,
    };
    let dims: Vec<usize> = if args.len() > 1 {
        args[1..].iter().map(|a| a.parse().map_err(|_| Fail::Msg(format!("D no válida: {a}")))).collect::<R<_>>()?
    } else {
        vec![384, 768, 1024]
    };

    let work = std::env::temp_dir().join(format!("kioku-medidas-{}", std::process::id()));
    std::fs::create_dir_all(&work)?;
    let result = dims.iter().try_for_each(|&dim| measure_dim(&work, dim, n));
    // Se limpia también si una medida falló; el error que se devuelve es el
    // de la medida, que es el que importa.
    let cleanup = std::fs::remove_dir_all(&work);
    result?;
    cleanup?;
    Ok(())
}
