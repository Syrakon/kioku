//! Registros compactos del esquema 6 (`src/collection/fragment.rs`) vistos
//! desde fuera: cada acierto sigue trayendo fuente, fragmento, span y texto;
//! un fragmento sin texto ni span no tiene PAYLOAD; borrar uno suelto no
//! renumera los demás; y las bases de los esquemas 2 a 5 se siguen leyendo y
//! escribiendo en su formato.
#![cfg(feature = "std")]

mod legacy;

use std::sync::Arc;

use kioku::storage::MemStorage;
use kioku::{Chunk, Collection, CollectionOpts, Hit, IndexKind, Metric, SearchOpts, SourceRef, TrainOpts};

const D: usize = 16;
const PAYLOAD: u8 = 0x05;
const SOURCE_IDS: u8 = 0x08;
const SOURCE_RANGE: u8 = 0x0E;

fn rows(n: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            (0..D)
                .map(|_| {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    ((x >> 40) as f32 / (1u64 << 24) as f32) - 0.5
                })
                .collect()
        })
        .collect()
}

/// Lo que se inserta de cada fragmento: texto y span.
type Frag = (&'static str, (u64, u64));

fn insert(c: &Collection, uri: &str, vs: &[Vec<f32>], frags: &[Frag]) -> Vec<u64> {
    let chunks: Vec<Chunk<'_>> = vs.iter().zip(frags).map(|(v, &(text, span))| Chunk { embedding: v, text, span }).collect();
    c.insert(&SourceRef { uri, content_hash: [7; 32], indexed_at: 42 }, &chunks).unwrap()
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

/// El acierto de `id` buscando con `v`, entre todos los vectores.
fn hit(c: &Collection, v: &[f32], id: u64) -> Hit {
    let opts = SearchOpts { k: 64, min_score: Some(f32::NEG_INFINITY), nprobe: Some(64), ef: None };
    c.search(v, &opts).unwrap().into_iter().find(|h| h.id == id).unwrap()
}

fn assert_hit(c: &Collection, v: &[f32], id: u64, uri: &str, chunk: u32, (text, span): Frag) {
    let h = hit(c, v, id);
    assert_eq!((h.uri.as_str(), h.chunk, h.text.as_str(), h.span), (uri, chunk, text, span), "id {id}");
    assert_eq!((h.content_hash, h.indexed_at), ([7; 32], 42));
}

const A: [Frag; 3] = [("alpha one", (0, 9)), ("", (0, 0)), ("gamma", (5, 300))];
const B: [Frag; 2] = [("", (1 << 40, 1 << 41)), ("beta", (0, 0))];

/// Inserta `a` (3 fragmentos), `e` (ninguno) y `b` (2), y comprueba los
/// aciertos. Devuelve los vectores y los ids de `a` y `b`.
fn fill(c: &Collection) -> (Vec<Vec<f32>>, Vec<u64>, Vec<u64>) {
    let vs = rows(5, 3);
    let a = insert(c, "a", &vs[..3], &A);
    insert(c, "e", &[], &[]);
    let b = insert(c, "b", &vs[3..], &B);
    for (i, f) in A.iter().enumerate() {
        assert_hit(c, &vs[i], a[i], "a", i as u32, *f);
    }
    for (i, f) in B.iter().enumerate() {
        assert_hit(c, &vs[3 + i], b[i], "b", i as u32, *f);
    }
    assert!(c.check().unwrap());
    (vs, a, b)
}

/// Borra el fragmento 0 de `a`, sustituye `b`, borra `a` y `e`, y comprueba
/// los aciertos y los invariantes después de cada paso.
fn churn(c: &Collection, vs: &[Vec<f32>], a: &[u64]) {
    assert!(c.delete(a[0]).unwrap());
    assert!(c.check().unwrap());
    // Los demás conservan su número de fragmento.
    assert_hit(c, &vs[2], a[2], "a", 2, A[2]);

    let fresh = rows(3, 9);
    let b = c
        .replace_source(&SourceRef { uri: "b", content_hash: [7; 32], indexed_at: 42 }, &[Chunk { embedding: &fresh[0], text: "beta 2", span: (2, 3) }])
        .unwrap();
    assert_hit(c, &fresh[0], b[0], "b", 0, ("beta 2", (2, 3)));
    assert!(c.check().unwrap());

    assert!(c.delete_source("a").unwrap());
    assert!(c.delete_source("e").unwrap());
    assert!(!c.delete_source("a").unwrap());
    assert!(c.check().unwrap());
    assert_eq!(c.stats().unwrap().count, 1);
}

#[test]
fn compact_records_keep_every_hit_field() {
    let c = Collection::create(Box::new(MemStorage::new()), CollectionOpts { lexical: true, ..CollectionOpts::new("m", D as u32, Metric::Cosine) }).unwrap();
    let (vs, a, _) = fill(&c);
    // Un rango por fuente con fragmentos; sin SOURCE_IDS; sin PAYLOAD para
    // el fragmento sin texto ni span.
    assert_eq!((keys(&c, SOURCE_RANGE), keys(&c, SOURCE_IDS), keys(&c, PAYLOAD)), (2, 0, 4));
    assert_eq!(c.search_text("gamma", 5).unwrap()[0].chunk, 2);
    churn(&c, &vs, &a);
    assert_eq!((keys(&c, SOURCE_RANGE), keys(&c, SOURCE_IDS), keys(&c, PAYLOAD)), (1, 0, 1));
}

/// Cada esquema anterior con las opciones que lo definen: se lee, se busca,
/// se escribe y se entrena en su formato, sin SOURCE_RANGE.
#[test]
fn older_schemas_keep_working() {
    for (schema, rerank, code_bits, lexical) in [(2u32, false, 1, false), (3, false, 1, true), (4, true, 1, false), (4, true, 1, true), (5, true, 2, true), (5, false, 3, false)] {
        let s = Arc::new(MemStorage::new());
        let opts = CollectionOpts { rerank, code_bits, lexical, ..CollectionOpts::new("m", D as u32, Metric::Cosine) };
        drop(Collection::create(Box::new(s.clone()), opts).unwrap());
        let c = legacy::reopen_as(&s, schema);
        let (vs, a, _) = fill(&c);
        assert_eq!((keys(&c, SOURCE_RANGE), keys(&c, SOURCE_IDS), keys(&c, PAYLOAD)), (0, 5, 5), "esquema {schema}");
        if lexical {
            assert_eq!(c.search_text("gamma", 5).unwrap()[0].chunk, 2);
        }
        churn(&c, &vs, &a);
        if rerank {
            c.train(&TrainOpts { index: IndexKind::Ivf, nlist: Some(1), ..TrainOpts::default() }).unwrap();
            assert!(c.check().unwrap());
        }
        let c = Collection::open(Box::new(s.clone())).unwrap();
        assert_eq!(c.db().begin_read().get(0x01, b"schema").unwrap().unwrap(), schema.to_le_bytes());
        assert_eq!((keys(&c, SOURCE_RANGE), keys(&c, SOURCE_IDS)), (0, 1), "esquema {schema}");
        assert!(c.check().unwrap());
    }
}

/// La base de una fuente con un rango cuyo SOURCE_URI no lo cita, o con un
/// id vivo fuera de todo rango, no pasa `check`.
#[test]
fn check_sees_a_broken_range() {
    let s = Arc::new(MemStorage::new());
    let c = Collection::create(Box::new(s.clone()), CollectionOpts::new("m", D as u32, Metric::Cosine)).unwrap();
    let vs = rows(3, 5);
    insert(&c, "a", &vs, &A);
    assert!(c.check().unwrap());
    let r = c.db().begin_read();
    let (k, v) = r.scan(SOURCE_RANGE, &[], &[0xff; 9]).unwrap().next().unwrap().unwrap();
    drop(r);

    // El rango empieza un id más tarde: el id 0 queda fuera.
    let mut tx = c.db().begin_write().unwrap();
    let mut late = v.clone();
    late[4..].copy_from_slice(&1u64.to_le_bytes());
    tx.put(SOURCE_RANGE, &k, &late).unwrap();
    tx.commit().unwrap();
    assert!(!c.check().unwrap());

    // El rango se mueve a otra clave: SOURCE_URI ya no lo cita.
    let mut tx = c.db().begin_write().unwrap();
    tx.delete(SOURCE_RANGE, &k).unwrap();
    tx.put(SOURCE_RANGE, &99u64.to_be_bytes(), &v).unwrap();
    tx.commit().unwrap();
    assert!(!c.check().unwrap());
}
