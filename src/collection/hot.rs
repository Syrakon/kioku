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
//! D = 384, ~77 MiB a D = 768). El resto es proporcional a lo recorrido:
//! como mucho, por vector, los bits del código
//! (96 B a D = 768, más el relleno del último bloque de 32 de cada lista), su id (8 B) y sus factores (16 B), más los centroides
//! en f32. Con 100.000 vectores a D = 768, ~12,6 MiB. Se libera al cerrar la base o con
//! [`Collection::drop_hot`](super::Collection::drop_hot).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::vec::Vec;

use super::ivf::Centroids;
use crate::TxnId;
use crate::quant::rabitq::Factors;

/// Tramo de CODES que recorre una búsqueda plana: todo el espacio.
pub(crate) const FLAT: u32 = u32::MAX;

/// Los códigos de un tramo, en el orden de sus claves, ya preparados para
/// el escaneo: `blocks` son los bits de cada id en bloques traspuestos de
/// [`BLOCK`](crate::quant::rabitq::BLOCK) códigos
/// ([`pack_block`](crate::quant::rabitq::pack_block); el último, con
/// relleno) y `factors` lo que no depende de la consulta.
pub(crate) struct List {
    pub(crate) ids: Vec<u64>,
    pub(crate) blocks: Vec<u8>,
    pub(crate) factors: Vec<Factors>,
}

/// Los vectores int8 del re-rank de toda la base (VECS), en RAM: lo que
/// FAISS llama *refine*. Sin esto cada candidato re-rankeado es un `get`
/// del árbol, ~3 µs si su página no está en caché; aquí, una búsqueda
/// binaria. `ids` va ordenado (el de las claves de VECS) y el vector `i`
/// son los bytes `i·len .. (i+1)·len` de `data`.
pub(crate) struct Vecs {
    pub(crate) ids: Vec<u64>,
    pub(crate) data: Vec<u8>,
    pub(crate) len: usize,
}

impl Vecs {
    pub(crate) fn get(&self, id: u64) -> Option<&[u8]> {
        let i = self.ids.binary_search(&id).ok()?;
        self.data.get(i * self.len..(i + 1) * self.len)
    }

    fn bytes(&self) -> usize {
        self.data.len() + self.ids.len() * 8
    }
}

#[derive(Default)]
struct State {
    txn: TxnId,
    centroids: Option<Arc<Centroids>>,
    vecs: Option<Arc<Vecs>>,
    /// Por lista IVF, o [`FLAT`].
    lists: HashMap<u32, Arc<List>>,
}

impl State {
    /// Prepara la caché para guardar algo de `txn`. `false` si `txn` es más
    /// vieja que lo guardado: entonces no se guarda.
    fn adopt(&mut self, txn: TxnId) -> bool {
        if txn > self.txn {
            *self = State { txn, ..State::default() };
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

    pub(crate) fn vecs(&self, txn: TxnId, load: impl FnOnce() -> crate::Result<Vecs>) -> crate::Result<Arc<Vecs>> {
        {
            let st = self.lock();
            if st.txn == txn
                && let Some(v) = &st.vecs
            {
                return Ok(Arc::clone(v));
            }
        }
        let v = Arc::new(load()?);
        let mut st = self.lock();
        if st.adopt(txn) {
            st.vecs = Some(Arc::clone(&v));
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

    /// Bytes de vectores guardados ahora mismo: códigos, ids, centroides y
    /// vectores int8.
    pub(crate) fn bytes(&self) -> usize {
        let st = self.lock();
        let lists: usize = st.lists.values().map(|l| l.blocks.len() + l.ids.len() * 8 + l.factors.len() * core::mem::size_of::<Factors>()).sum();
        lists + st.centroids.as_ref().map_or(0, |c| c.bytes()) + st.vecs.as_ref().map_or(0, |v| v.bytes())
    }

    pub(crate) fn clear(&self) {
        *self.lock() = State::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(id: u64) -> List {
        List { ids: vec![id], blocks: Vec::new(), factors: Vec::new() }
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
