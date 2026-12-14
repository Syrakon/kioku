//! Fase 3 de `docs/diseno-vectorial.md`: IVF.
//!
//! Los datos son de **dimensión intrínseca baja** (racimos en un subespacio
//! de 16 dimensiones proyectado a la dimensión del vector, más ruido): IVF
//! funciona porque los embeddings reales tienen esa estructura. Con datos
//! casi gaussianos isótropos (5.000 racimos solapados en 128 dimensiones) se
//! midió recall@10 de 0,18 a 0,67 según `nprobe`: ahí ningún vecino es
//! significativamente más cercano que otro y no hay índice que lo arregle.
//! Ver `diseno-vectorial.md` §12, fase 3.
#![cfg(feature = "std")]

use std::sync::Arc;
use std::time::Instant;

use kioku::collection::ivf::default_nprobe;
use kioku::storage::{Fault, FaultStorage, MemStorage};
use kioku::{Chunk, Collection, CollectionOpts, Error, Metric, SearchOpts, SourceRef, TrainOpts};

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

/// `clusters` centros y puntos a su alrededor con ruido `spread` relativo.
struct Clustered {
    centers: Vec<Vec<f32>>,
    spread: f64,
    g: Gen,
}

impl Clustered {
    fn new(dim: usize, clusters: usize, spread: f64, seed: u64) -> Self {
        let mut g = Gen(seed);
        let centers = (0..clusters).map(|_| (0..dim).map(|_| g.normal() as f32).collect()).collect();
        Self { centers, spread, g }
    }

    fn point(&mut self) -> Vec<f32> {
        let c = (self.g.uniform() * self.centers.len() as f64) as usize % self.centers.len();
        let center = self.centers[c].clone();
        center.iter().map(|&x| (f64::from(x) + self.spread * self.g.normal()) as f32).collect()
    }
}

fn src(uri: &str) -> SourceRef<'_> {
    SourceRef { uri, content_hash: [0; 32], indexed_at: 0 }
}

/// Inserta `data` en fuentes de `batch` vectores. La URI incluye el id del
/// primer vector, así que llamadas sucesivas no chocan.
fn fill(c: &Collection, data: &[Vec<f32>], batch: usize) {
    let base = c.stats().unwrap().count;
    for (b, chunk) in data.chunks(batch).enumerate() {
        let chunks: Vec<Chunk<'_>> =
            chunk.iter().map(|v| Chunk { embedding: v, text: "", span: (0, 0) }).collect();
        c.insert(&src(&format!("doc{}", base as usize + b * batch)), &chunks).unwrap();
    }
}

fn opts(k: usize, nprobe: Option<u32>) -> SearchOpts {
    SearchOpts { k, min_score: None, nprobe, ef: None }
}

fn ids(c: &Collection, q: &[f32], o: &SearchOpts) -> Vec<u64> {
    c.search(q, o).unwrap().iter().map(|h| h.id).collect()
}

/// Recall de `got` frente a `truth`, sumado sobre las consultas.
fn overlap(got: &[u64], truth: &[u64]) -> usize {
    got.iter().filter(|id| truth.contains(id)).count()
}

/// Embeddings sintéticos de dimensión intrínseca baja: racimos en un
/// subespacio de `intrinsic` dimensiones, proyectado a `dim` con una matriz
/// aleatoria, más ruido isótropo pequeño. Parámetros fijados antes de medir.
struct LowRank {
    proj: Vec<Vec<f32>>,
    inner: Clustered,
    noise: f64,
}

impl LowRank {
    fn new(dim: usize, intrinsic: usize, clusters: usize, spread: f64, noise: f64, seed: u64) -> Self {
        let mut g = Gen(seed ^ 0xABCD);
        let proj = (0..dim).map(|_| (0..intrinsic).map(|_| g.normal() as f32).collect()).collect();
        Self { proj, inner: Clustered::new(intrinsic, clusters, spread, seed), noise }
    }

    fn point(&mut self) -> Vec<f32> {
        let z = self.inner.point();
        let noise = self.noise;
        let g = &mut self.inner.g;
        self.proj
            .iter()
            .map(|row| {
                let x: f32 = row.iter().zip(&z).map(|(a, b)| a * b).sum();
                (f64::from(x) + noise * g.normal()) as f32
            })
            .collect()
    }
}


fn lowrank(dim: usize) -> LowRank {
    // Parámetros fijados antes de medir: 16 dimensiones intrínsecas, 1.000
    // racimos, dispersión 0,5 dentro del racimo, ruido 0,1.
    LowRank::new(dim, 16, 1000, 0.5, 0.1, 7)
}

fn collection(dim: usize, metric: Metric) -> Collection {
    Collection::create(Box::new(MemStorage::new()), CollectionOpts::new("m", dim as u32, metric)).unwrap()
}

/// Recall@10 del IVF frente a la búsqueda plana de la misma colección antes
/// de entrenar (que es exacta frente al int8, fase 2).
fn ivf_recall(n: usize, dim: usize, queries: usize, nprobe: Option<u32>) -> (f64, u32) {
    let mut cl = lowrank(dim);
    let data: Vec<Vec<f32>> = (0..n).map(|_| cl.point()).collect();
    let c = collection(dim, Metric::Cosine);
    let t = Instant::now();
    fill(&c, &data, 1000);
    let t_fill = t.elapsed();
    let qs: Vec<Vec<f32>> = (0..queries).map(|_| cl.point()).collect();
    let t = Instant::now();
    let flat: Vec<Vec<u64>> = qs.iter().map(|q| ids(&c, q, &opts(10, None))).collect();
    let t_flat = t.elapsed();

    let t = Instant::now();
    let report = c.train(&TrainOpts::default()).unwrap();
    let t_train = t.elapsed();
    assert!(c.check().unwrap());
    let t = Instant::now();
    let hit: usize = qs.iter().zip(&flat).map(|(q, f)| overlap(&ids(&c, q, &opts(10, nprobe)), f)).sum();
    let t_ivf = t.elapsed();
    println!(
        "n={n} dim={dim}: nlist {} (mayor lista {}), nprobe {:?}; llenar {t_fill:?}, entrenar {t_train:?}, \
         {queries} consultas plana {t_flat:?} / IVF {t_ivf:?}",
        report.nlist,
        report.largest_list,
        nprobe.unwrap_or_else(|| default_nprobe(report.nlist, c.info().dim))
    );
    (hit as f64 / (10 * queries) as f64, report.nlist)
}

/// Criterio de salida de la fase 3: recall@10 ≥ 0,95 con 100.000 vectores y
/// el `nprobe` por defecto. Medido: 0,999 con nprobe 40 de 316 listas
/// (0,955 con 8, 0,986 con 16). Tarda ~20 s en release y varios minutos en
/// debug, así que no corre con `cargo test` a secas:
///
/// ```text
/// cargo test --release --test ivf -- --ignored --nocapture
/// ```
///
/// `ivf_recall_at_twenty_thousand` es la misma prueba a escala menor y
/// corre siempre.
#[test]
#[ignore = "criterio de 100.000 vectores, ~20 s en release: cargo test --release --test ivf -- --ignored"]
fn ivf_recall_at_one_hundred_thousand() {
    let (recall, nlist) = ivf_recall(100_000, 128, 100, None);
    println!("recall@10 IVF frente a plana: {recall}");
    assert_eq!(nlist, 316);
    assert!(recall >= 0.95, "recall@10 {recall}");
}

#[test]
fn ivf_recall_at_twenty_thousand() {
    let (recall, nlist) = ivf_recall(20_000, 64, 40, None);
    println!("recall@10 IVF frente a plana: {recall}");
    assert_eq!(nlist, 141);
    assert!(recall >= 0.95, "recall@10 {recall}");
}

/// Recorriendo todas las listas, IVF tiene que devolver lo mismo que la
/// búsqueda plana: los códigos cambian (residuos), la poda por cota no.
#[test]
fn probing_every_list_matches_the_flat_search() {
    let dim = 64;
    let mut cl = lowrank(dim);
    let data: Vec<Vec<f32>> = (0..3000).map(|_| cl.point()).collect();
    for metric in [Metric::Cosine, Metric::Dot, Metric::L2] {
        let c = collection(dim, metric);
        fill(&c, &data, 500);
        let qs: Vec<Vec<f32>> = (0..20).map(|_| cl.point()).collect();
        let flat: Vec<Vec<u64>> = qs.iter().map(|q| ids(&c, q, &opts(10, None))).collect();
        let nlist = c.train(&TrainOpts::default()).unwrap().nlist;
        for (q, f) in qs.iter().zip(&flat) {
            let got = ids(&c, q, &opts(10, Some(nlist)));
            assert_eq!(overlap(&got, f), 10, "{metric:?}");
        }
        assert!(c.check().unwrap());
    }
}

/// Vectores concentrados en un cono, como los de e5 (coseno con la media,
/// ~0,9), para que la búsqueda centre la consulta en cada lista. Recorriendo
/// todas las listas tiene que encontrar lo mismo que la fuerza bruta plana,
/// con códigos de 1 bit y extendidos: una estimación mal corregida o una cota
/// demasiado corta perdería vecinos.
#[test]
fn centered_queries_match_the_flat_search() {
    let dim = 64;
    for bits in [1u8, 3] {
        let mut cl = lowrank(dim);
        let mut cone = || {
            let p = cl.point();
            let norm = p.iter().map(|x| x * x).sum::<f32>().sqrt();
            p.iter().map(|x| 0.45 * x / norm + 1.0 / (dim as f32).sqrt()).collect::<Vec<f32>>()
        };
        let data: Vec<Vec<f32>> = (0..3000).map(|_| cone()).collect();
        let qs: Vec<Vec<f32>> = (0..40).map(|_| cone()).collect();
        let c = Collection::create(Box::new(MemStorage::new()), CollectionOpts { code_bits: bits, ..CollectionOpts::new("m", dim as u32, Metric::Cosine) }).unwrap();
        fill(&c, &data, 500);
        let flat: Vec<Vec<u64>> = qs.iter().map(|q| ids(&c, q, &opts(10, None))).collect();
        let nlist = c.train(&TrainOpts::default()).unwrap().nlist;
        let hits: usize = qs.iter().zip(&flat).map(|(q, f)| overlap(&ids(&c, q, &opts(10, Some(nlist))), f)).sum();
        assert!(hits >= 396, "{bits} bits: {hits} de 400");
        assert!(c.check().unwrap());
    }
}

#[test]
fn training_needs_stored_vectors() {
    let c = collection(32, Metric::Cosine);
    assert_eq!(c.train(&TrainOpts::default()).err(), Some(Error::TrainNeedsVectors));
    let opts = CollectionOpts { rerank: false, ..CollectionOpts::new("m", 32, Metric::Cosine) };
    let c = Collection::create(Box::new(MemStorage::new()), opts).unwrap();
    let mut cl = lowrank(32);
    let data: Vec<Vec<f32>> = (0..50).map(|_| cl.point()).collect();
    fill(&c, &data, 50);
    assert_eq!(c.train(&TrainOpts::default()).err(), Some(Error::TrainNeedsVectors));
    assert!(!c.train_advised().unwrap());
}

/// Después de entrenar todo sigue funcionando: insertar va a la lista más
/// cercana, borrar y reindexar mantienen los invariantes, reentrenar
/// reparte de nuevo, y el estado sobrevive a cerrar y abrir.
#[test]
fn writes_after_training_keep_every_invariant() {
    let dim = 64;
    let mut cl = lowrank(dim);
    let s = Arc::new(MemStorage::new());
    let mut o = CollectionOpts::new("m", dim as u32, Metric::Cosine);
    o.ivf_threshold = 1000;
    let c = Collection::create(Box::new(s.clone()), o).unwrap();
    let data: Vec<Vec<f32>> = (0..3000).map(|_| cl.point()).collect();
    fill(&c, &data[..900], 300);
    assert!(!c.train_advised().unwrap(), "por debajo del umbral");
    fill(&c, &data[900..1000], 100);
    assert!(c.train_advised().unwrap(), "plano y en el umbral");

    let report = c.train(&TrainOpts::default()).unwrap();
    assert_eq!((report.nlist, report.vectors), (32, 1000)); // round(√1000)
    let stats = c.stats().unwrap();
    assert_eq!((stats.nlist, stats.n_at_last_train, stats.count), (32, 1000, 1000));
    assert_eq!(c.list_sizes().unwrap().iter().sum::<u64>(), 1000);
    assert_eq!(c.list_sizes().unwrap().len(), 32);
    assert!(!c.train_advised().unwrap());
    assert!(c.check().unwrap());

    // Insertar tras entrenar: el vector nuevo se encuentra a sí mismo.
    let new: Vec<Vec<f32>> = data[1000..1100].to_vec();
    let chunks: Vec<Chunk<'_>> = new.iter().map(|v| Chunk { embedding: v, text: "n", span: (0, 0) }).collect();
    let new_ids = c.insert(&src("nuevo"), &chunks).unwrap();
    assert!(c.check().unwrap());
    for (v, id) in new.iter().zip(&new_ids).step_by(10) {
        assert_eq!(ids(&c, v, &opts(1, None))[0], *id);
    }

    assert!(c.delete(new_ids[0]).unwrap());
    c.replace_source(&src("doc0"), &chunks[..10]).unwrap();
    assert!(c.delete_source("doc300").unwrap());
    assert!(c.check().unwrap());

    // Duplicar el tamaño hace aconsejable reentrenar: tras los borrados
    // quedan 509, más 1.900 pasa de 2 × 1.000.
    assert_eq!(c.stats().unwrap().count, 509);
    assert!(!c.train_advised().unwrap());
    fill(&c, &data[1100..3000], 300);
    assert!(c.train_advised().unwrap());
    let count = c.stats().unwrap().count;
    let report = c.train(&TrainOpts { nlist: Some(20), ..TrainOpts::default() }).unwrap();
    assert_eq!((report.nlist, report.vectors), (20, count));
    assert!(c.check().unwrap());
    drop(c);

    let c = Collection::open(Box::new(s.clone())).unwrap();
    assert_eq!(c.stats().unwrap().nlist, 20);
    assert!(c.check().unwrap());
    assert_eq!(ids(&c, &data[1500], &opts(1, None))[0], c.search(&data[1500], &opts(1, Some(20))).unwrap()[0].id);
}

#[test]
fn l2_and_dot_find_the_query_itself_after_training() {
    let dim = 64;
    let mut cl = lowrank(dim);
    let data: Vec<Vec<f32>> = (0..2000).map(|_| cl.point()).collect();
    for metric in [Metric::L2, Metric::Dot] {
        let c = collection(dim, metric);
        fill(&c, &data, 500);
        c.train(&TrainOpts::default()).unwrap();
        for i in (0..2000).step_by(97) {
            let got = ids(&c, &data[i], &opts(1, None));
            if metric == Metric::L2 {
                assert_eq!(got[0], i as u64, "L2");
            } else {
                // En producto escalar el más parecido a sí mismo no tiene
                // por qué ser él (otro vector más largo en la misma
                // dirección gana): se compara con la plana.
                let all = ids(&c, &data[i], &opts(1, Some(c.stats().unwrap().nlist)));
                assert_eq!(got, all, "Dot");
            }
        }
    }
}

/// Un fallo de E/S en cualquier escritura de `train` deja la colección
/// plana como estaba o entrenada del todo, con todos los invariantes.
#[test]
fn train_is_atomic_under_injected_faults() {
    let dim = 32;
    let mut cl = lowrank(dim);
    let data: Vec<Vec<f32>> = (0..400).map(|_| cl.point()).collect();
    let build = || {
        let s = Arc::new(FaultStorage::new(MemStorage::new(), None));
        let c = Collection::create(Box::new(s.clone()), CollectionOpts::new("m", dim as u32, Metric::Cosine)).unwrap();
        fill(&c, &data, 200);
        (s, c)
    };
    let (s, c) = build();
    let before = s.write_count();
    c.train(&TrainOpts::default()).unwrap();
    let total = s.write_count() - before;
    drop(c);

    let (mut saw_flat, mut saw_ivf) = (false, false);
    for at in 1..=total + 1 {
        let (s, c) = build();
        s.set_fault(Some(Fault::AbortAt(s.write_count() + at)));
        let result = c.train(&TrainOpts::default());
        drop(c);
        s.set_fault(None);
        let c = Collection::open(Box::new(s.clone())).unwrap();
        assert!(c.check().unwrap(), "invariantes rotos con fallo en la escritura {at}");
        let stats = c.stats().unwrap();
        assert_eq!(stats.count, 400);
        match stats.nlist {
            0 => saw_flat = true,
            20 => saw_ivf = true,
            other => panic!("escritura {at}: nlist {other}"),
        }
        if result.is_ok() {
            assert_eq!(stats.nlist, 20, "escritura {at}: Ok pero sin aplicar");
        }
        assert_eq!(ids(&c, &data[7], &opts(1, None))[0], 7);
    }
    assert!(saw_flat && saw_ivf);
}

/// Resultados con el índice en RAM ya lleno y recién vaciado: tienen que
/// coincidir siempre, porque lo vaciado se recarga del árbol.
fn warm_equals_cold(c: &Collection, qs: &[Vec<f32>], nprobe: Option<u32>) {
    let warm: Vec<Vec<u64>> = qs.iter().map(|q| ids(c, q, &opts(10, nprobe))).collect();
    c.drop_hot();
    assert_eq!(c.hot_bytes(), 0);
    let cold: Vec<Vec<u64>> = qs.iter().map(|q| ids(c, q, &opts(10, nprobe))).collect();
    assert_eq!(warm, cold, "nprobe {nprobe:?}");
}

/// El índice en RAM (`collection/hot.rs`) sigue a cada commit: lo que se
/// inserta aparece, lo que se borra desaparece y reentrenar no deja listas
/// ni centroides viejos, tanto plano como con IVF.
#[test]
fn the_ram_index_follows_every_commit() {
    let dim = 64;
    let mut cl = lowrank(dim);
    let data: Vec<Vec<f32>> = (0..3000).map(|_| cl.point()).collect();
    let qs: Vec<Vec<f32>> = (0..20).map(|_| cl.point()).collect();
    let c = collection(dim, Metric::Cosine);
    fill(&c, &data[..1000], 250);

    // Plano: la búsqueda llena el tramo entero.
    assert_eq!(c.hot_bytes(), 0);
    warm_equals_cold(&c, &qs, None);
    assert!(c.hot_bytes() > 0);
    let chunk = [Chunk { embedding: &data[2000], text: "", span: (0, 0) }];
    let id = c.insert(&src("plano"), &chunk).unwrap()[0];
    assert_eq!(ids(&c, &data[2000], &opts(1, None)), vec![id], "insertado tras llenar, plano");
    assert!(c.delete(id).unwrap());
    assert!(!ids(&c, &data[2000], &opts(10, None)).contains(&id), "borrado, plano");

    // IVF: centroides y listas.
    let nlist = c.train(&TrainOpts::default()).unwrap().nlist;
    for nprobe in [None, Some(nlist)] {
        warm_equals_cold(&c, &qs, nprobe);
    }
    let chunks: Vec<Chunk<'_>> = data[1000..1100].iter().map(|v| Chunk { embedding: v, text: "", span: (0, 0) }).collect();
    let new_ids = c.insert(&src("ivf"), &chunks).unwrap();
    for (v, id) in data[1000..1100].iter().zip(&new_ids).step_by(10) {
        assert_eq!(ids(&c, v, &opts(1, Some(nlist)))[0], *id, "insertado tras llenar, IVF");
    }
    assert!(c.delete(new_ids[0]).unwrap());
    assert!(!ids(&c, &data[1000], &opts(10, Some(nlist))).contains(&new_ids[0]), "borrado, IVF");

    // Reentrenar con otro número de listas: nada de lo anterior sirve.
    fill(&c, &data[1100..3000], 500);
    ids(&c, &qs[0], &opts(10, Some(nlist)));
    let nlist = c.train(&TrainOpts { nlist: Some(20), ..TrainOpts::default() }).unwrap().nlist;
    assert_eq!(nlist, 20);
    for nprobe in [None, Some(nlist)] {
        warm_equals_cold(&c, &qs, nprobe);
    }
    assert!(c.check().unwrap());
}
