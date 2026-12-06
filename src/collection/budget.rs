//! Presupuesto de RAM compartido entre bases abiertas
//! (`diseno-vectorial.md` §3).
//!
//! Una base retiene, además de su coste fijo de apertura, dos cosas que
//! crecen con lo que se consulta: el índice en RAM (`hot.rs`) y la caché
//! de páginas del `Pager`. Con muchas bases ya consultadas eso suma sin
//! tope. Un [`Budget`] lo acota entre todas las bases que se unen a él.
//!
//! # Cómo
//!
//! El registro guarda, por base, los bytes que retenía la última vez que se
//! usó y la marca de ese uso. Cada búsqueda y cada escritura los
//! actualizan al terminar. Si el total pasa del límite, se **vacían bases
//! enteras**, de la menos reciente a la más reciente, hasta quedar por
//! debajo del 90 % del límite. Vaciar una base es soltar su índice en RAM y
//! su caché de páginas; sigue abierta, y su siguiente búsqueda solo paga
//! volver a leerlos.
//!
//! Se vacían bases enteras y no entradas sueltas porque griu busca en
//! pocas bases por pregunta y deja el resto ociosas: soltar las ociosas da
//! casi lo mismo que una LRU global por página, sin coordinar cerrojos
//! entre bases en cada relleno de caché.
//!
//! # Qué nunca se vacía
//!
//! Ni una base que está en medio de una operación, ni las que usó la misma
//! operación que provoca el desalojo (una búsqueda en varias bases las
//! protege a todas). Por eso el límite es **blando**: si las bases en uso
//! ya lo superan por sí solas, se quedan como están, acotadas solo por sus
//! propios topes (`cache_pages` y el tamaño del índice).
//!
//! # Cerrojos
//!
//! Nunca se anidan. El del registro se toma para elegir las víctimas y se
//! suelta; después cada víctima se vacía con sus propios cerrojos. Medir
//! una base (`Held::bytes`) también va fuera del registro. Así dos
//! operaciones en bases distintas no pueden bloquearse entre sí.
//!
//! Una base elegida como víctima puede empezar a usarse entre la elección
//! y el vaciado. No pasa nada malo: lo que tenga en uso son `Arc` que
//! viven hasta que acabe, y lo peor es que recargue una lista. El registro
//! se corrige con su siguiente informe.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::vec::Vec;

use super::hot::Hot;
use crate::pager::PageCache;

/// Reloj de usos, común a todos los presupuestos: una búsqueda en bases de
/// presupuestos distintos usa una sola marca para todas.
static CLOCK: AtomicU64 = AtomicU64::new(1);

pub(crate) fn tick() -> u64 {
    CLOCK.fetch_add(1, Ordering::Relaxed)
}

/// Límite de RAM compartido por varias bases. Se clona barato: todas las
/// copias son el mismo presupuesto.
///
/// ```
/// # use kioku::collection::{Budget, Collection, CollectionOpts};
/// # use kioku::quant::Metric;
/// # use kioku::storage::MemStorage;
/// let budget = Budget::new(256 << 20);
/// let a = Collection::create(Box::new(MemStorage::new()), CollectionOpts::new("m", 8, Metric::Cosine))
///     .unwrap()
///     .with_budget(&budget);
/// assert_eq!(budget.bases(), 1);
/// # drop(a);
/// ```
#[derive(Clone)]
pub struct Budget {
    inner: Arc<Inner>,
}

struct Inner {
    limit: usize,
    members: Mutex<Members>,
}

#[derive(Default)]
struct Members {
    next_id: u64,
    list: Vec<Member>,
}

struct Member {
    id: u64,
    held: Weak<Held>,
    /// Bytes que retenía en su último informe.
    bytes: usize,
    /// Marca de su último uso.
    last: u64,
    /// Operaciones en curso sobre la base.
    active: u32,
}

/// Lo que una base retiene y se puede soltar.
pub(crate) struct Held {
    pub(crate) hot: Arc<Hot>,
    pub(crate) pages: PageCache,
}

impl Held {
    fn bytes(&self) -> usize {
        self.hot.bytes() + self.pages.bytes()
    }

    fn release(&self) {
        self.hot.clear();
        self.pages.clear();
    }
}

impl Budget {
    /// Presupuesto de `limit` bytes entre todas las bases que se unan con
    /// [`Collection::with_budget`](super::Collection::with_budget).
    pub fn new(limit: usize) -> Self {
        Self { inner: Arc::new(Inner { limit, members: Mutex::new(Members::default()) }) }
    }

    pub fn limit(&self) -> usize {
        self.inner.limit
    }

    /// Bytes retenidos por las bases abiertas según su último informe.
    pub fn used(&self) -> usize {
        self.lock().list.iter().filter(|m| m.held.strong_count() > 0).map(|m| m.bytes).sum()
    }

    /// Bases abiertas unidas a este presupuesto.
    pub fn bases(&self) -> usize {
        self.lock().list.iter().filter(|m| m.held.strong_count() > 0).count()
    }

    /// Un pánico con el cerrojo tomado deja como mucho un recuento
    /// desfasado, que el siguiente informe de cada base corrige.
    fn lock(&self) -> MutexGuard<'_, Members> {
        self.inner.members.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn join(&self, held: Arc<Held>) -> Membership {
        let bytes = held.bytes();
        let id = {
            let mut m = self.lock();
            let id = m.next_id;
            m.next_id += 1;
            m.list.push(Member { id, held: Arc::downgrade(&held), bytes, last: tick(), active: 0 });
            id
        };
        Membership { budget: self.clone(), id, held }
    }

    fn leave(&self, id: u64) {
        self.lock().list.retain(|m| m.id != id);
    }

    fn enter(&self, id: u64, stamp: u64) {
        if let Some(m) = self.lock().list.iter_mut().find(|m| m.id == id) {
            m.last = m.last.max(stamp);
            m.active += 1;
        }
    }

    /// Fin de una operación sobre la base `id`, que empezó con la marca
    /// `stamp` y ahora retiene `bytes`. Si el total pasa del límite, vacía
    /// bases ociosas usadas antes de `stamp`, de la más vieja a la más
    /// nueva, hasta el 90 % del límite.
    fn exit(&self, id: u64, bytes: usize, stamp: u64) {
        let victims: Vec<Arc<Held>> = {
            let mut m = self.lock();
            m.list.retain(|x| x.held.strong_count() > 0);
            if let Some(x) = m.list.iter_mut().find(|x| x.id == id) {
                x.bytes = bytes;
                x.active = x.active.saturating_sub(1);
            }
            let mut total: usize = m.list.iter().map(|x| x.bytes).sum();
            let limit = self.inner.limit;
            if total <= limit {
                return;
            }
            let target = limit - limit / 10;
            let mut order: Vec<usize> = (0..m.list.len())
                .filter(|&i| {
                    let x = &m.list[i];
                    x.active == 0 && x.last < stamp && x.bytes > 0
                })
                .collect();
            order.sort_by_key(|&i| m.list[i].last);
            let mut out = Vec::new();
            for i in order {
                if total <= target {
                    break;
                }
                let x = &mut m.list[i];
                total -= x.bytes;
                x.bytes = 0;
                if let Some(h) = x.held.upgrade() {
                    out.push(h);
                }
            }
            out
        };
        for h in victims {
            h.release();
        }
    }
}

/// La pertenencia de una base a un presupuesto. Al soltarse (se cierra la
/// base, o se une a otro) la base sale del registro.
pub(crate) struct Membership {
    budget: Budget,
    id: u64,
    held: Arc<Held>,
}

impl Membership {
    /// Marca el principio de una operación con la marca `stamp`. Mientras
    /// viva lo devuelto, la base no se vacía; al soltarlo se informa de lo
    /// que retiene y se reparte el presupuesto.
    pub(crate) fn enter(&self, stamp: u64) -> InUse<'_> {
        self.budget.enter(self.id, stamp);
        InUse { m: self, stamp }
    }

    pub(crate) fn budget(&self) -> &Budget {
        &self.budget
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.budget.leave(self.id);
    }
}

/// Una operación en curso sobre una base con presupuesto. Ver
/// [`Membership::enter`].
pub(crate) struct InUse<'a> {
    m: &'a Membership,
    stamp: u64,
}

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        let bytes = self.m.held.bytes();
        self.m.budget.exit(self.m.id, bytes, self.stamp);
    }
}
