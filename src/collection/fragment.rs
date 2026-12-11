//! Lo que se guarda de cada fragmento además de su código y su int8: la
//! fuente, el número de fragmento, el span y el texto.
//!
//! Hay dos formatos, según el esquema ([`SCHEMA`](super::SCHEMA)):
//!
//! - **Completo** (esquemas 2 a 5): PAYLOAD lleva
//!   `[source u32][chunk u32][span 2 × u64][texto]` por id, y SOURCE_IDS,
//!   `(source, chunk) → id`. Son unos 48 B por fragmento sin texto.
//! - **Compacto** (esquema 6): los fragmentos de una fuente reciben ids
//!   seguidos, así que la fuente de un id sale de un registro por fuente en
//!   SOURCE_RANGE, y el número de fragmento es la distancia al primer id del
//!   rango. PAYLOAD guarda solo el span en varints y el texto, y no existe
//!   si los dos están vacíos.
//!
//! Borrar un fragmento suelto no toca el rango de su fuente: el id deja de
//! estar en LISTS, y los demás conservan su número de fragmento.

use std::vec::Vec;

use super::records::*;
use super::region::Snap;
use super::Collection;
use crate::{Error, Result};

impl Collection {
    /// Fuente, número de fragmento, span y texto de `id`, que debe estar
    /// vivo.
    pub(crate) fn payload<S: Snap>(&self, s: &S, id: u64) -> Result<Payload> {
        let p = s.get(NS_PAYLOAD, &id_key(id))?;
        if !self.compact {
            return decode_payload(&p.ok_or(Error::CorruptRecord { ns: NS_PAYLOAD })?);
        }
        let (span, text) = decode_text(p.as_deref())?;
        let (source, chunk) = source_of(s, id)?;
        Ok(Payload { source, chunk, span, text })
    }

    /// Ids vivos de la fuente `sid`, en orden. `uri` es el valor de su
    /// SOURCE_URI.
    pub(crate) fn source_ids<S: Snap>(&self, s: &S, sid: u32, uri: &[u8]) -> Result<Vec<u64>> {
        let mut ids = Vec::new();
        if !self.compact {
            let mut cur = s.scan(NS_SOURCE_IDS, &source_chunk_key(sid, 0), &after(&source_chunk_key(sid, u32::MAX)))?;
            while let Some((_, v)) = cur.next()? {
                ids.push(decode_u64(&v, NS_SOURCE_IDS)?);
            }
            return Ok(ids);
        }
        let Some((first, last)) = range_of(s, sid, uri)? else { return Ok(ids) };
        let mut cur = s.scan(NS_LISTS, &id_key(first), &after(&id_key(last)))?;
        while let Some((k, _)) = cur.next()? {
            ids.push(parse_id_key(&k, NS_LISTS)?);
        }
        Ok(ids)
    }
}

/// Primer y último id del rango de la fuente `sid` (esquema 6), o `None` si
/// la fuente se insertó sin fragmentos. `uri` es el valor de su SOURCE_URI.
pub(crate) fn range_of<S: Snap>(s: &S, sid: u32, uri: &[u8]) -> Result<Option<(u64, u64)>> {
    let corrupt = || Error::CorruptRecord { ns: NS_SOURCE_RANGE };
    let (owner, last) = decode_uri(uri)?;
    if owner != sid {
        return Err(Error::CorruptRecord { ns: NS_SOURCE_URI });
    }
    let Some(last) = last else { return Ok(None) };
    let (owner, first) = decode_range(&s.get(NS_SOURCE_RANGE, &id_key(last))?.ok_or_else(corrupt)?)?;
    if owner != sid || first > last {
        return Err(corrupt());
    }
    Ok(Some((first, last)))
}

/// Fuente y número de fragmento de `id` (esquema 6): los del primer rango
/// cuyo último id no es menor que `id`. Los rangos no se solapan, así que es
/// el único que puede contenerlo.
fn source_of<S: Snap>(s: &S, id: u64) -> Result<(u32, u32)> {
    let corrupt = || Error::CorruptRecord { ns: NS_SOURCE_RANGE };
    let (_, v) = s.scan(NS_SOURCE_RANGE, &id_key(id), &upper(8))?.next()?.ok_or_else(corrupt)?;
    let (sid, first) = decode_range(&v)?;
    let chunk = id.checked_sub(first).and_then(|c| u32::try_from(c).ok()).ok_or_else(corrupt)?;
    Ok((sid, chunk))
}

/// La clave inmediatamente posterior a `k` en el orden del árbol, `k ++ 0`:
/// convierte una cota inclusiva en la exclusiva que piden `scan` y
/// `delete_range`.
pub(crate) fn after(k: &[u8]) -> Vec<u8> {
    let mut v = k.to_vec();
    v.push(0);
    v
}
