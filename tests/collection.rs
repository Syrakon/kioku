//! Fase 2 de `docs/diseno-vectorial.md`: la colección plana vista desde
//! fuera.
//!
//! El criterio de salida de la fase está en
//! `recall_against_int8_and_f32_brute_force`: recall@10 = 1,0 frente a fuerza
//! bruta sobre el int8 (la poda por cota de la fase RaBitQ no pierde nada) y,
//! frente a f32, ningún resultado devuelto más de 0,002 de coseno por debajo
//! del verdadero décimo, con 5.000 vectores. El resto cubre procedencia,
//! umbral, búsqueda en varias bases, invariantes tras cada escritura y
//! atomicidad de `replace_source` con fallos inyectados.
#![cfg(feature = "std")]

use std::sync::Arc;

use kioku::collection::{required_page_size, Info, DEFAULT_SEED};
use kioku::quant::{dot, int8, normalize, Rotation};
use kioku::storage::{Fault, FaultStorage, MemStorage};
use kioku::{search, Chunk, Collection, CollectionOpts, Error, Metric, Options, SearchOpts, SourceRef};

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

    /// Como en `tests/quant.rs`: varianza decreciente y desplazamiento común.
    fn embedding(&mut self, dim: usize) -> Vec<f32> {
        (0..dim).map(|i| (0.3 + self.normal() / (1.0 + i as f64 / 8.0)) as f32).collect()
    }
}

fn mem() -> Box<MemStorage> {
    Box::new(MemStorage::new())
}

fn src(uri: &str) -> SourceRef<'_> {
    SourceRef { uri, content_hash: [uri.len() as u8; 32], indexed_at: 1_700_000_000 }
}

/// Inserta `vectors` como una fuente `uri`, con texto `"{uri}#{i}"`.
fn insert(c: &Collection, uri: &str, vectors: &[Vec<f32>]) -> Vec<u64> {
    let texts: Vec<String> = (0..vectors.len()).map(|i| format!("{uri}#{i}")).collect();
    let chunks: Vec<Chunk<'_>> = vectors
        .iter()
        .zip(&texts)
        .enumerate()
        .map(|(i, (v, t))| Chunk { embedding: v, text: t, span: (i as u64 * 100, i as u64 * 100 + 99) })
        .collect();
    c.insert(&src(uri), &chunks).unwrap()
}

#[test]
fn create_open_roundtrip_keeps_the_pinned_model() {
    let s = Arc::new(MemStorage::new());
    let mut opts = CollectionOpts::new("nomic-embed-text-v1.5", 768, Metric::Cosine);
    opts.ivf_threshold = 1234;
    {
        let c = Collection::create(Box::new(s.clone()), opts.clone()).unwrap();
        let mut g = Gen(1);
        insert(&c, "a.md", &[g.embedding(768), g.embedding(768)]);
    }
    let c = Collection::open(Box::new(s.clone())).unwrap();
    assert_eq!(
        c.info(),
        &Info {
            model: "nomic-embed-text-v1.5".into(),
            dim: 768,
            metric: Metric::Cosine,
            rerank: true,
            ivf_threshold: 1234,
            seed: DEFAULT_SEED,
            lexical: false,
        }
    );
    assert_eq!(c.code_bits().unwrap(), 1);
    assert_eq!(c.stats().unwrap().count, 2);
    assert!(c.check().unwrap());
}

#[test]
fn page_size_follows_the_dimension() {
    assert_eq!(required_page_size(384), 4096);
    assert_eq!(required_page_size(768), 4096);
    assert_eq!(required_page_size(1024), 8192);
    assert_eq!(required_page_size(1536), 8192);
    assert_eq!(required_page_size(3072), 16384);

    // Por encima del máximo del motor ya no crece: la región plana no pide
    // que el int8 quepa en línea.
    assert_eq!(required_page_size(9000), 32768);
    assert_eq!(required_page_size(32768), 32768);

    // Es una recomendación, no un requisito (esquema 4): con páginas de
    // 4 KB el int8 de D = 1024 (1.028 B) no cabe en línea y la base
    // funciona igual, con cada int8 repartido por la región.
    let opts = CollectionOpts::new("m", 1024, Metric::Dot);
    let small = Options { page_size: 4096, ..Options::default() };
    let c = Collection::create_with(mem(), opts.clone(), small).unwrap();
    let rows: Vec<Vec<f32>> = (0..40).map(|i| (0..1024).map(|j| ((i * 7 + j * 3) % 11) as f32 - 5.0).collect()).collect();
    let chunks: Vec<Chunk<'_>> = rows.iter().map(|v| Chunk { embedding: v, text: "t", span: (0, 1) }).collect();
    let ids = c.insert(&src("a"), &chunks).unwrap();
    assert!(c.check().unwrap());
    let opts1 = SearchOpts { k: 1, min_score: Some(f32::NEG_INFINITY), ..SearchOpts::default() };
    for (v, id) in rows.iter().zip(&ids).take(5) {
        assert_eq!(c.search(v, &opts1).unwrap()[0].id, *id);
    }
    let no_rerank = CollectionOpts { rerank: false, ..opts };
    assert!(Collection::create_with(mem(), no_rerank, small).is_ok());
}

#[test]
fn a_bare_database_or_another_schema_is_refused() {
    let s = Arc::new(MemStorage::new());
    drop(kioku::Db::create(Box::new(s.clone()), Options::default()).unwrap());
    assert_eq!(Collection::open(Box::new(s.clone())).err(), Some(Error::NotACollection));

    // Esquema 7 (más nuevo) y esquema 1 (la lista IVF dentro de VECS, sin
    // migración): los dos se rechazan sin leer nada más. Un 3 sin la marca
    // del índice léxico es corrupción: el 3 es exactamente «con índice
    // léxico». La base tiene códigos de 4 bits (los que elige D = 8): como
    // 4, la marca de los bits sobra y también es corrupción.
    for (schema, want) in [
        (7u32, Error::SchemaTooNew { found: 7, supported: 6 }),
        (1u32, Error::SchemaTooOld { found: 1, supported: 2 }),
        (3u32, Error::CorruptRecord { ns: 0x01 }),
        (4u32, Error::CorruptRecord { ns: 0x01 }),
    ] {
        let s = Arc::new(MemStorage::new());
        {
            let c = Collection::create(Box::new(s.clone()), CollectionOpts::new("m", 8, Metric::Dot)).unwrap();
            let mut tx = c.db().begin_write().unwrap();
            tx.put(0x01, b"schema", &schema.to_le_bytes()).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(Collection::open(Box::new(s.clone())).err(), Some(want));
    }
}

#[test]
fn bad_input_is_refused_before_writing() {
    let c = Collection::create(mem(), CollectionOpts::new("m", 16, Metric::Cosine)).unwrap();
    let good = vec![1.0f32; 16];
    let short = vec![1.0f32; 15];
    let zero = vec![0.0f32; 16];
    let mut nan = vec![1.0f32; 16];
    nan[3] = f32::NAN;
    let one = |v: &[f32]| c.insert(&src("x"), &[Chunk { embedding: v, text: "t", span: (0, 1) }]);
    assert_eq!(one(&short).err(), Some(Error::DimensionMismatch { expected: 16, found: 15 }));
    assert_eq!(one(&zero).err(), Some(Error::ZeroVector));
    assert_eq!(one(&nan).err(), Some(Error::NonFiniteVector));
    assert_eq!(c.stats().unwrap().count, 0);
    one(&good).unwrap();
    assert_eq!(one(&good).err(), Some(Error::SourceExists));
    assert_eq!(c.search(&short, &SearchOpts::default()).err(), Some(Error::DimensionMismatch { expected: 16, found: 15 }));
    assert_eq!(c.search(&zero, &SearchOpts::default()).err(), Some(Error::ZeroVector));
    assert!(c.check().unwrap());
}

/// Criterio de salida de la fase 2, tal como quedó decidido al medirlo
/// (`diseno-vectorial.md` §12): el diseño pedía recall@10 ≥ 0,975 frente a
/// f32, extrapolado de la fase 1, y aquí se midió **0,964**. Los fallos son
/// casi empates —peor pérdida 0,00126 de coseno, con un hueco medio entre el
/// décimo y el undécimo de 0,0006: estos datos están muy apiñados— y vienen
/// del int8, no de la búsqueda, que frente al int8 da 1,0. Se aceptó el int8
/// y el criterio frente a f32 pasó a ser la pérdida, con margen sobre lo
/// medido. El recall frente a f32 se vuelve a medir con embeddings reales en
/// la fase 4.
#[test]
fn recall_against_int8_and_f32_brute_force() {
    let dim = 384;
    let n = 5000;
    let k = 10;
    let mut g = Gen(2024);
    let data: Vec<Vec<f32>> = (0..n).map(|_| g.embedding(dim)).collect();
    let c = Collection::create(mem(), CollectionOpts::new("m", dim as u32, Metric::Cosine)).unwrap();
    let mut ids = Vec::new();
    for (b, batch) in data.chunks(500).enumerate() {
        ids.extend(insert(&c, &format!("doc{b}"), batch));
    }
    assert_eq!(ids, (0..n as u64).collect::<Vec<_>>());

    // Referencias: f32 normalizado, e int8 del vector normalizado y rotado,
    // exactamente como lo guarda la colección.
    let rot = Rotation::new(dim, DEFAULT_SEED).unwrap();
    let unit = |v: &[f32]| {
        let mut u = v.to_vec();
        assert!(normalize(&mut u));
        u
    };
    let units: Vec<Vec<f32>> = data.iter().map(|v| unit(v)).collect();
    let stored: Vec<Vec<u8>> = units
        .iter()
        .map(|u| {
            let r = rot.apply_vec(u).unwrap();
            int8::encode_keeping_norm(&r, r.len()).unwrap()
        })
        .collect();
    let top = |score: &dyn Fn(usize) -> f32| {
        let mut idx: Vec<usize> = (0..n).collect();
        idx.sort_by(|&a, &b| score(b).total_cmp(&score(a)));
        idx.truncate(k);
        idx.into_iter().map(|i| i as u64).collect::<Vec<u64>>()
    };

    let queries = 50;
    let (mut hit_int8, mut hit_f32) = (0usize, 0usize);
    let (mut worst_loss, mut worst_abs, mut gap_sum) = (0.0f64, 0.0f64, 0.0f64);
    for _ in 0..queries {
        let q = g.embedding(dim);
        let qu = unit(&q);
        let qr = rot.apply_vec(&qu).unwrap();
        let by_int8 = top(&|i| int8::Int8::parse(&stored[i], qr.len()).unwrap().dot(&qr));
        let by_f32 = {
            let mut idx: Vec<usize> = (0..n).collect();
            idx.sort_by(|&a, &b| dot(&units[b], &qu).total_cmp(&dot(&units[a], &qu)));
            idx.truncate(k + 1);
            idx.into_iter().map(|i| i as u64).collect::<Vec<u64>>()
        };
        let got: Vec<u64> = c
            .search(&q, &SearchOpts { k, min_score: None, nprobe: None, ef: None })
            .unwrap()
            .iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(got.len(), k);
        hit_int8 += got.iter().filter(|id| by_int8.contains(id)).count();
        hit_f32 += got.iter().filter(|id| by_f32[..k].contains(id)).count();
        let s = |id: u64| dot(&units[id as usize], &qu);
        let tenth = s(by_f32[k - 1]);
        let spread = f64::from(s(by_f32[0]) - tenth).max(1e-9);
        let worst = got.iter().map(|&id| s(id)).fold(f32::INFINITY, f32::min);
        worst_loss = worst_loss.max(f64::from(tenth - worst) / spread);
        worst_abs = worst_abs.max(f64::from(tenth - worst));
        gap_sum += f64::from(s(by_f32[k - 1]) - s(by_f32[k]));
    }
    println!("peor pérdida relativa {worst_loss:.4}, absoluta {worst_abs:.6}, hueco medio 10º-11º {:.6}", gap_sum / queries as f64);
    let r_int8 = hit_int8 as f64 / (k * queries) as f64;
    let r_f32 = hit_f32 as f64 / (k * queries) as f64;
    println!("recall@10: {r_int8} frente a int8, {r_f32} frente a f32");
    assert_eq!(r_int8, 1.0, "la poda RaBitQ perdió vecinos del int8");
    assert!(worst_abs <= 0.002, "un resultado queda {worst_abs:.6} de coseno por debajo del décimo (recall f32 {r_f32})");
}

#[test]
fn hits_carry_their_provenance() {
    let dim = 64;
    let mut g = Gen(5);
    let c = Collection::create(mem(), CollectionOpts::new("m", dim as u32, Metric::Dot)).unwrap();
    let a: Vec<Vec<f32>> = (0..20).map(|_| g.embedding(dim)).collect();
    let b: Vec<Vec<f32>> = (0..20).map(|_| g.embedding(dim)).collect();
    insert(&c, "notas/a.md", &a);
    insert(&c, "notas/b.md", &b);
    // La consulta es el propio fragmento 7 de b: tiene que salir primero.
    let hits = c.search(&b[7], &SearchOpts { k: 3, min_score: None, nprobe: None, ef: None }).unwrap();
    let h = &hits[0];
    assert_eq!((h.base, h.id, h.uri.as_str(), h.chunk, h.span), (0, 27, "notas/b.md", 7, (700, 799)));
    assert_eq!(h.text, "notas/b.md#7");
    assert_eq!(h.content_hash, ["notas/b.md".len() as u8; 32]);
    assert_eq!(h.indexed_at, 1_700_000_000);
    assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
}

#[test]
fn l2_and_no_rerank_rank_the_query_itself_first() {
    let dim = 128;
    let mut g = Gen(6);
    let data: Vec<Vec<f32>> = (0..300).map(|_| g.embedding(dim)).collect();
    for (metric, rerank) in [(Metric::L2, true), (Metric::Cosine, false), (Metric::L2, false)] {
        let opts = CollectionOpts { rerank, ..CollectionOpts::new("m", dim as u32, metric) };
        let c = Collection::create(mem(), opts).unwrap();
        insert(&c, "d", &data);
        for probe in [0usize, 150, 299] {
            let hits = c.search(&data[probe], &SearchOpts { k: 5, min_score: None, nprobe: None, ef: None }).unwrap();
            assert_eq!(hits[0].id, probe as u64, "{metric:?} rerank={rerank}");
        }
        assert!(c.check().unwrap());
    }
}

#[test]
fn the_threshold_turns_weak_matches_into_nothing() {
    let dim = 64;
    let mut g = Gen(7);
    let c = Collection::create(mem(), CollectionOpts::new("m", dim as u32, Metric::Cosine)).unwrap();
    let data: Vec<Vec<f32>> = (0..50).map(|_| g.embedding(dim)).collect();
    insert(&c, "d", &data);
    // Una consulta opuesta a todo: cosenos negativos.
    let away: Vec<f32> = data[0].iter().map(|x| -x).collect();
    assert!(!c.search(&away, &SearchOpts { k: 5, min_score: None, nprobe: None, ef: None }).unwrap().is_empty());
    assert!(c.search(&away, &SearchOpts { k: 5, min_score: Some(0.5), nprobe: None, ef: None }).unwrap().is_empty());

    // El umbral por defecto de la base se aplica con `None` y se puede saltar.
    c.set_default_min_score(Some(0.5)).unwrap();
    assert_eq!(c.default_min_score().unwrap(), Some(0.5));
    assert!(c.search(&away, &SearchOpts { k: 5, min_score: None, nprobe: None, ef: None }).unwrap().is_empty());
    assert!(!c.search(&away, &SearchOpts { k: 5, min_score: Some(f32::NEG_INFINITY), nprobe: None, ef: None }).unwrap().is_empty());
    // Y lo que sí es relevante sigue saliendo.
    let hits = c.search(&data[3], &SearchOpts { k: 5, min_score: None, nprobe: None, ef: None }).unwrap();
    assert_eq!(hits[0].id, 3);
    assert!(hits.iter().all(|h| h.score >= 0.5));
    c.set_default_min_score(None).unwrap();
    assert_eq!(c.default_min_score().unwrap(), None);
}

#[test]
fn search_across_bases_merges_and_refuses_mixed_models() {
    let dim = 64;
    let mut g = Gen(8);
    let opts = CollectionOpts::new("m", dim as u32, Metric::Cosine);
    let proyecto = Collection::create(mem(), opts.clone()).unwrap();
    let tema = Collection::create(mem(), opts.clone()).unwrap();
    let p: Vec<Vec<f32>> = (0..30).map(|_| g.embedding(dim)).collect();
    let t: Vec<Vec<f32>> = (0..30).map(|_| g.embedding(dim)).collect();
    insert(&proyecto, "p.md", &p);
    insert(&tema, "t.md", &t);

    let hits = search(&[&proyecto, &tema], &t[4], &SearchOpts { k: 6, min_score: None, nprobe: None, ef: None }).unwrap();
    assert_eq!(hits.len(), 6);
    assert_eq!((hits[0].base, hits[0].uri.as_str(), hits[0].chunk), (1, "t.md", 4));
    assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
    // Mezcla de verdad: el top-6 conjunto es el top-6 de la unión.
    let mut all: Vec<f32> = [&proyecto, &tema]
        .iter()
        .flat_map(|b| b.search(&t[4], &SearchOpts { k: 6, min_score: None, nprobe: None, ef: None }).unwrap())
        .map(|h| h.score)
        .collect();
    all.sort_by(|a, b| b.total_cmp(a));
    assert_eq!(hits.iter().map(|h| h.score).collect::<Vec<_>>(), all[..6]);

    let otro_modelo = Collection::create(mem(), CollectionOpts::new("otro", dim as u32, Metric::Cosine)).unwrap();
    assert_eq!(
        search(&[&proyecto, &tema, &otro_modelo], &t[4], &SearchOpts::default()).err(),
        Some(Error::ModelMismatch { a: 0, b: 2 })
    );
    let otra_metrica = Collection::create(mem(), CollectionOpts::new("m", dim as u32, Metric::Dot)).unwrap();
    assert_eq!(
        search(&[&proyecto, &otra_metrica], &t[4], &SearchOpts::default()).err(),
        Some(Error::ModelMismatch { a: 0, b: 1 })
    );
    assert!(search(&[], &t[4], &SearchOpts::default()).unwrap().is_empty());
}

#[test]
fn writes_keep_every_invariant() {
    let dim = 64;
    let mut g = Gen(9);
    let c = Collection::create(mem(), CollectionOpts::new("m", dim as u32, Metric::Cosine)).unwrap();
    let a: Vec<Vec<f32>> = (0..10).map(|_| g.embedding(dim)).collect();
    let b: Vec<Vec<f32>> = (0..5).map(|_| g.embedding(dim)).collect();
    insert(&c, "a", &a);
    insert(&c, "b", &b);
    assert!(c.check().unwrap());
    assert_eq!((c.stats().unwrap().count, c.stats().unwrap().sources), (15, 2));

    assert!(c.delete(3).unwrap());
    assert!(!c.delete(3).unwrap());
    assert!(c.check().unwrap());
    assert_eq!(c.stats().unwrap().count, 14);
    assert!(c.search(&a[3], &SearchOpts { k: 20, min_score: None, nprobe: None, ef: None }).unwrap().iter().all(|h| h.id != 3));

    // Reindexar `a` con tres fragmentos: ids nuevos, los viejos fuera.
    let a2: Vec<Vec<f32>> = (0..3).map(|_| g.embedding(dim)).collect();
    let texts = ["x", "y", "z"];
    let chunks: Vec<Chunk<'_>> =
        a2.iter().zip(texts).map(|(v, t)| Chunk { embedding: v, text: t, span: (0, 1) }).collect();
    let ids = c.replace_source(&src("a"), &chunks).unwrap();
    assert_eq!(ids, vec![15, 16, 17]);
    assert!(c.check().unwrap());
    assert_eq!((c.stats().unwrap().count, c.stats().unwrap().sources), (8, 2));
    let hits = c.search(&a2[1], &SearchOpts { k: 1, min_score: None, nprobe: None, ef: None }).unwrap();
    assert_eq!((hits[0].id, hits[0].text.as_str(), hits[0].chunk), (16, "y", 1));

    // `replace_source` sobre una fuente que no existe la crea.
    c.replace_source(&src("nueva"), &chunks[..1]).unwrap();
    assert_eq!(c.stats().unwrap().sources, 3);

    assert!(c.delete_source("b").unwrap());
    assert!(!c.delete_source("b").unwrap());
    assert!(c.check().unwrap());
    assert_eq!((c.stats().unwrap().count, c.stats().unwrap().sources), (4, 2));
    // Y se puede volver a insertar con la misma URI.
    insert(&c, "b", &b[..1]);
    assert!(c.check().unwrap());
}

/// Un fallo de E/S en cualquier escritura de `replace_source` deja la
/// colección como estaba antes o como queda después, nunca a medias, y con
/// todos los invariantes. Se barre el punto de fallo escritura a escritura.
#[test]
fn replace_source_is_atomic_under_injected_faults() {
    let dim = 64;
    let mut g = Gen(10);
    let old: Vec<Vec<f32>> = (0..40).map(|_| g.embedding(dim)).collect();
    let new: Vec<Vec<f32>> = (0..25).map(|_| g.embedding(dim)).collect();
    let texts: Vec<String> = (0..new.len()).map(|i| format!("nuevo {i}")).collect();
    let chunks: Vec<Chunk<'_>> =
        new.iter().zip(&texts).map(|(v, t)| Chunk { embedding: v, text: t, span: (0, 1) }).collect();

    let build = || {
        let s = Arc::new(FaultStorage::new(MemStorage::new(), None));
        let c = Collection::create(Box::new(s.clone()), CollectionOpts::new("m", dim as u32, Metric::Cosine)).unwrap();
        insert(&c, "doc", &old);
        insert(&c, "otro", &old[..5]);
        (s, c)
    };

    // Cuántas escrituras hace la operación sin fallos.
    let (s, c) = build();
    let before = s.write_count();
    c.replace_source(&src("doc"), &chunks).unwrap();
    let total = s.write_count() - before;
    drop(c);
    assert!(total > 2);

    let (mut saw_old, mut saw_new) = (false, false);
    for at in 1..=total + 1 {
        let (s, c) = build();
        s.set_fault(Some(Fault::AbortAt(s.write_count() + at)));
        let result = c.replace_source(&src("doc"), &chunks);
        drop(c);
        s.set_fault(None);
        let c = Collection::open(Box::new(s.clone())).unwrap();
        assert!(c.check().unwrap(), "invariantes rotos con fallo en la escritura {at}");
        let stats = c.stats().unwrap();
        let top = c.search(&new[0], &SearchOpts { k: 1, min_score: None, nprobe: None, ef: None }).unwrap();
        if stats.count == (old.len() + 5) as u64 {
            assert_ne!(top[0].text, "nuevo 0", "escritura {at}: cuenta vieja con datos nuevos");
            saw_old = true;
        } else {
            assert_eq!(stats.count, (new.len() + 5) as u64, "escritura {at}: cuenta intermedia");
            assert_eq!(top[0].text, "nuevo 0");
            saw_new = true;
        }
        if result.is_ok() {
            assert_eq!(stats.count, (new.len() + 5) as u64, "escritura {at}: Ok pero sin aplicar");
        }
    }
    assert!(saw_old && saw_new, "el barrido tiene que cubrir los dos desenlaces");
}

#[test]
fn the_probe_detects_a_different_model() {
    let dim = 256;
    let mut g = Gen(11);
    let c = Collection::create(mem(), CollectionOpts::new("m", dim as u32, Metric::Cosine)).unwrap();
    let canonical = g.embedding(dim);
    assert_eq!(c.probe_similarity(&canonical).unwrap(), None);
    c.set_probe(&canonical).unwrap();
    let same = c.probe_similarity(&canonical).unwrap().unwrap();
    assert!(same > 0.999, "mismo vector: {same}");
    let other = c.probe_similarity(&g.embedding(dim)).unwrap().unwrap();
    assert!(other < same - 0.05, "otro vector: {other}");
}
