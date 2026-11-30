//! Escrituras: insertar una fuente, sustituirla, borrarla y borrar un
//! fragmento suelto. Cada método público es una transacción (invariante 4).
//!
//! Todo el trabajo que puede fallar por la entrada —dimensión, `NaN`,
//! vector nulo con coseno— se hace **antes** de abrir la transacción: un
//! error del llamante no llega a tomar el candado de escritor.

use std::vec::Vec;

use super::records::*;
use super::{meta_u32, meta_u64, Chunk, Collection, SourceRef, M_COUNT, M_NEXT_ID, M_NEXT_SOURCE, M_SOURCES};
use crate::quant::{self, rabitq};
use crate::tx::WriteTxn;
use crate::{Error, Result};

/// Lista de los vectores mientras el índice es plano.
pub(crate) const FLAT_LIST: u16 = 0;

/// Un fragmento ya validado y codificado, listo para escribir.
struct Encoded<'a> {
    code: Vec<u8>,
    int8: Option<Vec<u8>>,
    text: &'a str,
    span: (u64, u64),
}

impl Collection {
    /// Añade una fuente nueva con sus fragmentos. Falla con `SourceExists`
    /// si la URI ya está; para reindexarla, [`replace_source`](Self::replace_source).
    /// Devuelve los ids asignados, en el orden de `chunks`.
    pub fn insert(&self, source: &SourceRef<'_>, chunks: &[Chunk<'_>]) -> Result<Vec<u64>> {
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
        let encoded = self.encode_all(chunks)?;
        let mut tx = self.db.begin_write()?;
        self.delete_source_in(&mut tx, source.uri)?;
        let ids = self.insert_in(&mut tx, source, &encoded)?;
        tx.commit()?;
        Ok(ids)
    }

    /// Borra una fuente y todos sus fragmentos. `false` si no existía.
    pub fn delete_source(&self, uri: &str) -> Result<bool> {
        let mut tx = self.db.begin_write()?;
        let found = self.delete_source_in(&mut tx, uri)?;
        tx.commit()?;
        Ok(found)
    }

    /// Borra un fragmento suelto. La fuente se conserva aunque se quede sin
    /// fragmentos. `false` si el id no existía.
    pub fn delete(&self, id: u64) -> Result<bool> {
        let mut tx = self.db.begin_write()?;
        let found = self.delete_id_in(&mut tx, id, true)?;
        if found {
            tx.commit()?;
        }
        Ok(found)
    }

    fn encode_all<'a>(&self, chunks: &[Chunk<'a>]) -> Result<Vec<Encoded<'a>>> {
        chunks
            .iter()
            .map(|c| {
                let v = self.prepare(c.embedding)?;
                // Índice plano: centroide cero, el residuo es el vector.
                let rnorm = quant::fmath::sqrt_f64(quant::norm_sq_f64(&v));
                let code = rabitq::encode_rotated(&v, rnorm);
                let int8 = if self.info.rerank { Some(quant::int8::encode(&v, v.len())?) } else { None };
                Ok(Encoded { code, int8, text: c.text, span: c.span })
            })
            .collect()
    }

    fn insert_in(&self, tx: &mut WriteTxn<'_>, source: &SourceRef<'_>, chunks: &[Encoded<'_>]) -> Result<Vec<u64>> {
        let sid = meta_u32(tx.get(NS_META, M_NEXT_SOURCE)?)?;
        let mut next_id = meta_u64(tx.get(NS_META, M_NEXT_ID)?)?;
        let count = meta_u64(tx.get(NS_META, M_COUNT)?)?;
        let sources = meta_u64(tx.get(NS_META, M_SOURCES)?)?;

        tx.put(NS_SOURCES, &source_key(sid), &encode_source(&source.content_hash, source.indexed_at, source.uri))?;
        tx.put(NS_SOURCE_URI, source.uri.as_bytes(), &sid.to_le_bytes())?;

        let mut ids = Vec::with_capacity(chunks.len());
        for (i, c) in chunks.iter().enumerate() {
            let chunk = u32::try_from(i).map_err(|_| Error::Full)?;
            let id = next_id;
            next_id += 1;
            tx.put(NS_CODES, &code_key(FLAT_LIST, id), &c.code)?;
            tx.put(NS_VECS, &id_key(id), &encode_vec(FLAT_LIST, c.int8.as_deref()))?;
            tx.put(NS_PAYLOAD, &id_key(id), &encode_payload(sid, chunk, c.span, c.text))?;
            tx.put(NS_SOURCE_IDS, &source_chunk_key(sid, chunk), &id.to_le_bytes())?;
            ids.push(id);
        }

        let next_sid = sid.checked_add(1).ok_or(Error::Full)?;
        tx.put(NS_META, M_NEXT_SOURCE, &next_sid.to_le_bytes())?;
        tx.put(NS_META, M_NEXT_ID, &next_id.to_le_bytes())?;
        tx.put(NS_META, M_COUNT, &(count + ids.len() as u64).to_le_bytes())?;
        tx.put(NS_META, M_SOURCES, &(sources + 1).to_le_bytes())?;
        Ok(ids)
    }

    fn delete_source_in(&self, tx: &mut WriteTxn<'_>, uri: &str) -> Result<bool> {
        let Some(sid) = tx.get(NS_SOURCE_URI, uri.as_bytes())? else {
            return Ok(false);
        };
        let sid = decode_u32(&sid, NS_SOURCE_URI)?;
        let from = source_chunk_key(sid, 0);
        let to = source_chunk_key(sid, u32::MAX);
        let mut ids = Vec::new();
        {
            let mut cur = tx.scan(NS_SOURCE_IDS, &from, &upper_of(&to))?;
            while let Some((_, v)) = cur.next()? {
                ids.push(decode_u64(&v, NS_SOURCE_IDS)?);
            }
        }
        for &id in &ids {
            // SOURCE_IDS se borra entero con un rango justo después.
            self.delete_id_in(tx, id, false)?;
        }
        tx.delete_range(NS_SOURCE_IDS, &from, &upper_of(&to))?;
        tx.delete(NS_SOURCES, &source_key(sid))?;
        tx.delete(NS_SOURCE_URI, uri.as_bytes())?;
        let sources = meta_u64(tx.get(NS_META, M_SOURCES)?)?;
        tx.put(NS_META, M_SOURCES, &sources.saturating_sub(1).to_le_bytes())?;
        Ok(true)
    }

    /// Borra CODES, VECS y PAYLOAD de `id` y descuenta `count`. Con
    /// `unlink`, también su entrada de SOURCE_IDS.
    fn delete_id_in(&self, tx: &mut WriteTxn<'_>, id: u64, unlink: bool) -> Result<bool> {
        let Some(vec) = tx.get(NS_VECS, &id_key(id))? else {
            return Ok(false);
        };
        let (list, _) = decode_vec(&vec, self.int8_len())?;
        let payload = tx.get(NS_PAYLOAD, &id_key(id))?.ok_or(Error::CorruptRecord { ns: NS_PAYLOAD })?;
        let p = decode_payload(&payload)?;
        tx.delete(NS_CODES, &code_key(list, id))?;
        tx.delete(NS_VECS, &id_key(id))?;
        tx.delete(NS_PAYLOAD, &id_key(id))?;
        if unlink {
            tx.delete(NS_SOURCE_IDS, &source_chunk_key(p.source, p.chunk))?;
        }
        let count = meta_u64(tx.get(NS_META, M_COUNT)?)?;
        tx.put(NS_META, M_COUNT, &count.saturating_sub(1).to_le_bytes())?;
        Ok(true)
    }
}

/// La clave inmediatamente posterior a `k` en el orden del árbol: `k ++ 0`.
/// Convierte una cota inclusiva en la exclusiva que piden `scan` y
/// `delete_range`.
fn upper_of(k: &[u8]) -> Vec<u8> {
    let mut v = k.to_vec();
    v.push(0);
    v
}
