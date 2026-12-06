//! Fase 4 de `docs/diseno-vectorial.md`: las medidas que sustituyen a los
//! *estimado* del diseño.
//!
//! ```text
//! cargo run --release --example medidas            # D = 384, 768, 1024
//! cargo run --release --example medidas -- 768     # solo una dimensión
//! KIOKU_N=20000 cargo run --release --example medidas
//!
//! # Banco de la búsqueda (fase 5): base guardada y desglose por fases
//! cargo run --release --features profile --example medidas -- search [D...] [--rebuild]
//! ```
//!
//! El modo `search` (D = 768 por defecto) construye una sola vez la base de
//! `KIOKU_N` vectores ya entrenada, con su verdad exacta, en
//! `target/kioku-fixtures` (o `KIOKU_FIXTURES`), y en las siguientes corridas
//! solo mide la búsqueda: p50, p99, consultas/s por hilo, recall frente al
//! top-k exacto y frente a la búsqueda plana, y lecturas por consulta. Con
//! la feature `profile` añade el desglose por fase de `kioku::profile`, sin
//! el coste de las marcas. Cada cifra se compara con la corrida anterior
//! de la misma configuración. `KIOKU_NPROBE` y `KIOKU_PASSES` (5 pasadas por
//! defecto sobre las 200 consultas) cambian la medida. Con
//! `KIOKU_THREADS=1,2,4,8` mide además el escalado con varios hilos: todos
//! sobre la misma `Collection` y cada uno con la suya sobre el mismo
//! fichero, para separar la contención dentro de la base del límite de la
//! máquina. `KIOKU_THREAD_MODES=compartida` (o `una`) mide solo uno de
//! los dos, para perfilarlo aparte.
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
use kioku::collection::{required_page_size, DEFAULT_CACHE_PAGES};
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
    // en esperar al disco. La caché, la misma que da `Collection::create`.
    Options {
        page_size: required_page_size(dim as u32),
        sync: Sync::Never,
        cache_pages: DEFAULT_CACHE_PAGES,
        ..Options::default()
    }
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

// --- Modo `search`: banco de la búsqueda para la fase 5 --------------------
//
// La base de `n` vectores, ya entrenada, se guarda en `fixtures_dir()` y se
// reutiliza entre corridas: construirla y entrenarla es casi todo el tiempo
// del banco completo, y para iterar sobre la búsqueda solo hace falta medir
// la búsqueda. Junto a la base va `.truth` con, por consulta, los `K` ids
// exactos (coseno en f32 sobre los vectores originales) y los que devolvió
// la búsqueda plana antes de entrenar. `.truth` se escribe al final: si
// falta, la base está a medias y se reconstruye.
//
// Si cambia el formato en disco o `train`, la base guardada ya no vale:
// `--rebuild` la rehace. Si no se puede abrir, se rehace sola.

const FIXTURE_VERSION: &str = "kioku-fixture v1";
/// Pasadas sobre las `QUERIES` consultas en el modo `search`.
const DEFAULT_PASSES: usize = 5;

fn fixtures_dir() -> PathBuf {
    match std::env::var_os("KIOKU_FIXTURES") {
        Some(d) => PathBuf::from(d),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("kioku-fixtures"),
    }
}

fn env_usize(name: &str) -> R<Option<usize>> {
    match std::env::var(name) {
        Ok(v) => v.parse().map(Some).map_err(|_| Fail::Msg(format!("{name} no es un número: {v}"))),
        Err(_) => Ok(None),
    }
}

fn queries_for(dim: usize) -> Vec<Vec<f32>> {
    let mut qgen = LowRank::other_stream(dim, 7, 0x5EED);
    (0..QUERIES).map(|_| qgen.point()).collect()
}

fn unit(v: &[f32]) -> Vec<f32> {
    let n = v.iter().map(|x| f64::from(*x) * f64::from(*x)).sum::<f64>().sqrt() as f32;
    v.iter().map(|x| x / n).collect()
}

struct Truth {
    exact: Vec<Vec<u64>>,
    flat: Vec<Vec<u64>>,
}

impl Truth {
    fn header(dim: usize, n: usize) -> String {
        format!("{FIXTURE_VERSION} dim={dim} n={n} k={K} queries={QUERIES}")
    }

    fn save(&self, path: &Path, dim: usize, n: usize) -> R<()> {
        let ids = |v: &[u64]| v.iter().map(u64::to_string).collect::<Vec<_>>().join(" ");
        let mut out = Self::header(dim, n);
        out.push('\n');
        for (e, f) in self.exact.iter().zip(&self.flat) {
            out.push_str(&format!("{}|{}\n", ids(e), ids(f)));
        }
        Ok(std::fs::write(path, out)?)
    }

    /// `None` si falta o es de otra versión o de otros parámetros.
    fn load(path: &Path, dim: usize, n: usize) -> R<Option<Truth>> {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Ok(None);
        };
        let mut lines = text.lines();
        if lines.next() != Some(Self::header(dim, n).as_str()) {
            return Ok(None);
        }
        let parse = |s: &str| -> R<Vec<u64>> {
            s.split_whitespace().map(|x| x.parse().map_err(|_| Fail::Msg(format!("id no válido en {path:?}: {x}")))).collect()
        };
        let mut t = Truth { exact: Vec::new(), flat: Vec::new() };
        for l in lines {
            let (e, f) = l.split_once('|').ok_or_else(|| Fail::Msg(format!("línea sin '|' en {path:?}")))?;
            t.exact.push(parse(e)?);
            t.flat.push(parse(f)?);
        }
        if t.exact.len() != QUERIES {
            return Ok(None);
        }
        Ok(Some(t))
    }
}

/// Los `K` mayores `(puntuación, id)`, de mayor a menor.
fn push_top(top: &mut Vec<(f32, u64)>, s: f32, id: u64) {
    if top.len() == K && top.last().is_some_and(|&(m, _)| s <= m) {
        return;
    }
    let pos = top.partition_point(|&(y, _)| y >= s);
    top.insert(pos, (s, id));
    top.truncate(K);
}

/// Construye la base de `n` vectores con los mismos datos que `build`,
/// calcula a la vez el top-k exacto de cada consulta, mide la búsqueda
/// plana y entrena.
fn build_fixture(path: &Path, dim: usize, n: usize, queries: &[Vec<f32>]) -> R<Truth> {
    let t0 = Instant::now();
    let mut data = LowRank::new(dim, 7);
    let opts = CollectionOpts { rerank: true, ..CollectionOpts::new("sintetico", dim as u32, Metric::Cosine) };
    let c = Collection::create_with(Box::new(fresh_file(path)?), opts, engine(dim))?;
    let unit_q: Vec<Vec<f32>> = queries.iter().map(|q| unit(q)).collect();
    let mut tops: Vec<Vec<(f32, u64)>> = vec![Vec::with_capacity(K + 1); queries.len()];
    let mut done = 0;
    while done < n {
        let batch: Vec<Vec<f32>> = (0..(n - done).min(1000)).map(|_| data.point()).collect();
        let chunks: Vec<Chunk<'_>> = batch.iter().map(|v| Chunk { embedding: v, text: "", span: (0, 0) }).collect();
        let uri = format!("doc{done}");
        let ids = c.insert(&SourceRef { uri: &uri, content_hash: [0; 32], indexed_at: 0 }, &chunks)?;
        for (v, &id) in batch.iter().zip(&ids) {
            let u = unit(v);
            for (q, top) in unit_q.iter().zip(tops.iter_mut()) {
                let s: f32 = q.iter().zip(&u).map(|(a, b)| a * b).sum();
                push_top(top, s, id);
            }
        }
        done += batch.len();
    }
    let opts = SearchOpts { k: K, min_score: None, nprobe: None };
    let mut flat = Vec::with_capacity(queries.len());
    for q in queries {
        flat.push(c.search(q, &opts)?.iter().map(|h| h.id).collect());
    }
    let report = c.train(&TrainOpts::default())?;
    println!(
        "  base nueva en {path:?}: {:.1} s (nlist {}, mayor lista {})",
        t0.elapsed().as_secs_f64(),
        report.nlist,
        report.largest_list
    );
    let exact = tops.into_iter().map(|t| t.into_iter().map(|(_, id)| id).collect()).collect();
    Ok(Truth { exact, flat })
}

/// Abre la base guardada para `(dim, n)`, o la construye si falta, está a
/// medias, no se puede abrir o se pidió `--rebuild`.
fn fixture(dim: usize, n: usize, queries: &[Vec<f32>], rebuild: bool, read: Options) -> R<(Arc<Counting>, Collection, Truth)> {
    let dir = fixtures_dir();
    std::fs::create_dir_all(&dir)?;
    let base = dir.join(format!("{dim}-{n}.kioku"));
    let truth_path = dir.join(format!("{dim}-{n}.truth"));
    if !rebuild && let Some(truth) = Truth::load(&truth_path, dim, n)? {
        let counter = Arc::new(Counting::new(FileStorage::open(&base)?));
        match Collection::open_with(Box::new(counter.clone()), read) {
            Ok(c) if c.list_sizes()?.len() > 1 => return Ok((counter, c, truth)),
            Ok(_) => println!("  {base:?} no está entrenada: se rehace"),
            Err(e) => println!("  {base:?} no se abre ({e:?}): se rehace"),
        }
    }
    if truth_path.exists() {
        std::fs::remove_file(&truth_path)?;
    }
    let truth = build_fixture(&base, dim, n, queries)?;
    truth.save(&truth_path, dim, n)?;
    let counter = Arc::new(Counting::new(FileStorage::open(&base)?));
    let c = Collection::open_with(Box::new(counter.clone()), read)?;
    Ok((counter, c, truth))
}

/// Resultado de una corrida, para comparar con la siguiente. Se guarda como
/// líneas `clave=valor`.
type Run = Vec<(String, f64)>;

fn load_run(path: &Path) -> Option<Run> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .map(|l| {
            let (k, v) = l.split_once('=')?;
            Some((k.to_string(), v.parse().ok()?))
        })
        .collect()
}

fn save_run(path: &Path, run: &Run) -> R<()> {
    let text: String = run.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    Ok(std::fs::write(path, text)?)
}

/// `(antes)` y el cambio relativo, o nada si no hay corrida anterior.
fn delta(prev: Option<&Run>, key: &str, now: f64) -> String {
    let Some(before) = prev.and_then(|r| r.iter().find(|(k, _)| k == key)).map(|(_, v)| *v) else {
        return String::new();
    };
    if before == 0.0 {
        return format!("  (antes {before:.3})");
    }
    format!("  (antes {before:.3}, {:+.1} %)", (now / before - 1.0) * 100.0)
}

fn measure_search(dim: usize, n: usize, rebuild: bool) -> R<()> {
    let queries = queries_for(dim);
    let mut read = engine(dim);
    if let Some(pages) = env_usize("KIOKU_CACHE_PAGES")? {
        read.cache_pages = pages;
    }
    let (counter, c, truth) = fixture(dim, n, &queries, rebuild, read)?;
    let nlist = c.list_sizes()?.len() as u32;
    let nprobe = match env_usize("KIOKU_NPROBE")? {
        Some(p) => u32::try_from(p).map_err(|_| Fail::Msg(format!("KIOKU_NPROBE fuera de rango: {p}")))?,
        None => default_nprobe(nlist),
    };
    let passes = env_usize("KIOKU_PASSES")?.unwrap_or(DEFAULT_PASSES).max(1);
    let opts = SearchOpts { k: K, min_score: None, nprobe: Some(nprobe) };

    // Pasada de calentamiento, medida aparte: llena el índice en RAM de la
    // base (`Collection::hot_bytes`) con las listas que tocan estas
    // consultas, y su media es el coste en frío, el de la primera consulta
    // tras abrir o tras un commit.
    let t = Instant::now();
    for q in &queries {
        c.search(q, &opts)?;
    }
    let cold_ms = t.elapsed().as_secs_f64() * 1000.0 / queries.len() as f64;
    #[cfg(feature = "profile")]
    kioku::profile::reset();
    let (r0, b0) = counter.snapshot();
    let mut times = Vec::with_capacity(queries.len() * passes);
    let mut ids: Vec<Vec<u64>> = Vec::with_capacity(queries.len());
    for pass in 0..passes {
        for q in &queries {
            let t = Instant::now();
            let hits = c.search(q, &opts)?;
            times.push(t.elapsed());
            if pass == 0 {
                ids.push(hits.iter().map(|h| h.id).collect());
            }
        }
    }
    #[cfg(feature = "profile")]
    let prof = kioku::profile::take();
    let (r1, b1) = counter.snapshot();

    let total = times.len() as f64;
    let mean_ms = times.iter().map(Duration::as_secs_f64).sum::<f64>() / total * 1000.0;
    times.sort();
    let pct = |p: f64| times[((total * p) as usize).min(times.len() - 1)].as_secs_f64() * 1000.0;
    let (p50, p99) = (pct(0.50), pct(0.99));
    let qps = 1000.0 / mean_ms;
    let rec_exact = recall(&ids, &truth.exact);
    let rec_flat = recall(&ids, &truth.flat);
    let flat_exact = recall(&truth.flat, &truth.exact);

    let base_run: Run = vec![
        ("p50_ms".into(), p50),
        ("p99_ms".into(), p99),
        ("mean_ms".into(), mean_ms),
        ("qps".into(), qps),
        ("recall_exact".into(), rec_exact),
        ("recall_flat".into(), rec_flat),
        ("cold_ms".into(), cold_ms),
        ("hot_mib".into(), c.hot_bytes() as f64 / (1024.0 * 1024.0)),
        ("reads".into(), (r1 - r0) as f64 / total),
        ("kib".into(), (b1 - b0) as f64 / total / 1024.0),
    ];
    // Con y sin `profile` por separado: las marcas cambian las latencias y
    // la comparación entre una y otra no diría nada del código.
    let suffix = if cfg!(feature = "profile") { "-profile" } else { "" };
    let last_path = fixtures_dir().join(format!("{dim}-{n}-np{nprobe}-c{}{suffix}.last", read.cache_pages));
    let prev = load_run(&last_path);
    let d = |key: &str, v: f64| delta(prev.as_ref(), key, v);

    println!(
        "D={dim} N={n} nlist {nlist} nprobe {nprobe} caché {} páginas: {} consultas ({passes} pasadas × {QUERIES})",
        read.cache_pages,
        times.len()
    );
    println!("  p50 {p50:.3} ms{}", d("p50_ms", p50));
    println!("  p99 {p99:.3} ms{}", d("p99_ms", p99));
    println!("  media {mean_ms:.3} ms → {qps:.0} consultas/s por hilo{}", d("qps", qps));
    println!("  primera pasada, en frío: media {cold_ms:.3} ms{}", d("cold_ms", cold_ms));
    let hot_mib = c.hot_bytes() as f64 / (1024.0 * 1024.0);
    println!("  índice en RAM tras las consultas: {hot_mib:.1} MiB{}", d("hot_mib", hot_mib));
    println!("  recall@{K} exacto {rec_exact:.4}{}", d("recall_exact", rec_exact));
    println!("  recall@{K} frente a plana {rec_flat:.4}{}  (plana frente a exacto {flat_exact:.4})", d("recall_flat", rec_flat));
    println!(
        "  lecturas al almacenamiento: {:.1} por consulta ({:.0} KiB){}",
        (r1 - r0) as f64 / total,
        (b1 - b0) as f64 / total / 1024.0,
        d("reads", (r1 - r0) as f64 / total)
    );

    #[cfg(feature = "profile")]
    let phases: Run = {
        use kioku::profile::{lap_cost_nanos, Count, Phase};
        let searches = prof.count(Count::Searches) as f64;
        let per = |x: u64| x as f64 / searches.max(1.0);
        let counts: Vec<String> = [Count::Codes, Count::Candidates, Count::Reranked, Count::Hits]
            .iter()
            .map(|&k| format!("{:.0} {}", per(prof.count(k)), k.name()))
            .collect();
        println!("  por consulta: {}", counts.join(", "));
        let cost = lap_cost_nanos(1_000_000);
        let mut sum_us = 0.0;
        let mut phases = Run::new();
        println!("  fase           µs/consulta      %");
        let rows: Vec<(Phase, f64)> = Phase::ALL
            .iter()
            .map(|&p| {
                let ns = (prof.nanos(p) as f64 - prof.laps(p) as f64 * cost).max(0.0);
                (p, ns / searches.max(1.0) / 1000.0)
            })
            .collect();
        let mean_us = mean_ms * 1000.0;
        for (p, us) in &rows {
            sum_us += us;
            let key = format!("us_{}", p.name());
            println!("  {:<13} {us:>12.1} {:>6.1}{}", p.name(), us / mean_us * 100.0, d(&key, *us));
            phases.push((key, *us));
        }
        let overhead = prof.timer_calls() as f64 * cost / searches.max(1.0) / 1000.0;
        println!(
            "  suma de fases {sum_us:.1} µs; medido fuera {mean_us:.1} µs, de los que {overhead:.1} son las {:.0} marcas a {cost:.1} ns",
            per(prof.timer_calls())
        );
        println!("  (con profile las marcas inflan p50, p99 y consultas/s: para esas cifras, corre sin la feature)");
        phases
    };
    #[cfg(not(feature = "profile"))]
    let phases: Run = {
        println!("  (sin desglose por fase: añade --features profile)");
        Run::new()
    };

    let base = fixtures_dir().join(format!("{dim}-{n}.kioku"));
    let threads = measure_threads(&c, &base, &read, &queries, &opts, passes, prev.as_ref())?;
    let run: Run = base_run.into_iter().chain(phases).chain(threads).collect();
    save_run(&last_path, &run)
}

/// Una medida con varios hilos: consultas/s totales y latencias de todas
/// las consultas de todos los hilos.
struct Parallel {
    qps: f64,
    p50: f64,
    p99: f64,
}

/// Cada hilo hace `passes` pasadas sobre las consultas, empezando cada uno
/// en un punto distinto para que no pidan a la vez las mismas listas. Se
/// arrancan juntos con una barrera y el tiempo es el del más lento.
fn run_parallel(bases: &[&Collection], queries: &[Vec<f32>], opts: &SearchOpts, passes: usize) -> R<Parallel> {
    let threads = bases.len();
    let barrier = std::sync::Barrier::new(threads);
    let per_thread: Vec<R<(Duration, Vec<Duration>)>> = std::thread::scope(|s| {
        let handles: Vec<_> = bases
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let barrier = &barrier;
                s.spawn(move || -> R<(Duration, Vec<Duration>)> {
                    let start = i * queries.len() / threads;
                    let mut times = Vec::with_capacity(queries.len() * passes);
                    barrier.wait();
                    let t0 = Instant::now();
                    for _ in 0..passes {
                        for j in 0..queries.len() {
                            let q = &queries[(start + j) % queries.len()];
                            let t = Instant::now();
                            c.search(q, opts)?;
                            times.push(t.elapsed());
                        }
                    }
                    Ok((t0.elapsed(), times))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err(Fail::Msg("un hilo de búsqueda entró en pánico".into()))))
            .collect()
    });
    let mut wall = Duration::ZERO;
    let mut times = Vec::new();
    for r in per_thread {
        let (w, t) = r?;
        wall = wall.max(w);
        times.extend(t);
    }
    let total = times.len() as f64;
    times.sort();
    let pct = |p: f64| times[((total * p) as usize).min(times.len() - 1)].as_secs_f64() * 1000.0;
    Ok(Parallel { qps: total / wall.as_secs_f64(), p50: pct(0.50), p99: pct(0.99) })
}

/// Escalado con `KIOKU_THREADS` hilos: sobre la `Collection` compartida
/// `shared` y con una `Collection` por hilo abierta sobre `path`, ya
/// calentada. Devuelve las cifras para compararlas con la corrida anterior.
fn measure_threads(shared: &Collection, path: &Path, read: &Options, queries: &[Vec<f32>], opts: &SearchOpts, passes: usize, prev: Option<&Run>) -> R<Run> {
    let Some(list) = std::env::var("KIOKU_THREADS").ok() else {
        return Ok(Run::new());
    };
    let counts: Vec<usize> = list
        .split(',')
        .map(|t| t.trim().parse().ok().filter(|&n: &usize| n > 0).ok_or_else(|| Fail::Msg(format!("KIOKU_THREADS no válido: {t}"))))
        .collect::<R<_>>()?;
    // Un fichero no se abre dos veces en el mismo proceso (`AlreadyOpen`):
    // cada hilo propio busca en una copia, que es además el caso de griu,
    // con bases distintas en cada hilo.
    let modes = std::env::var("KIOKU_THREAD_MODES").unwrap_or_else(|_| "compartida,una".into());
    let (want_shared, want_own) = (modes.contains("compartida"), modes.contains("una"));
    if !want_shared && !want_own {
        return Err(Fail::Msg(format!("KIOKU_THREAD_MODES no válido: {modes}")));
    }
    let most = if want_own { counts.iter().copied().max().unwrap_or(1) } else { 0 };
    let dir = fixtures_dir().join(format!("hilos-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let result = (|| -> R<Run> {
        let own: Vec<Collection> = (0..most)
            .map(|i| -> R<Collection> {
                let copy = dir.join(format!("{i}.kioku"));
                std::fs::copy(path, &copy)?;
                let c = Collection::open_with(Box::new(FileStorage::open(&copy)?), *read)?;
                for q in queries {
                    c.search(q, opts)?;
                }
                Ok(c)
            })
            .collect::<R<_>>()?;
        let d = |key: &str, v: f64| delta(prev, key, v);
        let mut run = Run::new();
        let mut base_qps = [0.0f64; 2];
        println!("  hilos  modo        consultas/s  por hilo  ×1 hilo   p50 ms   p99 ms");
        for &t in &counts {
            for (m, (mode, bases)) in [
                ("compartida", vec![shared; t]),
                ("una/hilo", own.iter().take(t).collect::<Vec<_>>()),
            ]
            .into_iter()
            .enumerate()
            {
                if (m == 0 && !want_shared) || (m == 1 && !want_own) {
                    continue;
                }
                let p = run_parallel(&bases, queries, opts, passes)?;
                if base_qps[m] == 0.0 {
                    base_qps[m] = p.qps / t as f64;
                }
                let key = format!("qps_t{t}_{}", if m == 0 { "shared" } else { "own" });
                println!(
                    "  {t:>5}  {mode:<10} {:>12.0} {:>9.0} {:>8.2} {:>8.3} {:>8.3}{}",
                    p.qps,
                    p.qps / t as f64,
                    p.qps / base_qps[m],
                    p.p50,
                    p.p99,
                    d(&key, p.qps)
                );
                run.push((key, p.qps));
            }
        }
        Ok(run)
    })();
    // Se borran las copias también si la medida falló; el error que importa
    // es el de la medida.
    let cleanup = std::fs::remove_dir_all(&dir);
    let run = result?;
    cleanup?;
    Ok(run)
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

    let n = env_usize("KIOKU_N")?.unwrap_or(DEFAULT_N);
    let search_mode = args.get(1).map(String::as_str) == Some("search");
    let rest: Vec<&String> = args.iter().skip(if search_mode { 2 } else { 1 }).collect();
    let rebuild = rest.iter().any(|a| *a == "--rebuild");
    let dims: Vec<usize> = rest
        .iter()
        .filter(|a| **a != "--rebuild")
        .map(|a| a.parse().map_err(|_| Fail::Msg(format!("D no válida: {a}"))))
        .collect::<R<_>>()?;
    if search_mode {
        let dims = if dims.is_empty() { vec![768] } else { dims };
        return dims.iter().try_for_each(|&dim| measure_search(dim, n, rebuild));
    }
    if rebuild {
        return Err(Fail::Msg("--rebuild solo vale con el modo search".into()));
    }
    let dims = if dims.is_empty() { vec![384, 768, 1024] } else { dims };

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
