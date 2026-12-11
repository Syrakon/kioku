//! `Collection::compact_into`: la copia no tiene páginas libres, ocupa menos
//! que una base entrenada, responde igual, se puede seguir escribiendo, y
//! reparte la región plana en páginas de otro tamaño o cifradas. Una base
//! con catálogo no se copia.
#![cfg(feature = "std")]

use std::sync::Arc;

use kioku::collection::{required_page_size, DEFAULT_CACHE_PAGES, DEFAULT_SEED};
use kioku::quant::{int8, Rotation};
use kioku::collection::COMPACT_SUFFIX;
use kioku::storage::{FileStorage, MemStorage};
use kioku::{Chunk, Collection, CollectionOpts, Error, IndexDef, IndexKind, Metric, Options, SearchOpts, SourceRef, Storage, TrainOpts};

mod legacy;

const D: usize = 64;
const NS_VECS: u8 = 0x04;

struct Gen(u64);

impl Gen {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) - 0.5
    }

    fn rows(&mut self, n: usize, centers: usize) -> Vec<Vec<f32>> {
        let cs: Vec<Vec<f32>> = (0..centers).map(|_| (0..D).map(|_| self.next()).collect()).collect();
        (0..n).map(|i| cs[i % centers].iter().map(|c| c + 0.5 * self.next()).collect()).collect()
    }
}

fn engine(page_size: u32) -> Options {
    Options { page_size, cache_pages: DEFAULT_CACHE_PAGES, ..Options::default() }
}

/// Páginas del fichero que no usa nadie. Una copia tiene una: la raíz vacía
/// de la base recién creada, que la copia sustituye.
fn free_pages(c: &Collection, s: &MemStorage) -> u64 {
    let mut w = c.db().begin_write().unwrap();
    let page = u64::from(w.page_size());
    s.len().unwrap() / page - u64::from(w.pages_in_use())
}

/// Una base con texto, fuentes borradas, fragmentos sueltos borrados y IVF:
/// todo lo que deja páginas libres por medio.
fn churned(s: &Arc<MemStorage>, rows: &[Vec<f32>]) -> Collection {
    let opts = CollectionOpts { lexical: true, ..CollectionOpts::new("m", D as u32, Metric::Cosine) };
    let c = Collection::create_with(Box::new(s.clone()), opts, engine(required_page_size(D as u32))).unwrap();
    let words = ["alpha", "beta", "gamma", "delta"];
    for (i, batch) in rows.chunks(100).enumerate() {
        let texts: Vec<String> = (0..batch.len()).map(|j| format!("{} {i} {j}", words[(i + j) % 4])).collect();
        let chunks: Vec<Chunk<'_>> = batch.iter().zip(&texts).map(|(v, t)| Chunk { embedding: v, text: t, span: (0, t.len() as u64) }).collect();
        let ids = c.insert(&SourceRef { uri: &format!("doc{i}"), content_hash: [1; 32], indexed_at: 0 }, &chunks).unwrap();
        if i % 5 == 0 {
            c.delete(ids[3]).unwrap();
        }
    }
    c.delete_source("doc7").unwrap();
    c.train(&TrainOpts { index: IndexKind::Ivf, nlist: Some(16), ..TrainOpts::default() }).unwrap();
    assert!(c.check().unwrap());
    c
}

fn same_hits(a: &Collection, b: &Collection, queries: &[Vec<f32>], opts: &SearchOpts) {
    for q in queries {
        let (x, y) = (a.search(q, opts).unwrap(), b.search(q, opts).unwrap());
        let key = |h: &kioku::Hit| (h.id, h.score.to_bits(), h.uri.clone(), h.chunk, h.span, h.text.clone());
        assert_eq!(x.iter().map(key).collect::<Vec<_>>(), y.iter().map(key).collect::<Vec<_>>());
    }
}

fn same_answers(a: &Collection, b: &Collection, queries: &[Vec<f32>]) {
    same_hits(a, b, queries, &SearchOpts { k: 10, min_score: Some(f32::NEG_INFINITY), nprobe: Some(16), ef: None });
    let (x, y) = (a.search_text("gamma", 20).unwrap(), b.search_text("gamma", 20).unwrap());
    assert_eq!(x.iter().map(|h| h.id).collect::<Vec<_>>(), y.iter().map(|h| h.id).collect::<Vec<_>>());
}

#[test]
fn a_compacted_copy_has_no_free_pages_and_answers_the_same() {
    let mut g = Gen(3);
    let rows = g.rows(3000, 30);
    let queries = g.rows(20, 30);
    let s = Arc::new(MemStorage::new());
    let c = churned(&s, &rows);
    assert!(free_pages(&c, &s) > 0);

    let t = Arc::new(MemStorage::new());
    let copy = c.compact_into(Box::new(t.clone()), engine(required_page_size(D as u32))).unwrap();
    assert!(copy.check().unwrap());
    assert_eq!(free_pages(&copy, &t), 1);
    assert!(t.len().unwrap() < s.len().unwrap(), "{} frente a {}", t.len().unwrap(), s.len().unwrap());
    assert_eq!(copy.stats().unwrap(), c.stats().unwrap());
    assert_eq!(copy.info(), c.info());
    assert_eq!(copy.code_bits().unwrap(), c.code_bits().unwrap());
    same_answers(&c, &copy, &queries);

    // Reabierta, sigue igual y admite escrituras.
    drop(copy);
    let copy = Collection::open(Box::new(t.clone())).unwrap();
    same_answers(&c, &copy, &queries);
    let more = g.rows(50, 30);
    let chunks: Vec<Chunk<'_>> = more.iter().map(|v| Chunk { embedding: v, text: "late gamma", span: (0, 1) }).collect();
    copy.insert(&SourceRef { uri: "late", content_hash: [2; 32], indexed_at: 0 }, &chunks).unwrap();
    copy.delete_source("doc3").unwrap();
    assert!(copy.check().unwrap());
}

/// Con otra página, la región se reparte con la capacidad nueva; cifrada,
/// con la de la página lógica.
#[test]
fn the_copy_rechunks_the_region_for_another_page() {
    let mut g = Gen(5);
    let rows = g.rows(1500, 20);
    let queries = g.rows(10, 20);
    let c = churned(&Arc::new(MemStorage::new()), &rows);
    let mut targets = vec![engine(8192), engine(4096 * 4)];
    #[cfg(feature = "encryption")]
    targets.push(Options { encryption: Some(kioku::Encryption { key: [9; 32], algorithm: kioku::Algorithm::XChaCha20Poly1305 }), ..engine(4096) });
    for e in targets {
        let t = Arc::new(MemStorage::new());
        let copy = c.compact_into(Box::new(t.clone()), e).unwrap();
        assert!(copy.check().unwrap());
        assert_eq!(free_pages(&copy, &t), 1);
        same_answers(&c, &copy, &queries);
        drop(copy);
        let copy = Collection::open_with(Box::new(t.clone()), e).unwrap();
        assert!(copy.check().unwrap());
        same_answers(&c, &copy, &queries);
    }
}

fn insert(c: &Collection, uri: &str, rows: &[Vec<f32>]) -> Vec<u64> {
    let chunks: Vec<Chunk<'_>> = rows.iter().map(|v| Chunk { embedding: v, text: uri, span: (0, 1) }).collect();
    c.insert(&SourceRef { uri, content_hash: [1; 32], indexed_at: 0 }, &chunks).unwrap()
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

/// Copia `c` y comprueba lo común: pasa `check`, una sola página libre, el
/// mismo esquema y las mismas respuestas, también reabierta. Devuelve la
/// copia abierta.
fn copied(c: &Collection, queries: &[Vec<f32>], opts: &SearchOpts) -> Collection {
    let t = Arc::new(MemStorage::new());
    let copy = c.compact_into(Box::new(t.clone()), engine(required_page_size(D as u32))).unwrap();
    assert!(copy.check().unwrap());
    assert_eq!(free_pages(&copy, &t), 1);
    let schema = |c: &Collection| c.db().begin_read().get(0x01, b"schema").unwrap();
    assert_eq!(schema(&copy), schema(c));
    same_hits(c, &copy, queries, opts);
    drop(copy);
    let copy = Collection::open(Box::new(t)).unwrap();
    assert!(copy.check().unwrap());
    same_hits(c, &copy, queries, opts);
    copy
}

/// Los esquemas 2 a 5 se copian en su formato: VECS y los registros
/// completos pasan tal cual, y la copia se sigue escribiendo como la base.
#[test]
fn older_schemas_are_copied_in_their_format() {
    let mut g = Gen(11);
    let rows = g.rows(400, 8);
    let queries = g.rows(10, 8);
    let opts = SearchOpts { k: 10, min_score: Some(f32::NEG_INFINITY), nprobe: Some(4), ef: None };
    // Esquema 2 con re-rank: un int8 por id en VECS, fabricado a mano como
    // en `tests/region.rs`.
    let s = Arc::new(MemStorage::new());
    let o = CollectionOpts { rerank: false, code_bits: 1, ..CollectionOpts::new("m", D as u32, Metric::Cosine) };
    let c = Collection::create(Box::new(s.clone()), o).unwrap();
    let ids = insert(&c, "a", &rows[..300]);
    drop(c);
    {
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
    c.delete(ids[7]).unwrap();
    c.train(&TrainOpts { index: IndexKind::Ivf, nlist: Some(4), ..TrainOpts::default() }).unwrap();
    let copy = copied(&c, &queries, &opts);
    assert_eq!(keys(&copy, NS_VECS), 299);
    insert(&copy, "b", &rows[300..]);
    assert_eq!(keys(&copy, NS_VECS), 399);
    assert!(copy.check().unwrap());

    for (schema, rerank, code_bits, lexical) in [(3u32, false, 1, true), (4, true, 1, false), (5, true, 2, true)] {
        let s = Arc::new(MemStorage::new());
        let o = CollectionOpts { rerank, code_bits, lexical, ..CollectionOpts::new("m", D as u32, Metric::Cosine) };
        drop(Collection::create(Box::new(s.clone()), o).unwrap());
        let c = legacy::reopen_as(&s, schema);
        let ids = insert(&c, "a", &rows[..300]);
        c.delete(ids[3]).unwrap();
        if rerank {
            c.train(&TrainOpts { index: IndexKind::Ivf, nlist: Some(4), ..TrainOpts::default() }).unwrap();
        }
        let copy = copied(&c, &queries, &opts);
        insert(&copy, "b", &rows[300..]);
        assert!(copy.delete_source("a").unwrap());
        assert!(copy.check().unwrap(), "esquema {schema}");
    }
}

/// El grafo se copia en crudo y responde igual con cualquier `ef`.
#[test]
fn a_graph_base_is_copied() {
    let mut g = Gen(13);
    let rows = g.rows(2000, 20);
    let queries = g.rows(10, 20);
    let c = Collection::create(Box::new(MemStorage::new()), CollectionOpts::new("m", D as u32, Metric::Cosine)).unwrap();
    let ids = insert(&c, "a", &rows);
    c.delete(ids[5]).unwrap();
    c.train(&TrainOpts { index: IndexKind::Graph, ..TrainOpts::default() }).unwrap();
    let mut copy = None;
    for ef in [None, Some(16), Some(200)] {
        copy = Some(copied(&c, &queries, &SearchOpts { k: 10, min_score: Some(f32::NEG_INFINITY), nprobe: None, ef }));
    }
    // El grafo copiado lleva la transacción de la copia: entrenado otra vez
    // en ella, la caché, que ya tiene el copiado, toma el nuevo.
    let copy = copy.unwrap();
    let late = g.rows(200, 20);
    let late_ids = insert(&copy, "b", &late);
    copy.train(&TrainOpts { index: IndexKind::Graph, ..TrainOpts::default() }).unwrap();
    assert!(copy.check().unwrap());
    let top1 = SearchOpts { k: 1, min_score: Some(f32::NEG_INFINITY), nprobe: None, ef: Some(200) };
    let found = late.iter().zip(&late_ids).filter(|(v, id)| copy.search(v, &top1).unwrap()[0].id == **id).count();
    assert!(found >= 190, "{found} de 200");
}

fn first_byte(_key: &[u8], value: &[u8]) -> Vec<Vec<u8>> {
    value.first().map(|b| vec![vec![*b]]).unwrap_or_default()
}

#[test]
fn a_base_with_a_catalog_is_not_copied() {
    let c = Collection::create(Box::new(MemStorage::new()), CollectionOpts::new("m", D as u32, Metric::Cosine)).unwrap();
    let def = IndexDef { id: 1, name: "integrator", version: 1, ns: 0x40, unique: false, extract: first_byte };
    c.db().define_index(def).unwrap();
    assert_eq!(c.compact_into(Box::new(MemStorage::new()), Options::default()).err(), Some(Error::CatalogInUse));
}

/// Directorio propio de un test, vacío.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kioku-compact-{}-{name}", std::process::id()));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn tmp_of(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap().to_os_string();
    name.push(COMPACT_SUFFIX);
    path.with_file_name(name)
}

/// En su sitio: el fichero encoge, responde igual, no queda temporal, y un
/// temporal de una llamada cortada se pisa.
#[test]
fn compact_file_replaces_the_base_in_place() {
    let mut g = Gen(17);
    let rows = g.rows(2000, 20);
    let queries = g.rows(10, 20);
    let s = Arc::new(MemStorage::new());
    let c = churned(&s, &rows);
    let dir = scratch("in-place");
    let path = dir.join("base.kioku");
    std::fs::write(&path, s.snapshot()).unwrap();
    std::fs::write(tmp_of(&path), vec![7u8; 1 << 20]).unwrap();
    let before = std::fs::metadata(&path).unwrap().len();

    let copy = Collection::compact_file(&path, engine(required_page_size(D as u32))).unwrap();
    assert!(copy.check().unwrap());
    same_answers(&c, &copy, &queries);
    assert!(!tmp_of(&path).exists());
    let after = std::fs::metadata(&path).unwrap().len();
    assert!(after < before, "{after} frente a {before}");
    drop(copy);
    let copy = Collection::open(Box::new(FileStorage::open(&path).unwrap())).unwrap();
    same_answers(&c, &copy, &queries);
    drop(copy);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Abierta en este proceso no se toca; con catálogo, la copia falla, el
/// temporal se borra y la base queda igual.
#[test]
fn compact_file_leaves_the_base_alone_when_it_cannot_copy() {
    let dir = scratch("refused");
    let path = dir.join("base.kioku");
    let c = Collection::create(Box::new(FileStorage::open(&path).unwrap()), CollectionOpts::new("m", D as u32, Metric::Cosine)).unwrap();
    insert(&c, "a", &Gen(19).rows(50, 5));
    assert_eq!(Collection::compact_file(&path, engine(required_page_size(D as u32))).err(), Some(Error::AlreadyOpen));

    let def = IndexDef { id: 1, name: "integrator", version: 1, ns: 0x40, unique: false, extract: first_byte };
    c.db().define_index(def).unwrap();
    drop(c);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(Collection::compact_file(&path, engine(required_page_size(D as u32))).err(), Some(Error::CatalogInUse));
    assert!(!tmp_of(&path).exists());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// La copia conserva la página y el cifrado de la base.
#[cfg(feature = "encryption")]
#[test]
fn compact_file_keeps_page_and_encryption() {
    let dir = scratch("encrypted");
    let path = dir.join("base.kioku");
    let key = Some(kioku::Encryption { key: [5; 32], algorithm: kioku::Algorithm::XChaCha20Poly1305 });
    let e = Options { encryption: key, ..engine(8192) };
    let rows = Gen(23).rows(300, 6);
    {
        let c = Collection::create_with(Box::new(FileStorage::open(&path).unwrap()), CollectionOpts::new("m", D as u32, Metric::Cosine), e).unwrap();
        insert(&c, "a", &rows);
        c.train(&TrainOpts { index: IndexKind::Ivf, nlist: Some(4), ..TrainOpts::default() }).unwrap();
    }
    // Se abre con otra página pedida: la copia se queda con la de la base.
    let copy = Collection::compact_file(&path, Options { page_size: 4096, ..e }).unwrap();
    assert!(copy.check().unwrap());
    assert_eq!(copy.db().begin_write().unwrap().page_size(), 8192);
    drop(copy);
    assert!(Collection::open(Box::new(FileStorage::open(&path).unwrap())).is_err());
    let copy = Collection::open_with(Box::new(FileStorage::open(&path).unwrap()), e).unwrap();
    assert_eq!(copy.stats().unwrap().count, 300);
    drop(copy);
    std::fs::remove_dir_all(&dir).unwrap();
}
