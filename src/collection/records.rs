//! Claves y valores de la colección (`diseno-vectorial.md` §9).
//!
//! Las claves van en big-endian para que el orden de bytes sea el numérico;
//! los valores en little-endian, como el resto de campos de los códigos.
//! Cada decodificador comprueba la longitud exacta y devuelve
//! `Error::CorruptRecord { ns }` en vez de leer a medias.

use crate::{Error, Result};

pub(crate) const NS_META: u8 = 0x01;
pub(crate) const NS_CENTROIDS: u8 = 0x02;
pub(crate) const NS_CODES: u8 = 0x03;
pub(crate) const NS_VECS: u8 = 0x04;
pub(crate) const NS_PAYLOAD: u8 = 0x05;
pub(crate) const NS_SOURCES: u8 = 0x06;
pub(crate) const NS_SOURCE_URI: u8 = 0x07;
pub(crate) const NS_SOURCE_IDS: u8 = 0x08;
pub(crate) const NS_LISTS: u8 = 0x09;
/// Índice léxico (esquema 3): término → `[df u32][último id u64]`, LE.
pub(crate) const NS_TERMS: u8 = 0x0A;
/// Índice léxico: `término ++ 0x00 ++ último id del bloque (u64 BE)` → bloque
/// de apariciones (`lexical/block.rs`).
pub(crate) const NS_POSTINGS: u8 = 0x0B;
/// Grafo HNSW (`graph.rs`): el grafo serializado, partido en trozos bajo
/// claves `u32` BE consecutivas desde 0.
pub(crate) const NS_GRAPH: u8 = 0x0C;
/// Región plana de int8 (esquema 4, `region.rs`): página de región (u32 BE)
/// → exactamente `cap` bytes del array de int8.
pub(crate) const NS_REGION: u8 = 0x0D;

/// Rangos de ids por fuente (esquema 6): último id del rango (u64 BE) →
/// `[source u32][primer id u64]`, LE. Sustituye a SOURCE_IDS: los fragmentos
/// de una fuente reciben ids seguidos, así que basta un registro por fuente.
pub(crate) const NS_SOURCE_RANGE: u8 = 0x0E;

/// Cota superior exclusiva para recorrer un espacio entero cuyas claves
/// miden como mucho `len` bytes: `[0xff; len + 1]` es mayor que cualquiera.
pub(crate) fn upper(len: usize) -> alloc::vec::Vec<u8> {
    alloc::vec![0xff; len + 1]
}

/// Las URI son UTF-8, que nunca contiene el byte `0xff`: `[0xff]` queda por
/// encima de todas.
pub(crate) const URI_UPPER: &[u8] = &[0xff];

pub(crate) fn code_key(list: u16, id: u64) -> [u8; 10] {
    let mut k = [0u8; 10];
    k[..2].copy_from_slice(&list.to_be_bytes());
    k[2..].copy_from_slice(&id.to_be_bytes());
    k
}

pub(crate) fn parse_code_key(k: &[u8]) -> Result<(u16, u64)> {
    match k {
        [a, b, rest @ ..] if rest.len() == 8 => {
            let mut id = [0u8; 8];
            id.copy_from_slice(rest);
            Ok((u16::from_be_bytes([*a, *b]), u64::from_be_bytes(id)))
        }
        _ => Err(Error::CorruptRecord { ns: NS_CODES }),
    }
}

pub(crate) fn id_key(id: u64) -> [u8; 8] {
    id.to_be_bytes()
}

pub(crate) fn parse_id_key(k: &[u8], ns: u8) -> Result<u64> {
    let a: [u8; 8] = k.try_into().map_err(|_| Error::CorruptRecord { ns })?;
    Ok(u64::from_be_bytes(a))
}

pub(crate) fn source_key(sid: u32) -> [u8; 4] {
    sid.to_be_bytes()
}

pub(crate) fn source_chunk_key(sid: u32, chunk: u32) -> [u8; 8] {
    let mut k = [0u8; 8];
    k[..4].copy_from_slice(&sid.to_be_bytes());
    k[4..].copy_from_slice(&chunk.to_be_bytes());
    k
}

pub(crate) fn parse_source_chunk_key(k: &[u8]) -> Result<(u32, u32)> {
    let a: [u8; 8] = k.try_into().map_err(|_| Error::CorruptRecord { ns: NS_SOURCE_IDS })?;
    let (s, c) = a.split_at(4);
    Ok((be32(s, NS_SOURCE_IDS)?, be32(c, NS_SOURCE_IDS)?))
}

fn be32(b: &[u8], ns: u8) -> Result<u32> {
    let a: [u8; 4] = b.try_into().map_err(|_| Error::CorruptRecord { ns })?;
    Ok(u32::from_be_bytes(a))
}

fn le32(b: &[u8], ns: u8) -> Result<u32> {
    let a: [u8; 4] = b.try_into().map_err(|_| Error::CorruptRecord { ns })?;
    Ok(u32::from_le_bytes(a))
}

fn le64(b: &[u8], ns: u8) -> Result<u64> {
    let a: [u8; 8] = b.try_into().map_err(|_| Error::CorruptRecord { ns })?;
    Ok(u64::from_le_bytes(a))
}

/// VECS: el int8 rotado, tal cual. Solo existe con re-rank. `int8_len` es
/// la longitud que exige la colección.
pub(crate) fn decode_vec(v: &[u8], int8_len: usize) -> Result<&[u8]> {
    if v.len() != int8_len {
        return Err(Error::CorruptRecord { ns: NS_VECS });
    }
    Ok(v)
}

/// LISTS: `[lista u16 LE]`, la lista IVF de cada id.
pub(crate) fn encode_list(list: u16) -> [u8; 2] {
    list.to_le_bytes()
}

pub(crate) fn decode_list(v: &[u8]) -> Result<u16> {
    let a: [u8; 2] = v.try_into().map_err(|_| Error::CorruptRecord { ns: NS_LISTS })?;
    Ok(u16::from_le_bytes(a))
}

/// PAYLOAD: `[source u32][chunk u32][span 2 × u64][texto UTF-8]`, LE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Payload {
    pub source: u32,
    pub chunk: u32,
    pub span: (u64, u64),
    pub text: alloc::string::String,
}

const PAYLOAD_HEAD: usize = 24;

pub(crate) fn encode_payload(source: u32, chunk: u32, span: (u64, u64), text: &str) -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec::Vec::with_capacity(PAYLOAD_HEAD + text.len());
    v.extend_from_slice(&source.to_le_bytes());
    v.extend_from_slice(&chunk.to_le_bytes());
    v.extend_from_slice(&span.0.to_le_bytes());
    v.extend_from_slice(&span.1.to_le_bytes());
    v.extend_from_slice(text.as_bytes());
    v
}

pub(crate) fn decode_payload(v: &[u8]) -> Result<Payload> {
    const NS: u8 = NS_PAYLOAD;
    if v.len() < PAYLOAD_HEAD {
        return Err(Error::CorruptRecord { ns: NS });
    }
    let text = core::str::from_utf8(&v[PAYLOAD_HEAD..]).map_err(|_| Error::CorruptRecord { ns: NS })?;
    Ok(Payload {
        source: le32(&v[0..4], NS)?,
        chunk: le32(&v[4..8], NS)?,
        span: (le64(&v[8..16], NS)?, le64(&v[16..24], NS)?),
        text: text.into(),
    })
}

/// PAYLOAD del esquema 6: `[inicio varint][fin varint][texto UTF-8]`. La
/// fuente y el fragmento salen de SOURCE_RANGE. `None` si no hay nada que
/// guardar (span `(0, 0)` y texto vacío): el fragmento no tiene registro.
pub(crate) fn encode_text(span: (u64, u64), text: &str) -> Option<alloc::vec::Vec<u8>> {
    if span == (0, 0) && text.is_empty() {
        return None;
    }
    let mut v = alloc::vec![0u8; crate::varint::len(span.0) + crate::varint::len(span.1) + text.len()];
    let a = crate::varint::write(&mut v, span.0);
    let b = crate::varint::write(&mut v[a..], span.1);
    v[a + b..].copy_from_slice(text.as_bytes());
    Some(v)
}

/// Inverso de [`encode_text`]; sin registro, `((0, 0), "")`.
pub(crate) fn decode_text(v: Option<&[u8]>) -> Result<((u64, u64), alloc::string::String)> {
    const NS: u8 = NS_PAYLOAD;
    let Some(v) = v else { return Ok(((0, 0), alloc::string::String::new())) };
    let (start, a) = crate::varint::read(v).ok_or(Error::CorruptRecord { ns: NS })?;
    let (end, b) = crate::varint::read(&v[a..]).ok_or(Error::CorruptRecord { ns: NS })?;
    let text = core::str::from_utf8(&v[a + b..]).map_err(|_| Error::CorruptRecord { ns: NS })?;
    if (start, end) == (0, 0) && text.is_empty() {
        return Err(Error::CorruptRecord { ns: NS });
    }
    Ok(((start, end), text.into()))
}

/// SOURCE_RANGE: `[source u32][primer id u64]`, LE.
pub(crate) fn encode_range(sid: u32, first: u64) -> [u8; 12] {
    let mut v = [0u8; 12];
    v[..4].copy_from_slice(&sid.to_le_bytes());
    v[4..].copy_from_slice(&first.to_le_bytes());
    v
}

pub(crate) fn decode_range(v: &[u8]) -> Result<(u32, u64)> {
    const NS: u8 = NS_SOURCE_RANGE;
    if v.len() != 12 {
        return Err(Error::CorruptRecord { ns: NS });
    }
    Ok((le32(&v[..4], NS)?, le64(&v[4..], NS)?))
}

/// SOURCE_URI: `[source u32]`; en el esquema 6, si la fuente tiene
/// fragmentos, `[source u32][último id u64]`, la clave de su SOURCE_RANGE.
pub(crate) fn encode_uri(sid: u32, last: Option<u64>) -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec::Vec::with_capacity(12);
    v.extend_from_slice(&sid.to_le_bytes());
    if let Some(l) = last {
        v.extend_from_slice(&l.to_le_bytes());
    }
    v
}

pub(crate) fn decode_uri(v: &[u8]) -> Result<(u32, Option<u64>)> {
    const NS: u8 = NS_SOURCE_URI;
    match v.len() {
        4 => Ok((le32(v, NS)?, None)),
        12 => Ok((le32(&v[..4], NS)?, Some(le64(&v[4..], NS)?))),
        _ => Err(Error::CorruptRecord { ns: NS }),
    }
}

/// SOURCES: `[content_hash 32 B][indexed_at u64 LE][uri UTF-8]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceRecord {
    pub content_hash: [u8; 32],
    pub indexed_at: u64,
    pub uri: alloc::string::String,
}

const SOURCE_HEAD: usize = 40;

pub(crate) fn encode_source(hash: &[u8; 32], indexed_at: u64, uri: &str) -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec::Vec::with_capacity(SOURCE_HEAD + uri.len());
    v.extend_from_slice(hash);
    v.extend_from_slice(&indexed_at.to_le_bytes());
    v.extend_from_slice(uri.as_bytes());
    v
}

pub(crate) fn decode_source(v: &[u8]) -> Result<SourceRecord> {
    const NS: u8 = NS_SOURCES;
    if v.len() < SOURCE_HEAD {
        return Err(Error::CorruptRecord { ns: NS });
    }
    let content_hash: [u8; 32] = v[..32].try_into().map_err(|_| Error::CorruptRecord { ns: NS })?;
    let uri = core::str::from_utf8(&v[SOURCE_HEAD..]).map_err(|_| Error::CorruptRecord { ns: NS })?;
    Ok(SourceRecord { content_hash, indexed_at: le64(&v[32..40], NS)?, uri: uri.into() })
}

/// Clave de un bloque de POSTINGS. Los términos no contienen `0x00` (son
/// letras, dígitos y `_`), así que el separador ordena todos los bloques de
/// un término juntos y antes que los de cualquier término que lo extienda.
pub(crate) fn posting_key(term: &str, last: u64) -> alloc::vec::Vec<u8> {
    let mut k = alloc::vec::Vec::with_capacity(term.len() + 9);
    k.extend_from_slice(term.as_bytes());
    k.push(0);
    k.extend_from_slice(&last.to_be_bytes());
    k
}

/// Cota exclusiva de los bloques de `term`: `término ++ 0x01`.
pub(crate) fn posting_upper(term: &str) -> alloc::vec::Vec<u8> {
    let mut k = alloc::vec::Vec::with_capacity(term.len() + 1);
    k.extend_from_slice(term.as_bytes());
    k.push(1);
    k
}

/// `(término, último id)` de una clave de POSTINGS.
pub(crate) fn parse_posting_key(k: &[u8]) -> Result<(&str, u64)> {
    const NS: u8 = NS_POSTINGS;
    let split = k.len().checked_sub(9).ok_or(Error::CorruptRecord { ns: NS })?;
    let (term, rest) = k.split_at(split);
    if rest[0] != 0 {
        return Err(Error::CorruptRecord { ns: NS });
    }
    let term = core::str::from_utf8(term).map_err(|_| Error::CorruptRecord { ns: NS })?;
    let a: [u8; 8] = rest[1..].try_into().map_err(|_| Error::CorruptRecord { ns: NS })?;
    Ok((term, u64::from_be_bytes(a)))
}

/// TERMS: `[df u32][último id u64]`, LE.
pub(crate) fn encode_term(df: u32, last: u64) -> [u8; 12] {
    let mut v = [0u8; 12];
    v[..4].copy_from_slice(&df.to_le_bytes());
    v[4..].copy_from_slice(&last.to_le_bytes());
    v
}

pub(crate) fn decode_term(v: &[u8]) -> Result<(u32, u64)> {
    if v.len() != 12 {
        return Err(Error::CorruptRecord { ns: NS_TERMS });
    }
    Ok((le32(&v[..4], NS_TERMS)?, le64(&v[4..], NS_TERMS)?))
}

/// SOURCE_URI y SOURCE_IDS guardan un único entero.
pub(crate) fn decode_u32(v: &[u8], ns: u8) -> Result<u32> {
    le32(v, ns)
}

pub(crate) fn decode_u64(v: &[u8], ns: u8) -> Result<u64> {
    le64(v, ns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_sort_numerically() {
        assert!(code_key(0, 255) < code_key(0, 256));
        assert!(code_key(0, u64::MAX) < code_key(1, 0));
        assert!(source_chunk_key(1, 9) < source_chunk_key(1, 10));
        assert!(code_key(u16::MAX, u64::MAX).as_slice() < upper(10).as_slice());
        assert_eq!(parse_code_key(&code_key(7, 42)).unwrap(), (7, 42));
        assert_eq!(parse_source_chunk_key(&source_chunk_key(3, 4)).unwrap(), (3, 4));
    }

    #[test]
    fn compact_records_roundtrip() {
        assert_eq!(encode_text((0, 0), ""), None);
        assert_eq!(decode_text(None).unwrap(), ((0, 0), "".into()));
        for (span, text) in [((0, 0), "a"), ((3, 300), ""), ((u64::MAX, 1), "hola ñ")] {
            let v = encode_text(span, text).unwrap();
            assert_eq!(v.len(), crate::varint::len(span.0) + crate::varint::len(span.1) + text.len());
            assert_eq!(decode_text(Some(&v)).unwrap(), (span, text.into()));
        }
        // Un registro vacío no se escribe nunca: leerlo es corrupción.
        assert_eq!(decode_text(Some(&[0, 0])), Err(Error::CorruptRecord { ns: NS_PAYLOAD }));
        assert_eq!(decode_text(Some(&[0x80])), Err(Error::CorruptRecord { ns: NS_PAYLOAD }));
        assert_eq!(decode_range(&encode_range(7, 1 << 40)).unwrap(), (7, 1 << 40));
        assert_eq!(decode_range(&[0; 11]), Err(Error::CorruptRecord { ns: NS_SOURCE_RANGE }));
        assert_eq!(decode_uri(&encode_uri(3, None)).unwrap(), (3, None));
        assert_eq!(decode_uri(&encode_uri(3, Some(9))).unwrap(), (3, Some(9)));
        assert_eq!(decode_uri(&[0; 8]), Err(Error::CorruptRecord { ns: NS_SOURCE_URI }));
    }

    #[test]
    fn records_roundtrip_and_reject_short_input() {
        let p = encode_payload(1, 2, (3, 4), "hola ñ");
        let d = decode_payload(&p).unwrap();
        assert_eq!((d.source, d.chunk, d.span, d.text.as_str()), (1, 2, (3, 4), "hola ñ"));
        assert_eq!(decode_payload(&p[..10]), Err(Error::CorruptRecord { ns: NS_PAYLOAD }));

        let s = encode_source(&[7; 32], 99, "file:///a");
        let d = decode_source(&s).unwrap();
        assert_eq!((d.content_hash, d.indexed_at, d.uri.as_str()), ([7; 32], 99, "file:///a"));

        assert_eq!(decode_vec(&[1, 2, 3], 3).unwrap(), &[1u8, 2, 3][..]);
        assert_eq!(decode_vec(&[1, 2, 3], 4), Err(Error::CorruptRecord { ns: NS_VECS }));
        assert_eq!(decode_list(&encode_list(513)).unwrap(), 513);
        assert_eq!(decode_list(&[1, 2, 3]), Err(Error::CorruptRecord { ns: NS_LISTS }));
    }

    #[test]
    fn invalid_utf8_is_corruption() {
        let mut p = encode_payload(0, 0, (0, 0), "x");
        let last = p.len() - 1;
        p[last] = 0xff;
        assert_eq!(decode_payload(&p), Err(Error::CorruptRecord { ns: NS_PAYLOAD }));
    }
}
