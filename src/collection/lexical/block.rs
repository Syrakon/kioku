//! Bloques de POSTINGS: hasta [`BLOCK_MAX`] apariciones de un término, en
//! orden de id, comprimidas con varints.
//!
//! ```text
//! [n][id₀][tf₀][dl₀] ([Δid][tf][dl]) × (n − 1)      todo varint LEB128
//! ```
//!
//! `Δid` es la diferencia con el id anterior, siempre ≥ 1. `dl` va en cada
//! aparición, aunque se repita entre términos del mismo fragmento: así BM25
//! puntúa con un solo recorrido del bloque, sin una lectura suelta por
//! candidato. Con fragmentos consecutivos, una aparición ocupa ~3–4 bytes.

use std::vec::Vec;

use super::super::records::NS_POSTINGS;
use crate::{Error, Result};

/// Apariciones por bloque. Con ~4 bytes cada una, un bloque cabe en línea en
/// una página de 4 KB.
pub(crate) const BLOCK_MAX: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Posting {
    pub id: u64,
    /// Veces que el término aparece en el fragmento.
    pub tf: u32,
    /// Términos del fragmento.
    pub dl: u32,
}

const CORRUPT: Error = Error::CorruptRecord { ns: NS_POSTINGS };

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(b: &[u8], at: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*at).ok_or(CORRUPT)?;
        *at += 1;
        let low = u64::from(byte & 0x7f);
        if shift == 63 && low > 1 {
            return Err(CORRUPT);
        }
        v |= low << shift;
        if byte & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(CORRUPT)
}

fn get_u32(b: &[u8], at: &mut usize) -> Result<u32> {
    u32::try_from(get_varint(b, at)?).map_err(|_| CORRUPT)
}

/// Codifica un bloque no vacío con ids estrictamente crecientes.
pub(crate) fn encode(block: &[Posting]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 4 * block.len());
    put_varint(&mut out, block.len() as u64);
    let mut prev = None;
    for p in block {
        put_varint(&mut out, prev.map_or(p.id, |q: u64| p.id - q));
        put_varint(&mut out, u64::from(p.tf));
        put_varint(&mut out, u64::from(p.dl));
        prev = Some(p.id);
    }
    out
}

/// Decodifica y valida: ni vacío ni por encima de [`BLOCK_MAX`], ids
/// estrictamente crecientes, `tf ≥ 1`, `tf ≤ dl` y sin bytes de sobra.
pub(crate) fn decode(b: &[u8]) -> Result<Vec<Posting>> {
    let mut out = Vec::new();
    decode_into(b, &mut out)?;
    Ok(out)
}

/// Como [`decode`], sobre un búfer que se reutiliza entre bloques.
pub(crate) fn decode_into(b: &[u8], out: &mut Vec<Posting>) -> Result<()> {
    out.clear();
    let mut at = 0;
    let n = usize::try_from(get_varint(b, &mut at)?).map_err(|_| CORRUPT)?;
    if n == 0 || n > BLOCK_MAX {
        return Err(CORRUPT);
    }
    out.reserve(n);
    let mut prev: Option<u64> = None;
    for _ in 0..n {
        let d = get_varint(b, &mut at)?;
        let id = match prev {
            None => d,
            Some(_) if d == 0 => return Err(CORRUPT),
            Some(q) => q.checked_add(d).ok_or(CORRUPT)?,
        };
        let tf = get_u32(b, &mut at)?;
        let dl = get_u32(b, &mut at)?;
        if tf == 0 || tf > dl {
            return Err(CORRUPT);
        }
        out.push(Posting { id, tf, dl });
        prev = Some(id);
    }
    if at != b.len() {
        return Err(CORRUPT);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(id: u64, tf: u32, dl: u32) -> Posting {
        Posting { id, tf, dl }
    }

    #[test]
    fn roundtrip() {
        let b = [p(5, 1, 40), p(6, 3, 120), p(1_000_000, 2, 2), p(u64::MAX, 1, u32::MAX)];
        assert_eq!(decode(&encode(&b)).unwrap(), b);
        // Fragmentos consecutivos de ~100 términos: 4 bytes por aparición.
        let run: Vec<Posting> = (1000..1128).map(|i| p(i, 1, 100)).collect();
        assert!(encode(&run).len() <= 2 + 4 * run.len());
    }

    #[test]
    fn rejects_malformed_blocks() {
        let good = encode(&[p(1, 1, 3), p(2, 2, 3)]);
        assert_eq!(decode(&good[..good.len() - 1]), Err(CORRUPT));
        let mut extra = good.clone();
        extra.push(0);
        assert_eq!(decode(&extra), Err(CORRUPT));
        assert_eq!(decode(&[0]), Err(CORRUPT));
        // Id repetido (Δ = 0), tf = 0 y tf > dl.
        assert_eq!(decode(&[2, 1, 1, 1, 0, 1, 1]), Err(CORRUPT));
        assert_eq!(decode(&[1, 1, 0, 1]), Err(CORRUPT));
        assert_eq!(decode(&[1, 1, 3, 2]), Err(CORRUPT));
        // Varint de más de 64 bits.
        assert_eq!(decode(&[1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f, 1, 1]), Err(CORRUPT));
        let too_many: Vec<u8> = {
            let mut v = Vec::new();
            put_varint(&mut v, (BLOCK_MAX + 1) as u64);
            v
        };
        assert_eq!(decode(&too_many), Err(CORRUPT));
    }
}
