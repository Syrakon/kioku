//! Dónde viven los vectores int8 del re-rank (`diseno-vectorial.md` §9).
//!
//! # Región plana (esquema 4)
//!
//! Los int8 de toda la base forman un único array de bytes virtual: el del id
//! `i` ocupa `[i·len, (i+1)·len)`, con `len = 4 + n`. El array se trocea en
//! páginas de región de `cap` bytes, y la página `p` se guarda en REGION bajo
//! la clave `p` (u32 BE) como un valor de exactamente `cap` bytes. `cap` es
//! la capacidad de una página de overflow del motor, fijada al crear la base,
//! así que cada página de región ocupa justo una página de overflow: sin
//! desperdicio, y con el CRC, el cifrado y las transacciones del motor.
//!
//! Un vector puede cruzar el límite entre dos páginas (o más, si
//! `len > cap`). Por eso la dimensión ya no la limita el tamaño de página: el
//! esquema 2 exigía que el int8 cupiera en línea en una hoja, D ≤ ~8.100.
//!
//! Los ids se asignan en orden y nunca se reutilizan, así que insertar solo
//! reescribe la última página a medias y crea las siguientes. Una página que
//! se crea se rellena con `0xFF`: los bytes que nadie ha escrito leen como
//! lápida.
//!
//! **Borrar** deja una lápida, `0xFF × 4` en la escala del int8 (un NaN que
//! `int8::encode` no produce nunca: solo acepta vectores finitos), y borra
//! cada página de la que ya no queda ningún vector vivo. Una página que falta
//! también es «sin vector»: así lo lee el grafo, que guarda ids ya borrados.
//! Los huecos de una página que conserva algún vivo no se recuperan.
//!
//! # VECS (esquemas 2 y 3)
//!
//! Las bases anteriores guardan un int8 por id en VECS, en línea. Se siguen
//! leyendo y escribiendo así; [`Store`] esconde la diferencia.

use std::collections::{BTreeMap, VecDeque};
use std::vec::Vec;

use super::records::*;
use crate::tree::Cursor;
use crate::tx::{Bulk, PageSource, ReadTxn, WriteTxn};
use crate::{Error, Result};

/// Escala de un int8 borrado.
const DEAD: [u8; 4] = [0xFF; 4];

/// Lo común a una lectura y a una escritura en curso: `get` y `scan` sobre
/// su instantánea.
pub(crate) trait Snap: PageSource + Sized {
    fn get(&self, ns: u8, key: &[u8]) -> Result<Option<Vec<u8>>>;
    fn scan(&self, ns: u8, from: &[u8], to: &[u8]) -> Result<Cursor<'_, Self>>;
}

impl Snap for ReadTxn<'_> {
    fn get(&self, ns: u8, key: &[u8]) -> Result<Option<Vec<u8>>> {
        ReadTxn::get(self, ns, key)
    }
    fn scan(&self, ns: u8, from: &[u8], to: &[u8]) -> Result<Cursor<'_, Self>> {
        ReadTxn::scan(self, ns, from, to)
    }
}

impl Snap for Bulk<'_, '_> {
    fn get(&self, ns: u8, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Bulk::get(self, ns, key)
    }
    fn scan(&self, ns: u8, from: &[u8], to: &[u8]) -> Result<Cursor<'_, Self>> {
        Bulk::scan(self, ns, from, to)
    }
}

impl Snap for WriteTxn<'_> {
    fn get(&self, ns: u8, key: &[u8]) -> Result<Option<Vec<u8>>> {
        WriteTxn::get(self, ns, key)
    }
    fn scan(&self, ns: u8, from: &[u8], to: &[u8]) -> Result<Cursor<'_, Self>> {
        WriteTxn::scan(self, ns, from, to)
    }
}

fn corrupt() -> Error {
    Error::CorruptRecord { ns: NS_REGION }
}

fn page_key(p: u32) -> [u8; 4] {
    p.to_be_bytes()
}

fn parse_page_key(k: &[u8]) -> Result<u32> {
    let a: [u8; 4] = k.try_into().map_err(|_| corrupt())?;
    Ok(u32::from_be_bytes(a))
}

/// Copia en `dst` los bytes desde `off` de la concatenación de `vecs`, cada
/// uno de `len` bytes.
fn copy_from(vecs: &[&[u8]], len: usize, mut off: usize, dst: &mut [u8]) -> Result<()> {
    let mut d = 0;
    while d < dst.len() {
        let (i, o) = (off / len, off % len);
        let n = (len - o).min(dst.len() - d);
        let src = vecs.get(i).and_then(|v| v.get(o..o + n)).ok_or(corrupt())?;
        dst[d..d + n].copy_from_slice(src);
        d += n;
        off += n;
    }
    Ok(())
}

/// La región plana de una base: `len` bytes por vector, `cap` por página.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Region {
    len: u64,
    cap: u64,
}

impl Region {
    pub(crate) fn new(len: usize, cap: usize) -> Result<Self> {
        if len == 0 || cap == 0 {
            return Err(corrupt());
        }
        Ok(Self { len: len as u64, cap: cap as u64 })
    }

    /// Bytes `[inicio, fin)` del vector `id`.
    fn range(&self, id: u64) -> Result<(u64, u64)> {
        let a = id.checked_mul(self.len).ok_or(Error::Full)?;
        Ok((a, a.checked_add(self.len).ok_or(Error::Full)?))
    }

    fn page_of(&self, off: u64) -> Result<u32> {
        u32::try_from(off / self.cap).map_err(|_| Error::Full)
    }

    /// Páginas que ocupa el vector `id`.
    fn pages(&self, id: u64) -> Result<(u32, u32)> {
        let (a, b) = self.range(id)?;
        Ok((self.page_of(a)?, self.page_of(b - 1)?))
    }

    /// Primer y último id con algún byte en la página `p`.
    fn ids_in(&self, p: u32) -> (u64, u64) {
        let base = u64::from(p) * self.cap;
        (base / self.len, (base + self.cap - 1) / self.len)
    }

    fn check_page(&self, v: &[u8]) -> Result<()> {
        if v.len() as u64 != self.cap { Err(corrupt()) } else { Ok(()) }
    }

    /// Añade a `out` el trozo `[a, b)` de la página `p`, de contenido `page`.
    fn slice_into(&self, p: u32, page: &[u8], a: u64, b: u64, out: &mut Vec<u8>) {
        let base = u64::from(p) * self.cap;
        let (from, to) = (a.max(base) - base, b.min(base + self.cap) - base);
        out.extend_from_slice(&page[from as usize..to as usize]);
    }

    /// El int8 de `id`, o `None` si está borrado o le falta alguna página.
    pub(crate) fn get<S: Snap>(&self, s: &S, id: u64) -> Result<Option<Vec<u8>>> {
        let (a, b) = self.range(id)?;
        let (p0, p1) = self.pages(id)?;
        let mut out = Vec::with_capacity(self.len as usize);
        for p in p0..=p1 {
            let Some(page) = s.get(NS_REGION, &page_key(p))? else { return Ok(None) };
            self.check_page(&page)?;
            self.slice_into(p, &page, a, b, &mut out);
        }
        Ok(if out.starts_with(&DEAD) { None } else { Some(out) })
    }

    /// Escribe en `[start, start + n)` lo que deje `fill(desplazamiento, destino)`.
    /// Una página que no existe se crea llena de `0xFF` si `create`; si no,
    /// ese trozo se salta.
    fn write_range(&self, tx: &mut WriteTxn<'_>, start: u64, n: u64, create: bool, mut fill: impl FnMut(usize, &mut [u8]) -> Result<()>) -> Result<()> {
        if n == 0 {
            return Ok(());
        }
        let end = start.checked_add(n).ok_or(Error::Full)?;
        for p in self.page_of(start)?..=self.page_of(end - 1)? {
            let mut page = match tx.get(NS_REGION, &page_key(p))? {
                Some(v) => {
                    self.check_page(&v)?;
                    v
                }
                None if create => std::vec![0xFF; self.cap as usize],
                None => continue,
            };
            let base = u64::from(p) * self.cap;
            let (a, b) = (start.max(base), end.min(base + self.cap));
            fill((a - start) as usize, &mut page[(a - base) as usize..(b - base) as usize])?;
            tx.put(NS_REGION, &page_key(p), &page)?;
        }
        Ok(())
    }

    /// Escribe los int8 de los ids `first, first + 1, …`, que no existían.
    pub(crate) fn append(&self, tx: &mut WriteTxn<'_>, first: u64, vecs: &[&[u8]]) -> Result<()> {
        if vecs.iter().any(|v| v.len() as u64 != self.len) {
            return Err(Error::CorruptRecord { ns: NS_REGION });
        }
        let (start, _) = self.range(first)?;
        let n = self.len.checked_mul(vecs.len() as u64).ok_or(Error::Full)?;
        let len = self.len as usize;
        self.write_range(tx, start, n, true, |off, dst| copy_from(vecs, len, off, dst))
    }

    /// Borra los int8 de `ids`, cuyas entradas de LISTS ya se han borrado en
    /// `tx`: borra cada página tocada que se queda sin vivos y deja lápida en
    /// las demás.
    pub(crate) fn kill(&self, tx: &mut WriteTxn<'_>, ids: &[u64]) -> Result<()> {
        // Por página tocada, los trozos de escala que caen en ella.
        let mut heads: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
        for &id in ids {
            let (a, _) = self.range(id)?;
            let (p0, p1) = self.pages(id)?;
            for p in p0..=p1 {
                heads.entry(p).or_default();
            }
            let (h0, h1) = (self.page_of(a)?, self.page_of(a + DEAD.len() as u64 - 1)?);
            for p in h0..=h1 {
                heads.entry(p).or_default().push((a, a + DEAD.len() as u64));
            }
        }
        for (p, cuts) in heads {
            let (lo, hi) = self.ids_in(p);
            let alive = tx.scan(NS_LISTS, &id_key(lo), &id_key(hi.saturating_add(1)))?.next()?.is_some();
            if !alive {
                tx.delete(NS_REGION, &page_key(p))?;
                continue;
            }
            if cuts.is_empty() {
                continue;
            }
            let Some(mut page) = tx.get(NS_REGION, &page_key(p))? else { continue };
            self.check_page(&page)?;
            let base = u64::from(p) * self.cap;
            for (a, b) in cuts {
                let (from, to) = (a.max(base) - base, b.min(base + self.cap) - base);
                page[from as usize..to as usize].fill(0xFF);
            }
            tx.put(NS_REGION, &page_key(p), &page)?;
        }
        Ok(())
    }

    /// Recorre en orden los vivos (los ids de LISTS) desde `from`, con su
    /// int8. Lee cada página de región una vez. Un vivo sin int8 completo,
    /// o con lápida, es corrupción.
    pub(crate) fn for_each<S: Snap>(&self, s: &S, from: u64, mut f: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<()> {
        let mut ids = s.scan(NS_LISTS, &id_key(from), &upper(8))?;
        let first = self.range(from).and_then(|(a, _)| self.page_of(a)).unwrap_or(u32::MAX);
        let mut pages = s.scan(NS_REGION, &page_key(first), &upper(4))?;
        let mut win: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut buf = Vec::with_capacity(self.len as usize);
        while let Some((k, _)) = ids.next()? {
            let id = parse_id_key(&k, NS_LISTS)?;
            let (a, b) = self.range(id)?;
            let (p0, p1) = self.pages(id)?;
            while win.front().is_some_and(|(p, _)| *p < p0) {
                win.pop_front();
            }
            while win.back().is_none_or(|(p, _)| *p < p1) {
                let Some((k, v)) = pages.next()? else { break };
                let p = parse_page_key(&k)?;
                self.check_page(&v)?;
                if p >= p0 {
                    win.push_back((p, v));
                }
            }
            buf.clear();
            for (i, p) in (p0..=p1).enumerate() {
                match win.get(i) {
                    Some((q, page)) if *q == p => self.slice_into(p, page, a, b, &mut buf),
                    _ => return Err(corrupt()),
                }
            }
            if buf.starts_with(&DEAD) {
                return Err(corrupt());
            }
            f(id, &buf)?;
        }
        Ok(())
    }

    /// Invariantes de la región, con `alive` los ids vivos en orden: cada
    /// vivo se lee entero y sin lápida (`Err` si no), toda página mide `cap`
    /// y ninguna sobra (cada una tiene algún vivo).
    pub(crate) fn audit(&self, r: &ReadTxn<'_>, alive: &[u64]) -> Result<bool> {
        let mut seen = 0usize;
        self.for_each(r, 0, |_, _| {
            seen += 1;
            Ok(())
        })?;
        if seen != alive.len() {
            return Ok(false);
        }
        let mut cur = Snap::scan(r, NS_REGION, &[], &upper(4))?;
        while let Some((k, v)) = cur.next()? {
            let p = parse_page_key(&k)?;
            self.check_page(&v)?;
            let (lo, hi) = self.ids_in(p);
            let i = alive.partition_point(|&id| id < lo);
            if alive.get(i).is_none_or(|&id| id > hi) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Dónde guarda la base sus int8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Store {
    /// Sin re-rank: no hay int8.
    None,
    /// Esquemas 2 y 3: VECS, un int8 de `len` bytes por id.
    Vecs { len: usize },
    /// Esquema 4: la región plana.
    Region(Region),
}

impl Store {
    /// Escribe los int8 de los ids nuevos `first, first + 1, …`.
    pub(crate) fn append(&self, tx: &mut WriteTxn<'_>, first: u64, vecs: &[&[u8]]) -> Result<()> {
        match self {
            Store::None => Ok(()),
            Store::Vecs { .. } => {
                for (i, v) in vecs.iter().enumerate() {
                    tx.put(NS_VECS, &id_key(first + i as u64), v)?;
                }
                Ok(())
            }
            Store::Region(g) => g.append(tx, first, vecs),
        }
    }

    /// Borra los int8 de `ids`, ya fuera de LISTS en `tx`.
    pub(crate) fn kill(&self, tx: &mut WriteTxn<'_>, ids: &[u64]) -> Result<()> {
        match self {
            Store::None => Ok(()),
            Store::Vecs { .. } => {
                for &id in ids {
                    tx.delete(NS_VECS, &id_key(id))?;
                }
                Ok(())
            }
            Store::Region(g) => g.kill(tx, ids),
        }
    }

    /// El int8 de `id`, o `None` si no lo hay (borrado, o sin re-rank).
    pub(crate) fn get<S: Snap>(&self, s: &S, id: u64) -> Result<Option<Vec<u8>>> {
        match self {
            Store::None => Ok(None),
            Store::Vecs { len } => match s.get(NS_VECS, &id_key(id))? {
                Some(v) => {
                    decode_vec(&v, *len)?;
                    Ok(Some(v))
                }
                None => Ok(None),
            },
            Store::Region(g) => g.get(s, id),
        }
    }

    /// Recorre en orden de id los int8 de los vivos desde `from`.
    pub(crate) fn for_each<S: Snap>(&self, s: &S, from: u64, mut f: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<()> {
        match self {
            Store::None => Ok(()),
            Store::Vecs { len } => {
                let mut cur = s.scan(NS_VECS, &id_key(from), &upper(8))?;
                while let Some((k, v)) = cur.next()? {
                    f(parse_id_key(&k, NS_VECS)?, decode_vec(&v, *len)?)?;
                }
                Ok(())
            }
            Store::Region(g) => g.for_each(s, from, f),
        }
    }

    /// Invariantes 1 y 3 sobre los int8, con `alive` los ids de LISTS en
    /// orden: uno por vivo, de la longitud exacta, y nada más; el espacio
    /// del otro formato, vacío.
    pub(crate) fn audit(&self, r: &ReadTxn<'_>, alive: &[u64]) -> Result<bool> {
        let empty = |ns: u8, key_len: usize| -> Result<bool> { Ok(Snap::scan(r, ns, &[], &upper(key_len))?.next()?.is_none()) };
        match self {
            Store::None => Ok(empty(NS_VECS, 8)? && empty(NS_REGION, 4)?),
            Store::Vecs { len } => {
                let mut n = 0usize;
                let mut cur = Snap::scan(r, NS_VECS, &[], &upper(8))?;
                while let Some((k, v)) = cur.next()? {
                    let id = parse_id_key(&k, NS_VECS)?;
                    decode_vec(&v, *len)?;
                    if alive.binary_search(&id).is_err() {
                        return Ok(false);
                    }
                    n += 1;
                }
                Ok(n == alive.len() && empty(NS_REGION, 4)?)
            }
            Store::Region(g) => Ok(empty(NS_VECS, 8)? && g.audit(r, alive)?),
        }
    }
}
