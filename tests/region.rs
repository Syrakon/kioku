//! La región plana de int8 (esquema 4, `src/collection/region.rs`) vista
//! desde fuera: dimensiones por encima de lo que cabe en línea, borrados con
//! lápida y páginas que se liberan, el re-rank leído del almacenamiento y
//! las bases antiguas con VECS, que siguen funcionando.
#![cfg(feature = "std")]

mod legacy;

use std::sync::Arc;

use kioku::collection::DEFAULT_SEED;
use kioku::quant::{int8, Rotation};
use kioku::storage::MemStorage;
use kioku::{Chunk, Collection, CollectionOpts, IndexKind, Metric, Options, SearchOpts, SourceRef, TrainOpts};
#[cfg(feature = "encryption")]
use kioku::{Algorithm, Encryption};

const NS_VECS: u8 = 0x04;
const NS_REGION: u8 = 0x0D;

struct Gen(u64);

impl Gen {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) - 0.5
    }

    /// Racimos: `centers` direcciones comunes más ruido, para que los
    /// vecinos signifiquen algo.
    fn rows(&mut self, n: usize, dim: usize, centers: usize) -> Vec<Vec<f32>> {
        let cs: Vec<Vec<f32>> = (0..centers).map(|_| (0..dim).map(|_| self.next()).collect()).collect();
        (0..n).map(|i| cs[i % centers].iter().map(|c| c + 0.3 * self.next()).collect()).collect()
    }
}

fn src(uri: &str) -> SourceRef<'_> {
    SourceRef { uri, content_hash: [1; 32], indexed_at: 0 }
}

fn insert(c: &Collection, uri: &str, rows: &[Vec<f32>]) -> Vec<u64> {
    let chunks: Vec<Chunk<'_>> = rows.iter().map(|v| Chunk { embedding: v, text: uri, span: (0, 1) }).collect();
    c.insert(&src(uri), &chunks).unwrap()
}

fn top1(c: &Collection, q: &[f32]) -> u64 {
    let opts = SearchOpts { k: 1, min_score: Some(f32::NEG_INFINITY), ..SearchOpts::default() };
    c.search(q, &opts).unwrap()[0].id
}

fn keys(c: &Collection, ns: u8) -> usize {
    let r = c.db().begin_read();
    let mut cur = r.scan(ns, &[], &[0xff; 9]).unwrap();
    let mut n = 0;
    while cur.next().unwrap().is_some() {
        n += 1;
    }
    n
}

/// D = 40.000: cada int8 (40.004 B) cruza dos o tres páginas de región de
/// 32 KB. Insertar, buscar, borrar, sustituir, entrenar y reabrir, con los
/// invariantes al día tras cada paso.
#[test]
fn a_dimension_far_beyond_a_page_works_end_to_end() {
    const D: usize = 40_000;
    let s = Arc::new(MemStorage::new());
    let rows = Gen(7).rows(60, D, 6);
    let c = Collection::create(Box::new(s.clone()), CollectionOpts::new("m", D as u32, Metric::Cosine)).unwrap();
    let a = insert(&c, "a", &rows[..30]);
    let b = insert(&c, "b", &rows[30..]);
    assert!(c.check().unwrap());
    for (i, id) in a.iter().chain(&b).enumerate().step_by(7) {
        assert_eq!(top1(&c, &rows[i]), *id);
    }

    assert!(c.delete(a[3]).unwrap());
    assert_ne!(top1(&c, &rows[3]), a[3]);
    assert!(c.check().unwrap());

    let again = c.replace_source(&src("a"), &rows[..30].iter().map(|v| Chunk { embedding: v, text: "a", span: (0, 1) }).collect::<Vec<_>>()).unwrap();
    assert!(c.check().unwrap());
    assert_eq!(top1(&c, &rows[3]), again[3]);

    let rep = c.train(&TrainOpts { index: IndexKind::Ivf, nlist: Some(4), ..TrainOpts::default() }).unwrap();
    assert_eq!(rep.vectors, 60);
    assert!(c.check().unwrap());
    let all = SearchOpts { k: 1, min_score: Some(f32::NEG_INFINITY), nprobe: Some(4), ef: None };
    assert_eq!(c.search(&rows[40], &all).unwrap()[0].id, b[10]);
    drop(c);

    let c = Collection::open(Box::new(s.clone())).unwrap();
    assert!(c.check().unwrap());
    assert_eq!(c.search(&rows[40], &all).unwrap()[0].id, b[10]);
    assert_eq!(keys(&c, NS_VECS), 0, "una base nueva no escribe VECS");
}

/// Borrar todos los vectores de una página la libera; borrar parte de ella
/// deja lápidas y la página. Al final no queda ninguna.
#[test]
fn pages_without_live_vectors_are_freed() {
    const D: usize = 1000; // 1.028 B por int8: ~3 por página de 4 KB
    let opts = CollectionOpts::new("m", D as u32, Metric::Dot);
    let c = Collection::create_with(Box::new(MemStorage::new()), opts, Options { page_size: 4096, ..Options::default() }).unwrap();
    let rows = Gen(3).rows(40, D, 4);
    let ids = insert(&c, "a", &rows[..20]);
    insert(&c, "b", &rows[20..]);
    let full = keys(&c, NS_REGION);
    assert!(full >= 10, "{full} páginas");

    for &id in ids.iter().step_by(2) {
        assert!(c.delete(id).unwrap());
    }
    assert!(c.check().unwrap());
    assert_eq!(keys(&c, NS_REGION), full, "con la mitad viva no se libera ninguna");

    assert!(c.delete_source("a").unwrap());
    assert!(c.check().unwrap());
    assert!(keys(&c, NS_REGION) < full);
    assert!(c.delete_source("b").unwrap());
    assert!(c.check().unwrap());
    assert_eq!(keys(&c, NS_REGION), 0);

    // Y se vuelve a llenar sin problema, también sobre páginas recreadas.
    let ids = insert(&c, "c", &rows[..10]);
    assert!(c.check().unwrap());
    assert_eq!(top1(&c, &rows[4]), ids[4]);
}

/// Con el límite de RAM por debajo de lo que ocupan los int8, el re-rank los
/// lee de la región uno a uno, y el resultado es el mismo que en RAM.
#[test]
fn rerank_from_storage_matches_rerank_in_ram() {
    const D: usize = 384;
    let c = Collection::create(Box::new(MemStorage::new()), CollectionOpts::new("m", D as u32, Metric::Cosine)).unwrap();
    let rows = Gen(11).rows(600, D, 30);
    insert(&c, "a", &rows);
    let opts = SearchOpts { k: 10, min_score: Some(f32::NEG_INFINITY), ..SearchOpts::default() };
    let ram: Vec<Vec<(u64, f32)>> = rows.iter().step_by(37).map(|q| c.search(q, &opts).unwrap().iter().map(|h| (h.id, h.score)).collect()).collect();
    assert!(c.hot_bytes() > 600 * (D + 4), "los int8 están en RAM");

    c.set_rerank_ram_max(1000);
    let disk: Vec<Vec<(u64, f32)>> = rows.iter().step_by(37).map(|q| c.search(q, &opts).unwrap().iter().map(|h| (h.id, h.score)).collect()).collect();
    assert!(c.hot_bytes() < 600 * (D + 4), "y ahora no");
    assert_eq!(ram, disk);
}

/// El grafo guarda ids que luego se borran: su int8 ya no está (lápida o
/// página liberada) y la búsqueda los salta sin error.
#[test]
fn the_graph_skips_deleted_vectors() {
    const D: usize = 256;
    let c = Collection::create(Box::new(MemStorage::new()), CollectionOpts::new("m", D as u32, Metric::Cosine)).unwrap();
    let rows = Gen(5).rows(300, D, 10);
    let a = insert(&c, "a", &rows[..150]);
    let b = insert(&c, "b", &rows[150..]);
    c.train(&TrainOpts { index: IndexKind::Graph, ..TrainOpts::default() }).unwrap();
    for &id in a.iter().step_by(3) {
        c.delete(id).unwrap();
    }
    assert!(c.delete_source("b").unwrap());
    assert!(c.check().unwrap());
    let opts = SearchOpts { k: 10, min_score: Some(f32::NEG_INFINITY), ..SearchOpts::default() };
    for q in rows.iter().step_by(13) {
        for h in c.search(q, &opts).unwrap() {
            assert!(!b.contains(&h.id) && !a.iter().step_by(3).any(|&d| d == h.id), "{} está borrado", h.id);
        }
    }
    // Los insertados después del grafo se leen también de la región.
    let late = insert(&c, "late", &rows[150..160]);
    assert_eq!(top1(&c, &rows[155]), late[5]);
}

/// Una base del esquema 2 con re-rank (un int8 por id en VECS) se sigue
/// leyendo, escribiendo y entrenando como antes, sin tocar la región.
#[test]
fn a_schema_2_base_with_vecs_keeps_working() {
    const D: usize = 128;
    let s = Arc::new(MemStorage::new());
    let rows = Gen(9).rows(80, D, 8);
    {
        // Se fabrica a mano: una base sin re-rank y con códigos de 1 bit,
        // pasada al esquema 2 (`legacy`), a la que se le añaden los int8 en
        // VECS y la marca de re-rank.
        let opts = CollectionOpts { rerank: false, code_bits: 1, ..CollectionOpts::new("m", D as u32, Metric::Dot) };
        let c = Collection::create(Box::new(s.clone()), opts).unwrap();
        let ids = insert(&c, "a", &rows[..40]);
        drop(c);
        let c = legacy::reopen_as(&s, 2);
        let rot = Rotation::new(D, DEFAULT_SEED).unwrap();
        let mut tx = c.db().begin_write().unwrap();
        for (v, id) in rows.iter().zip(&ids) {
            let r = rot.apply_vec(v).unwrap();
            tx.put(NS_VECS, &id.to_be_bytes(), &int8::encode(&r, r.len()).unwrap()).unwrap();
        }
        tx.put(0x01, b"rerank", &[1]).unwrap();
        tx.commit().unwrap();
    }
    let c = Collection::open(Box::new(s.clone())).unwrap();
    assert!(c.info().rerank);
    assert!(c.check().unwrap());
    let more = insert(&c, "b", &rows[40..]);
    assert_eq!(keys(&c, NS_VECS), 80);
    assert_eq!(keys(&c, NS_REGION), 0);
    c.delete(more[0]).unwrap();
    assert_eq!(keys(&c, NS_VECS), 79);
    assert!(c.check().unwrap());
    c.train(&TrainOpts { index: IndexKind::Ivf, nlist: Some(4), ..TrainOpts::default() }).unwrap();
    assert!(c.check().unwrap());
    let opts = SearchOpts { k: 1, min_score: Some(f32::NEG_INFINITY), nprobe: Some(4), ef: None };
    assert_eq!(c.search(&rows[50], &opts).unwrap()[0].id, more[10]);
}

/// Cifrada, la página lógica es más pequeña que la física: la región usa la
/// lógica, cada página de región sigue cabiendo en una de overflow, y la
/// base se reabre con la misma clave.
#[cfg(feature = "encryption")]
#[test]
fn an_encrypted_base_sizes_its_region_by_the_logical_page() {
    const D: usize = 5000;
    let s = Arc::new(MemStorage::new());
    let engine = Options {
        page_size: 8192,
        encryption: Some(Encryption { key: [5; 32], algorithm: Algorithm::XChaCha20Poly1305 }),
        cache_pages: 64,
        ..Options::default()
    };
    let rows = Gen(13).rows(30, D, 3);
    let ids = {
        let c = Collection::create_with(Box::new(s.clone()), CollectionOpts::new("m", D as u32, Metric::Cosine), engine).unwrap();
        let ids = insert(&c, "a", &rows);
        assert!(c.check().unwrap());
        ids
    };
    let c = Collection::open_with(Box::new(s.clone()), engine).unwrap();
    assert!(c.check().unwrap());
    assert_eq!(top1(&c, &rows[17]), ids[17]);
}
