//! Fabrica bases de los esquemas 2 a 5 a partir de una del 6, para probar
//! que se siguen leyendo y escribiendo. Toda base nueva es del 6, así que la
//! única forma de tener una anterior es reescribir sus registros a mano al
//! formato completo (`src/collection/fragment.rs`):
//!
//! - cada rango de SOURCE_RANGE (`0x0E`) se convierte en un PAYLOAD
//!   `[source u32][chunk u32][span 2 × u64][texto]` y una entrada de
//!   SOURCE_IDS (`0x08`) por id vivo, y se borra;
//! - SOURCE_URI (`0x07`) se queda en `[source u32]`;
//! - `schema` en META pasa a `schema`.
//!
//! Lo demás (región o VECS, marca de bits, índice léxico) lo deja igual: el
//! llamante elige un esquema que case con las opciones de la base.

use std::sync::Arc;

use kioku::storage::MemStorage;
use kioku::Collection;

const META: u8 = 0x01;
const PAYLOAD: u8 = 0x05;
const SOURCE_URI: u8 = 0x07;
const SOURCE_IDS: u8 = 0x08;
const LISTS: u8 = 0x09;
const SOURCE_RANGE: u8 = 0x0E;

fn varint(b: &[u8]) -> (u64, usize) {
    let (mut v, mut shift) = (0u64, 0);
    for (i, &x) in b.iter().enumerate() {
        v |= u64::from(x & 0x7f) << shift;
        if x & 0x80 == 0 {
            return (v, i + 1);
        }
        shift += 7;
    }
    panic!("varint truncado");
}

fn all(c: &Collection, ns: u8, len: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
    let r = c.db().begin_read();
    let mut cur = r.scan(ns, &[], &vec![0xff; len + 1]).unwrap();
    let mut out = Vec::new();
    while let Some(e) = cur.next().unwrap() {
        out.push(e);
    }
    out
}

/// Reescribe la base de `s`, que debe ser del esquema 6, al formato
/// completo con `schema` en META, y la devuelve abierta de nuevo.
pub fn reopen_as(s: &Arc<MemStorage>, schema: u32) -> Collection {
    {
        let c = Collection::open(Box::new(s.clone())).unwrap();
        assert_eq!(c.db().begin_read().get(META, b"schema").unwrap().unwrap(), 6u32.to_le_bytes());
        let ranges = all(&c, SOURCE_RANGE, 8);
        let uris = all(&c, SOURCE_URI, 4096);
        let mut tx = c.db().begin_write().unwrap();
        for (k, v) in ranges {
            let last = u64::from_be_bytes(k.try_into().unwrap());
            let sid = u32::from_le_bytes(v[..4].try_into().unwrap());
            let first = u64::from_le_bytes(v[4..].try_into().unwrap());
            for id in first..=last {
                if tx.get(LISTS, &id.to_be_bytes()).unwrap().is_none() {
                    continue;
                }
                let chunk = u32::try_from(id - first).unwrap();
                let ((start, end), text) = match tx.get(PAYLOAD, &id.to_be_bytes()).unwrap() {
                    None => ((0, 0), Vec::new()),
                    Some(p) => {
                        let (start, a) = varint(&p);
                        let (end, b) = varint(&p[a..]);
                        ((start, end), p[a + b..].to_vec())
                    }
                };
                let mut full = Vec::new();
                for part in [&sid.to_le_bytes()[..], &chunk.to_le_bytes(), &start.to_le_bytes(), &end.to_le_bytes(), &text] {
                    full.extend_from_slice(part);
                }
                tx.put(PAYLOAD, &id.to_be_bytes(), &full).unwrap();
                let mut key = sid.to_be_bytes().to_vec();
                key.extend_from_slice(&chunk.to_be_bytes());
                tx.put(SOURCE_IDS, &key, &id.to_le_bytes()).unwrap();
            }
            tx.delete(SOURCE_RANGE, &last.to_be_bytes()).unwrap();
        }
        for (k, v) in uris {
            tx.put(SOURCE_URI, &k, &v[..4]).unwrap();
        }
        tx.put(META, b"schema", &schema.to_le_bytes()).unwrap();
        tx.commit().unwrap();
    }
    Collection::open(Box::new(s.clone())).unwrap()
}
