//! Códigos RaBitQ de más de 1 bit (`quant::exrabitq`, esquema 5) vistos
//! desde fuera: el recall con y sin re-rank, plano e IVF, coseno y L2; los
//! bits sobreviven a reabrir, borrar y entrenar; y un número de bits fuera
//! de rango se rechaza al crear.
#![cfg(feature = "std")]

use std::sync::Arc;

use kioku::storage::MemStorage;
use kioku::{Chunk, Collection, CollectionOpts, Error, IndexKind, Metric, SearchOpts, SourceRef, TrainOpts};

const D: usize = 128;
const K: usize = 10;

struct Gen(u64);

impl Gen {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) - 0.5
    }

    fn rows(&mut self, n: usize, centers: usize, noise: f32) -> Vec<Vec<f32>> {
        let cs: Vec<Vec<f32>> = (0..centers).map(|_| (0..D).map(|_| self.next()).collect()).collect();
        (0..n).map(|i| cs[i % centers].iter().map(|c| c + noise * self.next()).collect()).collect()
    }
}

fn insert(c: &Collection, uri: &str, rows: &[Vec<f32>]) -> Vec<u64> {
    let chunks: Vec<Chunk<'_>> = rows.iter().map(|v| Chunk { embedding: v, text: uri, span: (0, 1) }).collect();
    c.insert(&SourceRef { uri, content_hash: [1; 32], indexed_at: 0 }, &chunks).unwrap()
}

fn score(metric: Metric, a: &[f32], b: &[f32]) -> f32 {
    match metric {
        Metric::L2 => -a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum::<f32>(),
        Metric::Dot => a.iter().zip(b).map(|(x, y)| x * y).sum(),
        Metric::Cosine => {
            let n = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
            a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>() / (n(a) * n(b))
        }
    }
}

/// Recall@K medio frente al top-K exacto en `f32`.
fn recall(c: &Collection, metric: Metric, ids: &[u64], rows: &[Vec<f32>], queries: &[Vec<f32>], nprobe: Option<u32>) -> f64 {
    let opts = SearchOpts { k: K, min_score: Some(f32::NEG_INFINITY), nprobe, ef: None };
    let mut hits = 0;
    for q in queries {
        let mut truth: Vec<(f32, u64)> = rows.iter().zip(ids).map(|(v, &id)| (score(metric, q, v), id)).collect();
        truth.sort_by(|a, b| b.0.total_cmp(&a.0));
        let truth: Vec<u64> = truth[..K].iter().map(|t| t.1).collect();
        hits += c.search(q, &opts).unwrap().iter().filter(|h| truth.contains(&h.id)).count();
    }
    hits as f64 / (queries.len() * K) as f64
}

/// Con re-rank, el recall es alto con cualquier número de bits, plano e
/// IVF: la cota afinada no pierde vecinos. Sin re-rank (solo plano: IVF
/// necesita los int8 para entrenar) la puntuación es la estimación, y cada
/// bit más la mejora: es lo que mide la precisión del código. Con 1 bit,
/// ~0,26; con 3, ~0,70.
#[test]
fn more_bits_estimate_better_and_rerank_stays_exact() {
    let mut g = Gen(11);
    let rows = g.rows(3000, 60, 0.6);
    let queries: Vec<Vec<f32>> = g.rows(40, 60, 0.6);
    let build = |metric: Metric, bits: u8, rerank: bool| {
        let opts = CollectionOpts { rerank, code_bits: bits, ..CollectionOpts::new("m", D as u32, metric) };
        let c = Collection::create(Box::new(MemStorage::new()), opts).unwrap();
        let ids = insert(&c, "a", &rows);
        (c, ids)
    };
    for metric in [Metric::Cosine, Metric::L2] {
        let mut plain = Vec::new();
        for bits in 1..=4u8 {
            let (c, ids) = build(metric, bits, true);
            let r = recall(&c, metric, &ids, &rows, &queries, None);
            assert!(r >= 0.97, "{metric:?} plano, {bits} bits, re-rank: {r}");
            c.train(&TrainOpts { index: IndexKind::Ivf, nlist: Some(16), ..TrainOpts::default() }).unwrap();
            assert!(c.check().unwrap());
            let r = recall(&c, metric, &ids, &rows, &queries, Some(16));
            assert!(r >= 0.97, "{metric:?} IVF, {bits} bits, re-rank: {r}");

            let (c, ids) = build(metric, bits, false);
            assert!(c.check().unwrap());
            plain.push(recall(&c, metric, &ids, &rows, &queries, None));
        }
        assert!(plain[2] >= plain[0] + 0.3, "{metric:?} sin re-rank: {plain:?}");
        assert!(plain.windows(2).all(|w| w[1] >= w[0] + 0.05), "{metric:?} sin re-rank: {plain:?}");
    }
}

/// Los bits se fijan al crear, se guardan en META y la base se reabre,
/// borra, entrena y busca igual.
#[test]
fn the_bits_survive_reopen_delete_and_train() {
    let mut g = Gen(5);
    let rows = g.rows(400, 8, 0.3);
    let s = Arc::new(MemStorage::new());
    let ids = {
        let c = Collection::create(Box::new(s.clone()), CollectionOpts { code_bits: 3, ..CollectionOpts::new("m", D as u32, Metric::Dot) }).unwrap();
        insert(&c, "a", &rows)
    };
    let c = Collection::open(Box::new(s.clone())).unwrap();
    assert_eq!(c.info().code_bits, 3);
    let schema = c.db().begin_read().get(0x01, b"schema").unwrap().unwrap();
    assert_eq!(schema, 5u32.to_le_bytes());
    c.delete(ids[0]).unwrap();
    c.train(&TrainOpts { index: IndexKind::Ivf, nlist: Some(4), ..TrainOpts::default() }).unwrap();
    assert!(c.check().unwrap());
    let opts = SearchOpts { k: 1, min_score: Some(f32::NEG_INFINITY), nprobe: Some(4), ef: None };
    assert_eq!(c.search(&rows[7], &opts).unwrap()[0].id, ids[7]);
    let late = insert(&c, "b", &g.rows(20, 8, 0.3));
    assert!(c.check().unwrap());
    assert_eq!(late.len(), 20);
}

#[test]
fn bits_out_of_range_are_refused() {
    for bits in [0u8, 5, 255] {
        let opts = CollectionOpts { code_bits: bits, ..CollectionOpts::new("m", D as u32, Metric::Cosine) };
        assert_eq!(Collection::create(Box::new(MemStorage::new()), opts).err(), Some(Error::InvalidCodeBits { bits, max: 4 }));
    }
}
