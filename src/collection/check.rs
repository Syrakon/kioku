//! `Collection::check`: recorre la colección entera y comprueba los
//! invariantes de `diseno-vectorial.md` §10. Coste O(n) en lecturas y en
//! memoria (conjuntos de ids); es una auditoría, no un camino caliente, igual
//! que `Db::audit_pages` para las páginas.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::records::*;
use super::ivf::Centroids;
use super::{meta_u32, meta_u64, Collection, M_COUNT, M_NEXT_ID, M_NEXT_SOURCE, M_NLIST, M_SOURCES};
use crate::quant::{exrabitq, rabitq};
use crate::{Error, Result};

impl Collection {
    /// `true` si se cumplen todos los invariantes:
    ///
    /// 1. cada id de LISTS tiene exactamente un código en CODES, bajo la
    ///    lista que dice LISTS, un PAYLOAD y, con re-rank, un int8 (en VECS o
    ///    en la región plana); y no hay códigos, payloads ni int8 sueltos,
    ///    ni páginas de región sin ningún vivo;
    /// 2. `count` es el número de entradas de LISTS (y `sources` el de
    ///    SOURCES);
    /// 3. todo código y todo int8 mide lo que pide la dimensión;
    /// 5. (estructural) centroides presentes y listas en rango con IVF;
    ///    ninguno y todo en la lista 0 con índice plano;
    /// 6. SOURCE_URI y SOURCES son inversos exactos, y SOURCE_IDS enumera
    ///    exactamente los ids cuyo PAYLOAD apunta a esa fuente;
    ///
    /// 7. con índice léxico, TERMS y POSTINGS son exactamente los que salen
    ///    de tokenizar los textos de PAYLOAD (`lexical::check`);
    /// 8. con grafo, que se lea entero y valide, con sus ids por debajo de
    ///    su marca y la marca no por encima de `next_id`; sin él, NS_GRAPH
    ///    vacío (`graph.rs`);
    ///
    /// más `next_id` y `next_source` por encima de todo id usado.
    ///
    /// Un registro que no se puede decodificar es un `Err(CorruptRecord)`,
    /// no un `false`: ahí no hay invariante que evaluar.
    pub fn check(&self) -> Result<bool> {
        let r = self.db.begin_read();
        let dim = self.info.dim as usize;

        // LISTS: id -> lista. Sus claves son el conjunto de ids vivos.
        let mut lists: HashMap<u64, u16> = HashMap::new();
        let mut cur = r.scan(NS_LISTS, &[], &upper(8))?;
        while let Some((k, v)) = cur.next()? {
            lists.insert(parse_id_key(&k, NS_LISTS)?, decode_list(&v)?);
        }

        // 1 y 3: con re-rank, un int8 de la longitud exacta por cada id de
        // LISTS y ninguno más, en VECS o en la región según el esquema (en la
        // región, además, ninguna página sin vivos); sin re-rank, nada.
        let mut alive: std::vec::Vec<u64> = lists.keys().copied().collect();
        alive.sort_unstable();
        if !self.store.audit(&r, &alive)? {
            return Ok(false);
        }

        // 5, parte estructural: con índice plano no hay centroides y todo
        // está en la lista 0; con IVF hay exactamente `nlist` centroides
        // (claves 0..nlist, int8 de la longitud correcta) y ninguna lista
        // fuera de rango. Que cada código esté calculado sobre su centroide
        // no se puede verificar aquí: el código sale del f32 original, que
        // no se guarda.
        let nlist = meta_u32(r.get(NS_META, M_NLIST)?)?;
        if nlist == 0 {
            let mut cur = r.scan(NS_CENTROIDS, &[], &upper(2))?;
            if cur.next()?.is_some() || lists.values().any(|&l| l != 0) {
                return Ok(false);
            }
        } else {
            Centroids::from_cursor(r.scan(NS_CENTROIDS, &[], &upper(2))?, self.padded(), nlist)?;
            if lists.values().any(|&l| u32::from(l) >= nlist) {
                return Ok(false);
            }
        }

        // 1 y 3: CODES biyectivo con LISTS, en la lista correcta.
        let mut codes = 0usize;
        let bits = super::meta_code_bits(r.get(NS_META, super::M_CODE_BITS)?)?;
        let mut cur = r.scan(NS_CODES, &[], &upper(10))?;
        while let Some((k, v)) = cur.next()? {
            let (list, id) = parse_code_key(&k)?;
            let expected = exrabitq::code_len(dim, bits);
            if v.len() != expected {
                return Err(Error::CodeLength { expected: expected as u32, found: v.len() as u32 });
            }
            rabitq::Code::parse(&v[..rabitq::code_len(dim)], dim)?;
            if lists.get(&id) != Some(&list) {
                return Ok(false);
            }
            codes += 1;
        }
        if codes != lists.len() {
            return Ok(false);
        }

        // 1 y 6: PAYLOAD biyectivo con LISTS; recoge (fuente, fragmento) -> id.
        let mut by_chunk: HashMap<(u32, u32), u64> = HashMap::new();
        let mut texts: BTreeMap<u64, std::string::String> = BTreeMap::new();
        let mut payloads = 0usize;
        let mut cur = r.scan(NS_PAYLOAD, &[], &upper(8))?;
        while let Some((k, v)) = cur.next()? {
            let id = parse_id_key(&k, NS_PAYLOAD)?;
            let p = decode_payload(&v)?;
            if !lists.contains_key(&id) || by_chunk.insert((p.source, p.chunk), id).is_some() {
                return Ok(false);
            }
            if self.info.lexical {
                texts.insert(id, p.text);
            }
            payloads += 1;
        }
        if payloads != lists.len() {
            return Ok(false);
        }

        // 6: SOURCE_IDS igual a lo que dicen los PAYLOAD.
        let mut linked = 0usize;
        let mut cur = r.scan(NS_SOURCE_IDS, &[], &upper(8))?;
        while let Some((k, v)) = cur.next()? {
            let key = parse_source_chunk_key(&k)?;
            if by_chunk.get(&key) != Some(&decode_u64(&v, NS_SOURCE_IDS)?) {
                return Ok(false);
            }
            linked += 1;
        }
        if linked != by_chunk.len() {
            return Ok(false);
        }

        // 6: SOURCES y SOURCE_URI inversos; toda fuente citada existe.
        let mut sources: HashMap<u32, std::string::String> = HashMap::new();
        let mut cur = r.scan(NS_SOURCES, &[], &upper(4))?;
        while let Some((k, v)) = cur.next()? {
            let a: [u8; 4] = k.as_slice().try_into().map_err(|_| crate::Error::CorruptRecord { ns: NS_SOURCES })?;
            sources.insert(u32::from_be_bytes(a), decode_source(&v)?.uri);
        }
        let mut uris = 0usize;
        let mut cur = r.scan(NS_SOURCE_URI, &[], URI_UPPER)?;
        while let Some((k, v)) = cur.next()? {
            let sid = decode_u32(&v, NS_SOURCE_URI)?;
            if sources.get(&sid).map(|u| u.as_bytes()) != Some(k.as_slice()) {
                return Ok(false);
            }
            uris += 1;
        }
        if uris != sources.len() {
            return Ok(false);
        }
        let cited: HashSet<u32> = by_chunk.keys().map(|(s, _)| *s).collect();
        if !cited.iter().all(|s| sources.contains_key(s)) {
            return Ok(false);
        }

        // 2 y contadores de asignación.
        if meta_u64(r.get(NS_META, M_COUNT)?)? != lists.len() as u64
            || meta_u64(r.get(NS_META, M_SOURCES)?)? != sources.len() as u64
        {
            return Ok(false);
        }
        let next_id = meta_u64(r.get(NS_META, M_NEXT_ID)?)?;
        let next_source = meta_u32(r.get(NS_META, M_NEXT_SOURCE)?)?;
        if lists.keys().any(|&id| id >= next_id) || sources.keys().any(|&s| s >= next_source) {
            return Ok(false);
        }

        // 8: el grafo.
        if !self.check_graph(&r)? {
            return Ok(false);
        }

        // 7: con índice léxico, TERMS, POSTINGS y sus contadores son
        // exactamente los que salen de los textos de PAYLOAD; sin él, vacíos.
        if self.info.lexical {
            return super::lexical::check(&r, &texts);
        }
        for ns in [NS_TERMS, NS_POSTINGS] {
            if r.scan(ns, &[], &upper(super::lexical::MAX_TERM + 9))?.next()?.is_some() {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
