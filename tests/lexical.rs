//! Búsqueda léxica BM25 (esquema 3) vista desde fuera: qué encuentra, que
//! el índice sigue a cada escritura (`check` tras cada una), que las
//! puntuaciones entre varias bases son las de una sola base con todo, y la
//! compatibilidad con el esquema 2.
#![cfg(feature = "std")]

use std::sync::Arc;

use kioku::storage::MemStorage;
use kioku::{search_text, Chunk, Collection, CollectionOpts, Error, Metric, SourceRef};

const DIM: u32 = 8;

fn opts(lexical: bool) -> CollectionOpts {
    CollectionOpts { lexical, ..CollectionOpts::new("m", DIM, Metric::Cosine) }
}

fn base() -> Collection {
    Collection::create(Box::new(MemStorage::new()), opts(true)).unwrap()
}

fn src(uri: &str) -> SourceRef<'_> {
    SourceRef { uri, content_hash: [0; 32], indexed_at: 0 }
}

/// Un embedding cualquiera, distinto por texto: aquí solo cuenta el texto.
fn emb(i: usize) -> Vec<f32> {
    (0..DIM as usize).map(|j| 1.0 + ((i * 7 + j * 3) % 11) as f32).collect()
}

fn put(c: &Collection, uri: &str, texts: &[&str]) -> Vec<u64> {
    let embs: Vec<Vec<f32>> = (0..texts.len()).map(emb).collect();
    let chunks: Vec<Chunk<'_>> =
        texts.iter().zip(&embs).map(|(t, e)| Chunk { embedding: e, text: t, span: (0, t.len() as u64) }).collect();
    let ids = c.replace_source(&src(uri), &chunks).unwrap();
    assert!(c.check().unwrap(), "check tras escribir {uri}");
    ids
}

fn uris(c: &Collection, q: &str, k: usize) -> Vec<String> {
    c.search_text(q, k).unwrap().into_iter().map(|h| format!("{}#{}", h.uri, h.chunk)).collect()
}

#[test]
fn finds_exact_terms_identifiers_and_stems() {
    let c = base();
    put(&c, "a.md", &["Parsing key value pairs, line by line.", "Errors are reported with line numbers."]);
    put(&c, "lib.rs", &["fn parseKeyValue(input: &str) -> Result<Pair>", "const MAX_RETRIES: u32 = 5;"]);
    put(&c, "b.md", &["Retry policy: five retries with backoff, error code E4021."]);

    // Raíz: «parse» encuentra «Parsing» y la parte `parse` de
    // `parseKeyValue`.
    let got = uris(&c, "parse", 10);
    assert_eq!(got.len(), 2);
    assert!(got.contains(&"a.md#0".into()) && got.contains(&"lib.rs#0".into()));
    // El identificador exacto pesa más que las palabras sueltas.
    assert_eq!(uris(&c, "parseKeyValue", 10)[0], "lib.rs#0");
    assert_eq!(uris(&c, "MAX_RETRIES", 1), ["lib.rs#1"]);
    // Códigos y cifras, que es donde fallan los embeddings.
    assert_eq!(uris(&c, "E4021", 10), ["b.md#0"]);
    // Nada en común (o solo stopwords): vacío.
    assert!(uris(&c, "kubernetes", 10).is_empty());
    assert!(uris(&c, "the and of", 10).is_empty());
    assert!(c.search_text("", 10).unwrap().is_empty());

    let h = &c.search_text("line numbers", 1).unwrap()[0];
    assert_eq!((h.uri.as_str(), h.chunk, h.text.as_str()), ("a.md", 1, "Errors are reported with line numbers."));
    assert!(h.score > 0.0);
}

#[test]
fn bm25_prefers_rare_terms_and_short_fragments() {
    let c = base();
    let filler = "cache ".repeat(40);
    put(&c, "x", &["cache cache eviction", &format!("eviction {filler}"), "cache", "cache layer", "cache again"]);
    // «eviction» es raro y pesa más que «cache», que sale en todos; a igual
    // término, gana el fragmento corto.
    let hits = c.search_text("cache eviction", 5).unwrap();
    assert_eq!((hits[0].chunk, hits[1].chunk), (0, 1));
    assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
}

#[test]
fn deletes_and_replacements_keep_the_index_exact() {
    let c = base();
    // Dos bloques llenos (128 apariciones) de «shared»; «other» abre un
    // tercero con una sola, que al reemplazar se vacía y obliga a buscar el
    // nuevo último bloque.
    let many: Vec<String> = (0..256).map(|i| format!("shared term number{i}")).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let ids = put(&c, "big", &refs);
    put(&c, "other", &["shared again"]);
    assert_eq!(c.search_text("shared", 1000).unwrap().len(), 257);

    // Borrar fragmentos sueltos: el primero, uno del medio y el último de
    // un bloque.
    for id in [ids[0], ids[150], ids[255]] {
        assert!(c.delete(id).unwrap());
        assert!(c.check().unwrap());
    }
    assert_eq!(c.search_text("shared", 1000).unwrap().len(), 254);
    assert!(uris(&c, "number150", 10).is_empty());

    // Reemplazar cambia los términos; borrar la fuente quita los suyos.
    put(&c, "other", &["completely different words"]);
    assert_eq!(c.search_text("shared", 1000).unwrap().len(), 253);
    assert_eq!(uris(&c, "different", 10), ["other#0"]);
    assert!(c.delete_source("big").unwrap());
    assert!(c.check().unwrap());
    assert!(c.search_text("shared", 1000).unwrap().is_empty());

    // Lo vaciado se puede volver a llenar.
    put(&c, "big", &["shared once more"]);
    assert_eq!(uris(&c, "shared", 10), ["big#0"]);
}

#[test]
fn many_bases_score_like_one() {
    let texts = ["alpha beta", "beta gamma delta", "gamma", "alpha alpha epsilon", "delta beta beta", "zeta"];
    let one = base();
    put(&one, "s", &texts);
    let (a, b) = (base(), base());
    put(&a, "s", &texts[..2]);
    put(&b, "s", &texts[2..]);

    for q in ["beta", "alpha gamma", "delta beta zeta"] {
        let whole = one.search_text(q, 10).unwrap();
        let split = search_text(&[&a, &b], q, 10).unwrap();
        assert_eq!(whole.len(), split.len(), "{q}");
        for (w, s) in whole.iter().zip(&split) {
            let chunk = if s.base == 0 { s.chunk } else { s.chunk + 2 };
            assert_eq!((w.chunk, w.score), (chunk, s.score), "{q}");
        }
    }
}

#[test]
fn survives_reopen_and_needs_the_option() {
    let s = Arc::new(MemStorage::new());
    {
        let c = Collection::create(Box::new(s.clone()), opts(true)).unwrap();
        put(&c, "a", &["persistent lexical index"]);
    }
    let c = Collection::open(Box::new(s.clone())).unwrap();
    assert!(c.info().lexical);
    assert_eq!(uris(&c, "lexical", 10), ["a#0"]);

    // Sin la opción no hay índice: error, no un vacío engañoso. Con re-rank
    // la base va al esquema 4 por la región plana; sin re-rank, sigue en el
    // 2, que leen binarios anteriores. Las dos con códigos de 1 bit: con
    // más (lo que se elige por defecto a D = 8), el esquema es el 5.
    let plain = Collection::create(Box::new(MemStorage::new()), CollectionOpts { code_bits: 1, ..opts(false) }).unwrap();
    put(&plain, "a", &["persistent lexical index"]);
    assert_eq!(plain.search_text("lexical", 10).err(), Some(Error::LexicalDisabled { base: 0 }));
    assert_eq!(search_text(&[&c, &plain], "lexical", 10).err(), Some(Error::LexicalDisabled { base: 1 }));
    let schema = plain.db().begin_read().get(0x01, b"schema").unwrap().unwrap();
    assert_eq!(schema, 4u32.to_le_bytes());
    let bare = Collection::create(Box::new(MemStorage::new()), CollectionOpts { rerank: false, code_bits: 1, ..opts(false) }).unwrap();
    let schema = bare.db().begin_read().get(0x01, b"schema").unwrap().unwrap();
    assert_eq!(schema, 2u32.to_le_bytes());
    for rerank in [true, false] {
        let wide = Collection::create(Box::new(MemStorage::new()), CollectionOpts { rerank, code_bits: 2, ..opts(false) }).unwrap();
        let schema = wide.db().begin_read().get(0x01, b"schema").unwrap().unwrap();
        assert_eq!(schema, 5u32.to_le_bytes(), "rerank={rerank}");
    }
}
