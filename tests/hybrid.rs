//! Búsqueda híbrida (vectorial + BM25 con RRF) vista desde fuera: que funde
//! las dos listas, que cada peso a 0 deja exactamente la otra, y los
//! errores de bases incompatibles.
#![cfg(feature = "std")]

use kioku::storage::MemStorage;
use kioku::{search_hybrid, Chunk, Collection, CollectionOpts, Error, HybridOpts, Metric, SearchOpts, SourceRef};

const DIM: u32 = 8;

fn base(model: &str, lexical: bool) -> Collection {
    let o = CollectionOpts { lexical, ..CollectionOpts::new(model, DIM, Metric::Cosine) };
    Collection::create(Box::new(MemStorage::new()), o).unwrap()
}

/// Eje `j`: un vector que solo apunta en esa dirección, con algo de ruido
/// en otra para que no haya empates exactos.
fn axis(j: usize, noise: f32) -> Vec<f32> {
    let mut v = vec![0.0; DIM as usize];
    v[j] = 1.0;
    v[(j + 1) % DIM as usize] = noise;
    v
}

fn put(c: &Collection, uri: &str, chunks: &[(&str, Vec<f32>)]) {
    let cs: Vec<Chunk<'_>> = chunks.iter().map(|(t, e)| Chunk { embedding: e, text: t, span: (0, t.len() as u64) }).collect();
    c.replace_source(&SourceRef { uri, content_hash: [0; 32], indexed_at: 0 }, &cs).unwrap();
}

fn texts(h: &[kioku::Hit]) -> Vec<&str> {
    h.iter().map(|h| h.text.as_str()).collect()
}

/// Cuatro fragmentos: dos cerca de la consulta en vectores, dos con el
/// término exacto; uno de cada par es el mismo.
fn corpus() -> Collection {
    let c = base("m", true);
    put(&c, "a", &[
        ("retry policy with exponential backoff", axis(0, 0.1)),
        ("timeouts and retries in the client", axis(0, 0.3)),
        ("error code E4021 means quota exceeded", axis(0, 0.2)),
        ("E4021 appears in the billing logs", axis(4, 0.1)),
        ("unrelated notes about fonts", axis(6, 0.1)),
    ]);
    c
}

#[test]
fn fuses_both_lists() {
    let c = corpus();
    let q = axis(0, 0.0);
    let h = c.search_hybrid(&q, "E4021", &HybridOpts { k: 5, ..HybridOpts::default() }).unwrap();
    // En las dos listas: primero. Luego, los primeros de cada una.
    assert_eq!(h[0].text, "error code E4021 means quota exceeded");
    assert!(texts(&h[..3]).contains(&"retry policy with exponential backoff"));
    assert!(texts(&h[..3]).contains(&"E4021 appears in the billing logs"));
    assert!(h.windows(2).all(|w| w[0].score >= w[1].score));
    // Segundo en las dos (en BM25 gana el fragmento más corto).
    assert!((h[0].score - 2.0 / 62.0).abs() < 1e-6, "{}", h[0].score);
    assert_eq!(h.len(), 5);
}

#[test]
fn a_zero_weight_leaves_the_other_list() {
    let c = corpus();
    let q = axis(0, 0.0);
    let only_v = c.search_hybrid(&q, "E4021", &HybridOpts { k: 5, text_weight: 0.0, ..HybridOpts::default() }).unwrap();
    let v = c.search(&q, &SearchOpts { k: 5, ..SearchOpts::default() }).unwrap();
    assert_eq!(texts(&only_v), texts(&v));

    let only_t = c.search_hybrid(&q, "E4021", &HybridOpts { k: 5, vector_weight: 0.0, ..HybridOpts::default() }).unwrap();
    assert_eq!(texts(&only_t), texts(&c.search_text("E4021", 5).unwrap()));
    assert_eq!(only_t.len(), 2);

    // Sin términos útiles, solo cuenta la lista vectorial.
    let stop = c.search_hybrid(&q, "the and of", &HybridOpts { k: 5, ..HybridOpts::default() }).unwrap();
    assert_eq!(texts(&stop), texts(&v));
}

#[test]
fn depth_limits_the_candidates() {
    let c = corpus();
    let q = axis(0, 0.0);
    // depth < k: se usa k.
    let h = c.search_hybrid(&q, "E4021", &HybridOpts { k: 5, depth: 1, ..HybridOpts::default() }).unwrap();
    assert_eq!(h.len(), 5);
    // Un tope de re-rank menor que la profundidad no recorta la lista.
    let o = HybridOpts { k: 5, max_rerank: Some(1), text_weight: 0.0, ..HybridOpts::default() };
    assert_eq!(c.search_hybrid(&q, "", &o).unwrap().len(), 5);
    let h = c.search_hybrid(&q, "", &HybridOpts { k: 0, ..HybridOpts::default() }).unwrap();
    assert!(h.is_empty());
}

#[test]
fn many_bases_and_errors() {
    let (a, b) = (base("m", true), base("m", true));
    put(&a, "a", &[("alpha beta", axis(0, 0.1))]);
    put(&b, "b", &[("gamma E4021", axis(3, 0.1))]);
    let h = search_hybrid(&[&a, &b], &axis(0, 0.0), "E4021", &HybridOpts::default()).unwrap();
    assert_eq!(h.len(), 2);
    let top: Vec<_> = h.iter().map(|h| (h.base, h.uri.as_str())).collect();
    assert!(top.contains(&(0, "a")) && top.contains(&(1, "b")));

    let plain = base("m", false);
    let other = base("other", true);
    let o = HybridOpts::default();
    assert_eq!(search_hybrid(&[&a, &plain], &axis(0, 0.0), "x", &o).err(), Some(Error::LexicalDisabled { base: 1 }));
    assert_eq!(search_hybrid(&[&a, &other], &axis(0, 0.0), "x", &o).err(), Some(Error::ModelMismatch { a: 0, b: 1 }));
    assert!(search_hybrid(&[], &axis(0, 0.0), "x", &o).unwrap().is_empty());
}
