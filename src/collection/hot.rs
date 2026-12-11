//! Índice en RAM por base abierta (fase 5 de `docs/diseno-vectorial.md`).
//!
//! Una búsqueda IVF lee los centroides enteros y unas 300 hojas de CODES
//! por consulta. Leídas del almacenamiento, cada hoja cuesta un `pread`,
//! un CRC y la validación de la página, y eso era casi toda la fase
//! `cursor`. Aquí se guardan, ya decodificados, los centroides y los
//! códigos de cada lista recorrida, en memoria contigua: la siguiente
//! consulta que pase por esa lista no toca el árbol.
//!
//! # Coherencia con la instantánea
//!
//! Todo lo guardado pertenece a UNA transacción confirmada, `txn`, la de la
//! lectura que lo cargó. Solo una lectura de esa misma transacción lo usa.
//! Una lectura más nueva (hubo un commit) vacía la caché y empieza otra; una
//! más vieja carga del árbol y no guarda nada. Así nunca se mezclan datos
//! de dos estados de la base, se escriba por `Collection` o directamente
//! por `Db`. El precio: tras cada commit, cada lista se vuelve a leer una
//! vez del árbol, que es lo que costaba antes en cada consulta.
//!
//! # RAM
//!
//! Los vectores int8 del re-rank ([`Vecs`]) se cargan enteros en la primera
//! búsqueda con re-rank: `dim + 4` bytes por vector (~39 MiB con 100.000 a
//! D = 384, ~77 MiB a D = 768). Si pasan de `RERANK_RAM_MAX` no se cargan, y
//! el re-rank lee cada candidato de la región. El resto es proporcional a lo recorrido:
//! como mucho, por vector, los bits del código
//! (96 B a D = 768, más el relleno del último bloque de 32 de cada lista), su id (8 B) y sus factores (16 B)
//! (con `b > 1` bits, además `b · D/8` bytes de planos y 16 de factores: 64 B a D = 128 con 3 bits), más los centroides
//! en f32. Con 100.000 vectores a D = 768, ~12,6 MiB. Se libera al cerrar la base o con
//! [`Collection::drop_hot`](super::Collection::drop_hot).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::vec::Vec;

use super::graph::Graph;
use super::ivf::Centroids;
use crate::TxnId;
use crate::quant::rabitq::BlockFactors;

/// Tramo de CODES que recorre una búsqueda plana: todo el espacio.
pub(crate) const FLAT: u32 = u32::MAX;

/// Los códigos de un tramo, en el orden de sus claves, ya preparados para
/// el escaneo: `blocks` son los bits de cada id en bloques traspuestos de
/// [`BLOCK`](crate::quant::rabitq::BLOCK) códigos
/// ([`pack_block`](crate::quant::rabitq::pack_block); el último, con
/// relleno) y `factors`, por bloque, lo que no depende de la consulta.
/// Con re-rank, `slots` es la posición en [`Vecs`] del vector de cada id:
/// así el re-rank no busca el id. Vacío sin re-rank.
///
/// Con códigos de más de 1 bit (`quant::exrabitq`), `ext` es un registro
/// por código, en el orden de `ids`: sus planos y sus factores seguidos
/// (`exrabitq::record_len`), lo que afina la estimación de un candidato.
/// Vacío con 1 bit.
pub(crate) struct List {
    pub(crate) ids: Vec<u64>,
    pub(crate) slots: Vec<u32>,
    pub(crate) blocks: Vec<u8>,
    pub(crate) factors: Vec<BlockFactors>,
    pub(crate) ext: Vec<u8>,
}

/// Los vectores int8 del re-rank de toda la base (VECS), en RAM: lo que
/// FAISS llama *refine*. Sin esto cada candidato re-rankeado es un `get`
/// del árbol, ~3 µs si su página no está en caché; aquí, una búsqueda
/// binaria. `ids` va ordenado (el de las claves de VECS) y el vector `i`
/// son los bytes `i·len .. (i+1)·len` de `data`.
///
/// Con ids casi seguidos, que es lo normal (se asignan en orden y solo los
/// borrados dejan huecos), `slots` da la posición directamente: índice
/// `id − primero`, `u32::MAX` en los huecos. Una búsqueda binaria en
/// 100.000 ids son ~17 accesos a memoria que fallan en caché; esto, uno.
/// Si los huecos son más que los ids, `slots` queda vacío y se usa la
/// búsqueda binaria.
pub(crate) struct Vecs {
    ids: Vec<u64>,
    slots: Vec<u32>,
    data: Vec<u8>,
    len: usize,
}

impl Vecs {
    /// `ids` en orden creciente y sus vectores seguidos en `data`, de `len`
    /// bytes cada uno.
    pub(crate) fn new(ids: Vec<u64>, data: Vec<u8>, len: usize) -> Self {
        let mut slots = Vec::new();
        if let (Some(&first), Some(&last)) = (ids.first(), ids.last()) {
            let span = last - first + 1;
            if span <= 2 * ids.len() as u64 && ids.len() < u32::MAX as usize {
                slots = std::vec![u32::MAX; span as usize];
                for (i, &id) in ids.iter().enumerate() {
                    slots[(id - first) as usize] = i as u32;
                }
            }
        }
        Self { ids, slots, data, len }
    }

    /// Posición del vector de `id`, para [`at`](Self::at).
    pub(crate) fn slot(&self, id: u64) -> Option<u32> {
        if self.slots.is_empty() {
            return self.ids.binary_search(&id).ok().map(|i| i as u32);
        }
        let at = usize::try_from(id.checked_sub(*self.ids.first()?)?).ok()?;
        match self.slots.get(at) {
            Some(&s) if s != u32::MAX => Some(s),
            _ => None,
        }
    }

    /// El vector en la posición `slot`.
    pub(crate) fn at(&self, slot: u32) -> Option<&[u8]> {
        let i = slot as usize;
        self.data.get(i * self.len..(i + 1) * self.len)
    }

    fn bytes(&self) -> usize {
        self.data.len() + self.ids.len() * 8 + self.slots.len() * 4
    }
}

#[derive(Default)]
struct State {
    txn: TxnId,
    centroids: Option<Arc<Centroids>>,
    /// `Some(None)`: decidido no cargarlos, la base es demasiado grande
    /// (`RERANK_RAM_MAX`); el re-rank los lee del almacenamiento.
    vecs: Option<Option<Arc<Vecs>>>,
    /// Por lista IVF, o [`FLAT`].
    lists: HashMap<u32, Arc<List>>,
    /// El grafo, con su generación (`graph.rs`). No pertenece a `txn`:
    /// una generación no cambia nunca, así que sirve a cualquier lectura
    /// que vea esa misma generación, y sobrevive a los commits.
    graph: Option<(u64, Arc<Graph>)>,
}

impl State {
    /// Prepara la caché para guardar algo de `txn`. `false` si `txn` es más
    /// vieja que lo guardado: entonces no se guarda.
    fn adopt(&mut self, txn: TxnId) -> bool {
        if txn > self.txn {
            let graph = self.graph.take();
            *self = State { txn, graph, ..State::default() };
        }
        txn == self.txn
    }
}

#[derive(Default)]
pub(crate) struct Hot {
    state: Mutex<State>,
}

impl Hot {
    /// Un pánico con el cerrojo tomado no deja la caché a medias de forma
    /// peligrosa: cada operación que la modifica reemplaza o inserta un
    /// `Arc` entero, y lo peor que queda es una entrada de menos. Por eso
    /// se sigue usando en vez de propagar el envenenamiento.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn centroids(&self, txn: TxnId, load: impl FnOnce() -> crate::Result<Centroids>) -> crate::Result<Arc<Centroids>> {
        {
            let st = self.lock();
            if st.txn == txn
                && let Some(c) = &st.centroids
            {
                return Ok(Arc::clone(c));
            }
        }
        // La carga va sin el cerrojo: otra búsqueda puede cargar lo mismo a
        // la vez, y gana la que guarde la última. Las dos son iguales.
        let c = Arc::new(load()?);
        let mut st = self.lock();
        if st.adopt(txn) {
            st.centroids = Some(Arc::clone(&c));
        }
        Ok(c)
    }

    /// Los int8 en RAM, o `None` si `load` decide que no caben.
    pub(crate) fn vecs(&self, txn: TxnId, load: impl FnOnce() -> crate::Result<Option<Vecs>>) -> crate::Result<Option<Arc<Vecs>>> {
        {
            let st = self.lock();
            if st.txn == txn
                && let Some(v) = &st.vecs
            {
                return Ok(v.clone());
            }
        }
        let v = load()?.map(Arc::new);
        let mut st = self.lock();
        if st.adopt(txn) {
            st.vecs = Some(v.clone());
        }
        Ok(v)
    }

    pub(crate) fn list(&self, txn: TxnId, key: u32, load: impl FnOnce() -> crate::Result<List>) -> crate::Result<Arc<List>> {
        {
            let st = self.lock();
            if st.txn == txn
                && let Some(l) = st.lists.get(&key)
            {
                return Ok(Arc::clone(l));
            }
        }
        let l = Arc::new(load()?);
        let mut st = self.lock();
        if st.adopt(txn) {
            st.lists.insert(key, Arc::clone(&l));
        }
        Ok(l)
    }

    /// El grafo de la generación `generation`: el guardado si es esa, o el que
    /// cargue `load`. Se guarda si es más nuevo que el que hay.
    pub(crate) fn graph(&self, generation: u64, load: impl FnOnce() -> crate::Result<Graph>) -> crate::Result<Arc<Graph>> {
        {
            let st = self.lock();
            if let Some((g, graph)) = &st.graph
                && *g == generation
            {
                return Ok(Arc::clone(graph));
            }
        }
        let graph = Arc::new(load()?);
        let mut st = self.lock();
        if st.graph.as_ref().is_none_or(|(g, _)| *g < generation) {
            st.graph = Some((generation, Arc::clone(&graph)));
        }
        Ok(graph)
    }

    /// Bytes de vectores guardados ahora mismo: códigos, ids, centroides,
    /// vectores int8 y grafo.
    pub(crate) fn bytes(&self) -> usize {
        let st = self.lock();
        let lists: usize = st
            .lists
            .values()
            .map(|l| {
                l.blocks.len()
                    + l.ids.len() * 8
                    + l.slots.len() * 4
                    + l.factors.len() * core::mem::size_of::<BlockFactors>()
                    + l.ext.len()
            })
            .sum();
        lists
            + st.centroids.as_ref().map_or(0, |c| c.bytes())
            + st.vecs.as_ref().and_then(Option::as_ref).map_or(0, |v| v.bytes())
            + st.graph.as_ref().map_or(0, |(_, g)| g.bytes())
    }

    pub(crate) fn clear(&self) {
        *self.lock() = State::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(id: u64) -> List {
        List { ids: vec![id], slots: Vec::new(), blocks: Vec::new(), factors: Vec::new(), ext: Vec::new() }
    }

    fn cached(h: &Hot, txn: TxnId, key: u32) -> Option<u64> {
        let st = h.lock();
        if st.txn != txn {
            return None;
        }
        st.lists.get(&key).map(|l| l.ids[0])
    }

    /// Una transacción más nueva vacía lo guardado; una más vieja carga
    /// pero no guarda ni echa nada; la misma reutiliza sin cargar.
    #[test]
    fn only_the_newest_snapshot_is_kept() {
        let h = Hot::default();
        assert_eq!(h.list(5, 0, || Ok(list(50))).unwrap().ids, [50]);
        assert_eq!(h.list(5, 0, || panic!("tenía que reutilizar")).unwrap().ids, [50]);

        assert_eq!(h.list(4, 0, || Ok(list(40))).unwrap().ids, [40], "la vieja ve lo suyo");
        assert_eq!(h.list(4, 1, || Ok(list(41))).unwrap().ids, [41]);
        assert_eq!(cached(&h, 5, 0), Some(50), "la vieja no echa a la nueva");
        assert_eq!(cached(&h, 5, 1), None, "ni guarda lo suyo");

        assert_eq!(h.list(6, 1, || Ok(list(61))).unwrap().ids, [61]);
        assert_eq!(cached(&h, 6, 0), None, "la nueva vacía lo de la 5");
        assert_eq!(cached(&h, 6, 1), Some(61));
    }

    /// Un error al cargar no deja nada guardado.
    #[test]
    fn a_failed_load_stores_nothing() {
        let h = Hot::default();
        let err = crate::Error::CorruptRecord { ns: 0 };
        assert_eq!(h.list(3, 0, || Err(err)).err(), Some(err));
        assert_eq!(h.bytes(), 0);
        assert_eq!(h.list(3, 0, || Ok(list(30))).unwrap().ids, [30]);
    }
}
