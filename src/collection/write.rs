//! Escrituras: insertar una fuente, sustituirla, borrarla y borrar un
//! fragmento suelto. Cada método público es una transacción (invariante 4).
//!
//! Todo el trabajo que puede fallar por la entrada —dimensión, `NaN`,
//! vector nulo con coseno— se hace **antes** de abrir la transacción: un
//! error del llamante no llega a tomar el candado de escritor.

use std::vec::Vec;

use super::records::*;
use super::fragment::after;
use super::ivf::Centroids;
use super::lexical::{self, Analyzed, Delta};
use super::{meta_u32, meta_u64, Chunk, Collection, SourceRef, M_COUNT, M_NEXT_ID, M_NEXT_SOURCE, M_NLIST, M_SOURCES};
use crate::quant::{self, exrabitq};
use crate::tx::WriteTxn;
use crate::{Error, Result};

/// Un fragmento ya validado, rotado y con su int8, listo para escribir. El
/// código RaBitQ se calcula dentro de la transacción: depende de los
/// centroides vigentes, y leerlos fuera dejaría que un `train` concurrente
/// los cambiara entre medias (invariante 5).
struct Encoded<'a> {
    rotated: Vec<f32>,
    int8: Option<Vec<u8>>,
    text: &'a str,
    span: (u64, u64),
    /// Términos del texto, solo con índice léxico.
    terms: Option<Analyzed>,
}

impl Collection {
    /// Añade una fuente nueva con sus fragmentos. Falla con `SourceExists`
    /// si la URI ya está; para reindexarla, [`replace_source`](Self::replace_source).
    /// Devuelve los ids asignados, en el orden de `chunks`.
    pub fn insert(&self, source: &SourceRef<'_>, chunks: &[Chunk<'_>]) -> Result<Vec<u64>> {
        let _in_use = self.enter_budget(super::budget::tick());
        let encoded = self.encode_all(chunks)?;
        let mut tx = self.db.begin_write()?;
        if tx.get(NS_SOURCE_URI, source.uri.as_bytes())?.is_some() {
            return Err(Error::SourceExists);
        }
        let ids = self.insert_in(&mut tx, source, &encoded)?;
        tx.commit()?;
        Ok(ids)
    }

    /// Borra la fuente si existe y la vuelve a insertar con `chunks`, en una
    /// sola transacción: una búsqueda concurrente ve la versión vieja entera
    /// o la nueva entera.
    pub fn replace_source(&self, source: &SourceRef<'_>, chunks: &[Chunk<'_>]) -> Result<Vec<u64>> {
        let _in_use = self.enter_budget(super::budget::tick());
        let encoded = self.encode_all(chunks)?;
        let mut tx = self.db.begin_write()?;
        self.delete_source_in(&mut tx, source.uri)?;
        let ids = self.insert_in(&mut tx, source, &encoded)?;
        tx.commit()?;
        Ok(ids)
    }

    /// Borra una fuente y todos sus fragmentos. `false` si no existía.
    pub fn delete_source(&self, uri: &str) -> Result<bool> {
        let _in_use = self.enter_budget(super::budget::tick());
        let mut tx = self.db.begin_write()?;
        let found = self.delete_source_in(&mut tx, uri)?;
        tx.commit()?;
        Ok(found)
    }

    /// Borra un fragmento suelto. La fuente se conserva aunque se quede sin
    /// fragmentos. `false` si el id no existía.
    pub fn delete(&self, id: u64) -> Result<bool> {
        let _in_use = self.enter_budget(super::budget::tick());
        let mut tx = self.db.begin_write()?;
        let mut lex = Delta::default();
        let found = self.delete_id_in(&mut tx, id, true, &mut lex)?;
        if found {
            lex.apply(&mut tx)?;
            self.store.kill(&mut tx, &[id])?;
            tx.commit()?;
        }
        Ok(found)
    }

    fn encode_all<'a>(&self, chunks: &[Chunk<'a>]) -> Result<Vec<Encoded<'a>>> {
        chunks
            .iter()
            .map(|c| {
                let v = self.prepare(c.embedding)?;
                let int8 = if self.info.rerank { Some(quant::int8::encode_keeping_norm(&v, v.len())?) } else { None };
                let terms = self.info.lexical.then(|| lexical::analyze(c.text));
                Ok(Encoded { rotated: v, int8, text: c.text, span: c.span, terms })
            })
            .collect()
    }

    fn insert_in(&self, tx: &mut WriteTxn<'_>, source: &SourceRef<'_>, chunks: &[Encoded<'_>]) -> Result<Vec<u64>> {
        let sid = meta_u32(tx.get(NS_META, M_NEXT_SOURCE)?)?;
        let mut next_id = meta_u64(tx.get(NS_META, M_NEXT_ID)?)?;
        let count = meta_u64(tx.get(NS_META, M_COUNT)?)?;
        let sources = meta_u64(tx.get(NS_META, M_SOURCES)?)?;
        let nlist = meta_u32(tx.get(NS_META, M_NLIST)?)?;
        let bits = super::meta_code_bits(tx.get(NS_META, super::M_CODE_BITS)?)?;
        let n = self.padded();
        let centroids = if nlist == 0 {
            None
        } else {
            Some(Centroids::from_cursor(tx.scan(NS_CENTROIDS, &[], &upper(2))?, n, nlist)?)
        };

        let first_id = next_id;
        // Esquema 6: los ids de la fuente son `first_id..=last`, y su rango
        // va en SOURCE_RANGE bajo `last` (`fragment.rs`).
        let last = match chunks.len() {
            0 => None,
            n if self.compact => Some(first_id.checked_add(n as u64 - 1).ok_or(Error::Full)?),
            _ => None,
        };
        tx.put(NS_SOURCES, &source_key(sid), &encode_source(&source.content_hash, source.indexed_at, source.uri))?;
        tx.put(NS_SOURCE_URI, source.uri.as_bytes(), &encode_uri(sid, last))?;
        if let Some(last) = last {
            tx.put(NS_SOURCE_RANGE, &id_key(last), &encode_range(sid, first_id))?;
        }

        let mut ids = Vec::with_capacity(chunks.len());
        let mut lex = Delta::default();
        for (i, c) in chunks.iter().enumerate() {
            let chunk = u32::try_from(i).map_err(|_| Error::Full)?;
            let id = next_id;
            next_id += 1;
            // Plano: lista 0 y centroide cero, el residuo es el vector.
            let (list, code) = match &centroids {
                None => (0u16, encode_residual(&c.rotated, bits)),
                Some(cs) => {
                    let l = cs.nearest(&c.rotated);
                    let r: Vec<f32> = c.rotated.iter().zip(cs.get(usize::from(l))).map(|(x, y)| x - y).collect();
                    (l, encode_residual(&r, bits))
                }
            };
            // Cada id nuevo es el mayor de SU lista, no del espacio entero:
            // `put_within` acota el anexado a `[lista, lista + 1)` y las
            // hojas de cada lista se llenan en vez de partirse por la mitad.
            let next_list = (u32::from(list) + 1).to_be_bytes();
            tx.put_within(NS_CODES, &code_key(list, id), &code, &next_list[2..])?;
            tx.put(NS_LISTS, &id_key(id), &encode_list(list))?;
            if !self.compact {
                tx.put(NS_PAYLOAD, &id_key(id), &encode_payload(sid, chunk, c.span, c.text))?;
                tx.put(NS_SOURCE_IDS, &source_chunk_key(sid, chunk), &id.to_le_bytes())?;
            } else if let Some(v) = encode_text(c.span, c.text) {
                tx.put(NS_PAYLOAD, &id_key(id), &v)?;
            }
            if let Some(a) = &c.terms {
                lex.add(id, a);
            }
            ids.push(id);
        }
        lex.apply(tx)?;
        // Los int8 de los ids nuevos, seguidos: en la región, cada página se
        // escribe una vez.
        let int8: Vec<&[u8]> = chunks.iter().filter_map(|c| c.int8.as_deref()).collect();
        self.store.append(tx, first_id, &int8)?;

        let next_sid = sid.checked_add(1).ok_or(Error::Full)?;
        tx.put(NS_META, M_NEXT_SOURCE, &next_sid.to_le_bytes())?;
        tx.put(NS_META, M_NEXT_ID, &next_id.to_le_bytes())?;
        tx.put(NS_META, M_COUNT, &(count + ids.len() as u64).to_le_bytes())?;
        tx.put(NS_META, M_SOURCES, &(sources + 1).to_le_bytes())?;
        Ok(ids)
    }

    fn delete_source_in(&self, tx: &mut WriteTxn<'_>, uri: &str) -> Result<bool> {
        let Some(v) = tx.get(NS_SOURCE_URI, uri.as_bytes())? else {
            return Ok(false);
        };
        let (sid, last) = decode_uri(&v)?;
        let mut ids = self.source_ids(tx, sid, &v)?;
        let mut lex = Delta::default();
        for &id in &ids {
            // SOURCE_IDS o SOURCE_RANGE se borran justo después.
            self.delete_id_in(tx, id, false, &mut lex)?;
        }
        lex.apply(tx)?;
        ids.sort_unstable();
        self.store.kill(tx, &ids)?;
        if let Some(last) = last {
            tx.delete(NS_SOURCE_RANGE, &id_key(last))?;
        }
        if !self.compact {
            tx.delete_range(NS_SOURCE_IDS, &source_chunk_key(sid, 0), &after(&source_chunk_key(sid, u32::MAX)))?;
        }
        tx.delete(NS_SOURCES, &source_key(sid))?;
        tx.delete(NS_SOURCE_URI, uri.as_bytes())?;
        let sources = meta_u64(tx.get(NS_META, M_SOURCES)?)?;
        tx.put(NS_META, M_SOURCES, &sources.saturating_sub(1).to_le_bytes())?;
        Ok(true)
    }

    /// Borra LISTS, CODES y PAYLOAD de `id` y descuenta `count`. Con
    /// `unlink`, también su entrada de SOURCE_IDS si la base la tiene (el
    /// rango de SOURCE_RANGE no cambia al borrar un fragmento suelto). Con índice léxico, anota
    /// en `lex` sus términos, que quien llama aplica. El int8 lo borra quien
    /// llama, después y de una vez para todos los ids (`Store::kill`): en la
    /// región, saber si una página se queda sin vivos pide LISTS ya al día.
    fn delete_id_in(&self, tx: &mut WriteTxn<'_>, id: u64, unlink: bool, lex: &mut Delta) -> Result<bool> {
        let Some(list) = tx.get(NS_LISTS, &id_key(id))? else {
            return Ok(false);
        };
        let list = decode_list(&list)?;
        let p = self.payload(tx, id)?;
        tx.delete(NS_LISTS, &id_key(id))?;
        tx.delete(NS_CODES, &code_key(list, id))?;
        tx.delete(NS_PAYLOAD, &id_key(id))?;
        if unlink && !self.compact {
            tx.delete(NS_SOURCE_IDS, &source_chunk_key(p.source, p.chunk))?;
        }
        if self.info.lexical {
            lex.remove(id, &p.text);
        }
        let count = meta_u64(tx.get(NS_META, M_COUNT)?)?;
        tx.put(NS_META, M_COUNT, &count.saturating_sub(1).to_le_bytes())?;
        Ok(true)
    }
}

fn encode_residual(r: &[f32], bits: u8) -> Vec<u8> {
    exrabitq::encode_rotated(r, quant::fmath::sqrt_f64(quant::norm_sq_f64(r)), bits)
}
