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
    ///    lista que dice LISTS, un PAYLOAD (en el esquema 6, como mucho uno,
    ///    y nunca vacío) y, con re-rank, un int8 (en VECS o en la región
    ///    plana); y no hay códigos, payloads ni int8 sueltos, ni páginas de
    ///    región sin ningún vivo;
    /// 2. `count` es el número de entradas de LISTS (y `sources` el de
    ///    SOURCES);
    /// 3. todo código y todo int8 mide lo que pide la dimensión;
    /// 5. (estructural) centroides presentes y listas en rango con IVF;
    ///    ninguno y todo en la lista 0 con índice plano;
    /// 6. SOURCE_URI y SOURCES son inversos exactos, y SOURCE_IDS enumera
    ///    exactamente los ids cuyo PAYLOAD apunta a esa fuente; en el
    ///    esquema 6, SOURCE_IDS vacío y, en su lugar, un rango de
    ///    SOURCE_RANGE por fuente con fragmentos, sin solaparse, citado por
    ///    su SOURCE_URI y con todo id vivo dentro de alguno;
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

        // 1 y 6: PAYLOAD y los enlaces de cada id con su fuente, en el
        // formato de la base (`fragment.rs`). `cited` son las fuentes con
        // algún fragmento y, en el esquema 6, `ranges` el rango de cada una.
        let mut texts: BTreeMap<u64, std::string::String> = BTreeMap::new();
        let mut ranges: HashMap<u32, u64> = HashMap::new();
        let cited: HashSet<u32>;
        if self.compact {
            if !self.check_compact(&r, &lists, &alive, &mut texts, &mut ranges)? {
                return Ok(false);
            }
            cited = ranges.keys().copied().collect();
        } else {
            match self.check_full(&r, &lists, &mut texts)? {
                Some(c) => cited = c,
                None => return Ok(false),
            }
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
            // En el esquema 6, el último id del rango si la fuente tiene
            // fragmentos, y solo entonces; antes, nunca.
            let (sid, last) = decode_uri(&v)?;
            if sources.get(&sid).map(|u| u.as_bytes()) != Some(k.as_slice()) || last != ranges.get(&sid).copied() {
                return Ok(false);
            }
            uris += 1;
        }
        if uris != sources.len() {
            return Ok(false);
        }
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
        if lists.keys().chain(ranges.values()).any(|&id| id >= next_id) || sources.keys().any(|&s| s >= next_source) {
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

    /// Esquema 6: PAYLOAD solo de ids vivos y nunca vacío; SOURCE_IDS vacío;
    /// los rangos de SOURCE_RANGE, ordenados, sin solaparse, uno por fuente
    /// y con todo id vivo dentro de alguno. Deja en `texts` el texto de cada
    /// vivo (vacío si no tiene PAYLOAD) y en `ranges` el último id del rango
    /// de cada fuente.
    fn check_compact(
        &self,
        r: &crate::tx::ReadTxn<'_>,
        lists: &HashMap<u64, u16>,
        alive: &[u64],
        texts: &mut BTreeMap<u64, std::string::String>,
        ranges: &mut HashMap<u32, u64>,
    ) -> Result<bool> {
        let mut cur = r.scan(NS_PAYLOAD, &[], &upper(8))?;
        while let Some((k, v)) = cur.next()? {
            let id = parse_id_key(&k, NS_PAYLOAD)?;
            let (_, text) = decode_text(Some(&v))?;
            if !lists.contains_key(&id) {
                return Ok(false);
            }
            if self.info.lexical {
                texts.insert(id, text);
            }
        }
        if self.info.lexical {
            for &id in alive {
                texts.entry(id).or_default();
            }
        }
        if r.scan(NS_SOURCE_IDS, &[], &upper(8))?.next()?.is_some() {
            return Ok(false);
        }
        let (mut prev, mut covered) = (None::<u64>, 0usize);
        let mut cur = r.scan(NS_SOURCE_RANGE, &[], &upper(8))?;
        while let Some((k, v)) = cur.next()? {
            let last = parse_id_key(&k, NS_SOURCE_RANGE)?;
            let (sid, first) = decode_range(&v)?;
            let fits = first <= last && u32::try_from(last - first).is_ok();
            if !fits || prev.is_some_and(|p| first <= p) || ranges.insert(sid, last).is_some() {
                return Ok(false);
            }
            prev = Some(last);
            covered += alive.partition_point(|&id| id <= last) - alive.partition_point(|&id| id < first);
        }
        Ok(covered == alive.len())
    }

    /// Esquemas 2 a 5: PAYLOAD biyectivo con LISTS, SOURCE_IDS igual a lo
    /// que dicen los PAYLOAD y SOURCE_RANGE vacío. Deja en `texts` el texto
    /// de cada vivo y devuelve las fuentes citadas, o `None` si algo falla.
    fn check_full(
        &self,
        r: &crate::tx::ReadTxn<'_>,
        lists: &HashMap<u64, u16>,
        texts: &mut BTreeMap<u64, std::string::String>,
    ) -> Result<Option<HashSet<u32>>> {
        let mut by_chunk: HashMap<(u32, u32), u64> = HashMap::new();
        let mut cur = r.scan(NS_PAYLOAD, &[], &upper(8))?;
        while let Some((k, v)) = cur.next()? {
            let id = parse_id_key(&k, NS_PAYLOAD)?;
            let p = decode_payload(&v)?;
            if !lists.contains_key(&id) || by_chunk.insert((p.source, p.chunk), id).is_some() {
                return Ok(None);
            }
            if self.info.lexical {
                texts.insert(id, p.text);
            }
        }
        if by_chunk.len() != lists.len() {
            return Ok(None);
        }
        let mut linked = 0usize;
        let mut cur = r.scan(NS_SOURCE_IDS, &[], &upper(8))?;
        while let Some((k, v)) = cur.next()? {
            let key = parse_source_chunk_key(&k)?;
            if by_chunk.get(&key) != Some(&decode_u64(&v, NS_SOURCE_IDS)?) {
                return Ok(None);
            }
            linked += 1;
        }
        if linked != by_chunk.len() || r.scan(NS_SOURCE_RANGE, &[], &upper(8))?.next()?.is_some() {
            return Ok(None);
        }
        Ok(Some(by_chunk.keys().map(|(s, _)| *s).collect()))
    }
}
