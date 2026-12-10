//! Índice de grafo HNSW de la colección (`src/collection/graph.rs`).
//!
//! Mismos datos que `tests/ivf.rs`: racimos en un subespacio de baja
//! dimensión, que es la estructura de los embeddings reales.
#![cfg(feature = "std")]

use std::sync::Arc;

use kioku::storage::MemStorage;
use kioku::{Chunk, Collection, CollectionOpts, IndexKind, Metric, SearchOpts, SourceRef, TrainOpts};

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

/// Puntos de dimensión `dim` que viven cerca de un subespacio de 16.
fn points(dim: usize, n: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut g = Gen(seed);
    let basis: Vec<Vec<f64>> = (0..16).map(|_| (0..dim).map(|_| g.normal()).collect()).collect();
    let centers: Vec<Vec<f64>> = (0..40).map(|_| (0..16).map(|_| g.normal()).collect()).collect();
    (0..n)
        .map(|_| {
            let c = &centers[(g.uniform() * 40.0) as usize % 40];
            let low: Vec<f64> = c.iter().map(|x| x + 0.4 * g.normal()).collect();
            (0..dim).map(|j| (low.iter().zip(&basis).map(|(a, b)| a * b[j]).sum::<f64>() + 0.1 * g.normal()) as f32).collect()
        })
        .collect()
}

fn src(uri: &str) -> SourceRef<'_> {
    SourceRef { uri, content_hash: [0; 32], indexed_at: 0 }
}

fn fill(c: &Collection, data: &[Vec<f32>], tag: &str) -> Vec<u64> {
    let mut ids = Vec::new();
    for (b, chunk) in data.chunks(500).enumerate() {
        let chunks: Vec<Chunk<'_>> = chunk.iter().map(|v| Chunk { embedding: v, text: "", span: (0, 0) }).collect();
        ids.extend(c.insert(&src(&format!("{tag}{b}")), &chunks).unwrap());
    }
    ids
}

fn opts(k: usize, ef: Option<u32>) -> SearchOpts {
    SearchOpts { k, min_score: Some(f32::NEG_INFINITY), nprobe: None, ef }
}

fn ids(c: &Collection, q: &[f32], o: &SearchOpts) -> Vec<u64> {
    c.search(q, o).unwrap().iter().map(|h| h.id).collect()
}

fn graph() -> TrainOpts {
    TrainOpts { index: IndexKind::Graph, ..TrainOpts::default() }
}

/// Recall@10 del grafo frente a la búsqueda plana (exacta sobre el int8)
/// de la misma base, sobre `queries`.
fn recall(c: &Collection, truth: &[Vec<u64>], queries: &[Vec<f32>], ef: Option<u32>) -> f64 {
    let hits: usize = queries.iter().zip(truth).map(|(q, t)| ids(c, q, &opts(10, ef)).iter().filter(|id| t.contains(id)).count()).sum();
    hits as f64 / (10 * queries.len()) as f64
}

fn new(dim: usize, metric: Metric) -> Collection {
    let mut o = CollectionOpts::new("m", dim as u32, metric);
    o.ivf_threshold = 1_000_000;
    Collection::create(Box::new(MemStorage::new()), o).unwrap()
}

/// El grafo encuentra los vecinos de la búsqueda plana, en las tres
/// métricas y con D = 64 y 384, y la colección sigue cumpliendo sus
/// invariantes.
#[test]
fn the_graph_finds_the_flat_neighbours() {
    let cases = [64usize, 384].into_iter().flat_map(|d| [Metric::Cosine, Metric::Dot, Metric::L2].map(|m| (d, m)));
    for (dim, metric) in cases {
        let c = new(dim, metric);
        fill(&c, &points(dim, 4000, 1), "d");
        let queries = points(dim, 50, 2);
        let truth: Vec<Vec<u64>> = queries.iter().map(|q| ids(&c, q, &opts(10, None))).collect();

        let report = c.train(&graph()).unwrap();
        assert_eq!((report.index, report.vectors, report.nlist), (IndexKind::Graph, 4000, 0));
        assert_eq!(c.stats().unwrap().graph_nodes, 4000);
        assert!(c.check().unwrap(), "{dim} {metric:?}");
        // Con estos datos (puntos casi duplicados dentro de cada racimo) el
        // `ef` por defecto da 0,93–1 según métrica y dimensión; 256, ≥ 0,96.
        let r = recall(&c, &truth, &queries, None);
        assert!(r >= 0.9, "{dim} {metric:?}: recall {r}");
        let wide = recall(&c, &truth, &queries, Some(256));
        assert!(wide >= 0.95 && wide >= r, "{dim} {metric:?}: recall {wide} con ef 256");
        assert!(c.hot_bytes() > 0);

        // Sin el grafo en RAM se vuelve a leer del árbol y da lo mismo.
        let before: Vec<Vec<u64>> = queries.iter().map(|q| ids(&c, q, &opts(10, None))).collect();
        c.drop_hot();
        let after: Vec<Vec<u64>> = queries.iter().map(|q| ids(&c, q, &opts(10, None))).collect();
        assert_eq!(before, after, "{metric:?}");
    }
}

/// Lo insertado después del grafo se encuentra (se busca en plano), lo
/// borrado no sale aunque siga en el grafo, y todo sobrevive a cerrar y
/// abrir.
#[test]
fn writes_after_the_graph_are_seen() {
    let dim = 64;
    let s = Arc::new(MemStorage::new());
    let mut o = CollectionOpts::new("m", dim as u32, Metric::Cosine);
    o.ivf_threshold = 300;
    let c = Collection::create(Box::new(s.clone()), o).unwrap();
    let data = points(dim, 3000, 3);
    let first = fill(&c, &data, "d");
    c.train(&graph()).unwrap();
    assert!(!c.train_advised().unwrap());

    // Un vector nuevo idéntico a la consulta es el primero.
    let q = points(dim, 1, 4).remove(0);
    let new = fill(&c, std::slice::from_ref(&q), "nuevo");
    assert_eq!(ids(&c, &q, &opts(1, None)), new);

    // Borrar el mejor de los viejos lo saca del resultado.
    let target = data[17].clone();
    assert_eq!(ids(&c, &target, &opts(1, None)), [first[17]]);
    assert!(c.delete(first[17]).unwrap());
    assert!(!ids(&c, &target, &opts(10, None)).contains(&first[17]));
    assert!(c.check().unwrap());

    // Pasados `ivf_threshold` insertados después del grafo, conviene
    // reconstruirlo.
    fill(&c, &points(dim, 299, 5), "mas");
    assert!(c.train_advised().unwrap());

    drop(c);
    let c = Collection::open(Box::new(s.clone())).unwrap();
    assert_eq!(c.stats().unwrap().graph_nodes, 3000);
    assert_eq!(ids(&c, &q, &opts(1, None)), new);
    assert!(c.check().unwrap());

    // Reconstruirlo mete a todos y deja de aconsejarlo.
    let report = c.train(&graph()).unwrap();
    assert_eq!(report.vectors, 3000 - 1 + 1 + 299);
    assert!(!c.train_advised().unwrap());
    assert_eq!(ids(&c, &q, &opts(1, None)), new);
    assert!(c.check().unwrap());
}

/// Entrenar IVF quita el grafo; `Auto` elige IVF por debajo del umbral.
#[test]
fn ivf_replaces_the_graph_and_auto_stays_ivf_when_small() {
    let dim = 64;
    let c = new(dim, Metric::Cosine);
    fill(&c, &points(dim, 2000, 6), "d");
    c.train(&graph()).unwrap();
    let q = points(dim, 1, 7).remove(0);
    let with_graph = ids(&c, &q, &opts(5, None));

    let report = c.train(&TrainOpts::default()).unwrap();
    assert_eq!(report.index, IndexKind::Ivf);
    assert_eq!(c.stats().unwrap().graph_nodes, 0);
    assert!(c.check().unwrap());
    let all = SearchOpts { nprobe: Some(report.nlist), ..opts(5, None) };
    assert_eq!(ids(&c, &q, &all), with_graph);
}

/// Sin re-rank no hay vectores con los que construir el grafo.
#[test]
fn the_graph_needs_the_int8_vectors() {
    let mut o = CollectionOpts::new("m", 64, Metric::Cosine);
    o.rerank = false;
    let c = Collection::create(Box::new(MemStorage::new()), o).unwrap();
    fill(&c, &points(64, 10, 8), "d");
    assert_eq!(c.train(&graph()).unwrap_err(), kioku::Error::TrainNeedsVectors);
}
