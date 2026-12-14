//! Colección vectorial: una base kioku = un fichero = una colección de
//! vectores de un único modelo de embedding (`diseno-vectorial.md` §3).
//!
//! Encima de [`Db`] y sin acceso privilegiado: todo pasa por
//! `WriteTxn::put`/`delete`/`delete_range` y `ReadTxn::get`/`scan`, sobre los
//! espacios de claves de `records`. Cada operación que cambia la colección es
//! **una** transacción (invariante 4), así que un lector ve siempre una
//! colección entera, antes o después, nunca a medias.
//!
//! Fase 2: índice plano. Todos los códigos viven en la lista 0 y la búsqueda
//! los recorre enteros; la fase 3 añade IVF sin cambiar este formato.

mod budget;
mod check;
mod compact;
mod fragment;
pub mod graph;
mod hot;
pub mod hnsw;
mod hybrid;
pub mod ivf;
pub mod lexical;
pub(crate) mod records;
mod region;
mod search;
mod train;
mod write;

use std::string::String;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::vec::Vec;

use crate::quant::{self, Metric, Rotation};
use crate::tx::{Db, Options};
use crate::{Error, Result, Storage};
use records::*;

pub use budget::Budget;
#[cfg(feature = "std")]
pub use compact::COMPACT_SUFFIX;
pub use hybrid::{search_hybrid, HybridOpts};
pub use lexical::search_text;
pub use search::search;
pub use train::{IndexKind, TrainOpts, TrainReport};

/// Versión de esquema más nueva que lee y escribe este binario. Va en META,
/// aparte de la versión de formato del motor. Toda base nueva se escribe con
/// ella, sean cuales sean sus opciones.
///
/// El esquema 6 guarda registros compactos por fragmento. La fuente y el
/// fragmento de un id salen de un rango de ids por fuente (SOURCE_RANGE), no
/// de SOURCE_IDS, y PAYLOAD guarda solo el span en varints y el texto, sin
/// registro si los dos están vacíos. Con re-rank, los int8 van en la región
/// plana (`region.rs`); los bits del código van en META solo si son más de 1.
///
/// Las bases anteriores se siguen leyendo y escribiendo en su formato, con
/// PAYLOAD completo y SOURCE_IDS:
///
/// - 2: sin índice léxico; con re-rank, int8 en VECS.
/// - 3: el 2 con índice léxico.
/// - 4: con re-rank en la región plana y códigos de 1 bit.
/// - 5: el 4, con o sin re-rank, con códigos de más de 1 bit
///   (`quant::exrabitq`). Una base del 4 pasa al 5 si `train` sube sus bits
///   porque los int8 no caben en RAM ([`TrainOpts::disk_bits`]).
pub const SCHEMA: u32 = 6;

/// Esquema de una base de registros completos con códigos de más de 1 bit.
pub(crate) const EXT_SCHEMA: u32 = 5;

/// Esquema más antiguo que se lee: el 2, sin índice léxico.
pub const MIN_SCHEMA: u32 = 2;

/// Tamaño máximo de los int8 de una base para cargarlos enteros en RAM al
/// re-rankear (`hot::Vecs`). Por encima, cada candidato se lee de la región
/// en el almacenamiento: menos RAM y más lento. 256 MiB son 1M de vectores
/// a D = 256, o 330.000 a D = 768; los 25.000 de D = 32.768 (~820 MB) ya se
/// leen del disco.
pub const RERANK_RAM_MAX: u64 = 256 << 20;

/// Semilla de rotación por defecto. Fija a propósito: con la misma semilla
/// y la misma dimensión, una búsqueda sobre varias bases rota la consulta
/// una sola vez. La rotación no es un secreto y no gana nada con ser
/// distinta por base.
pub const DEFAULT_SEED: u64 = 0x6B69_6F6B_7531_0001;

/// Umbral por defecto para pasar de índice plano a IVF (fase 3).
pub const DEFAULT_IVF_THRESHOLD: u32 = 20_000;

/// Holgura para el prefijo de cifrado al elegir el tamaño de página: el
/// motor descuenta del tamaño físico unos 40 bytes por página cifrada.
const CIPHER_SLACK: u32 = 64;

/// Opciones fijadas al crear una colección. Ninguna cambia después
/// (invariante 3), salvo `ivf_threshold`.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionOpts {
    /// Nombre del modelo de embedding, texto libre que pone griu.
    pub model: String,
    pub dim: u32,
    pub metric: Metric,
    /// Guardar el int8 para re-rankear (§4.2). `false` ocupa ~6× menos y
    /// pierde recall (§4.3).
    pub rerank: bool,
    pub ivf_threshold: u32,
    pub seed: u64,
    /// Indexar también el texto para la búsqueda léxica BM25
    /// ([`search_text`]). Se fija al crear. Cuesta disco (unos 4 bytes por
    /// término distinto de cada fragmento) y tiempo al escribir.
    pub lexical: bool,
    /// Bits por coordenada del código RaBitQ, de 1 a
    /// [`MAX_BITS`](quant::exrabitq::MAX_BITS). Con más de 1, el escaneo
    /// sigue usando el bit alto y los demás afinan la estimación de los
    /// candidatos antes del re-rank (`diseno-vectorial.md` §4.4). Por
    /// defecto, [`default_bits`](quant::exrabitq::default_bits): 3 a
    /// D = 128, 2 a 192 y 256, 1 desde 384. `train` puede subirlos después
    /// ([`TrainOpts::disk_bits`]); los vigentes los da
    /// [`Collection::code_bits`].
    pub code_bits: u8,
}

impl CollectionOpts {
    pub fn new(model: impl Into<String>, dim: u32, metric: Metric) -> Self {
        Self {
            model: model.into(),
            dim,
            metric,
            rerank: true,
            ivf_threshold: DEFAULT_IVF_THRESHOLD,
            seed: DEFAULT_SEED,
            lexical: false,
            code_bits: quant::exrabitq::default_bits(dim as usize),
        }
    }
}

/// Lo que la colección sabe de sí misma, leído de META al abrir.
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub model: String,
    pub dim: u32,
    pub metric: Metric,
    pub rerank: bool,
    pub ivf_threshold: u32,
    pub seed: u64,
    pub lexical: bool,
}

/// Fuente de la que salen los fragmentos de una inserción.
#[derive(Debug, Clone, Copy)]
pub struct SourceRef<'a> {
    /// Ruta o URI del documento. Identifica la fuente dentro de la base.
    pub uri: &'a str,
    /// Hash del contenido indexado, para detectar después que cambió.
    pub content_hash: [u8; 32],
    /// Momento de la indexación, en la unidad que elija quien llama.
    pub indexed_at: u64,
}

/// Un fragmento: su embedding, el texto embebido y su rango de bytes en la
/// fuente.
#[derive(Debug, Clone, Copy)]
pub struct Chunk<'a> {
    pub embedding: &'a [f32],
    pub text: &'a str,
    pub span: (u64, u64),
}

/// Opciones de búsqueda.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchOpts {
    pub k: usize,
    /// Puntuación mínima. `None` usa la de cada base
    /// (`set_default_min_score`); para no aplicar ninguna aunque la base
    /// tenga una, `Some(f32::NEG_INFINITY)`.
    pub min_score: Option<f32>,
    /// Listas IVF a recorrer. `None`: [`ivf::default_nprobe`]. Sin efecto
    /// mientras el índice es plano o de grafo.
    pub nprobe: Option<u32>,
    /// Anchura de la búsqueda en el grafo HNSW: cuántos candidatos se
    /// mantienen al recorrerlo y se puntúan luego con el int8. `None`:
    /// [`graph::DEFAULT_EF`], o [`graph::CONCENTRATED_EF`] si los vectores
    /// están muy concentrados en una dirección (e5). Nunca menos que `k`. Sin efecto sin grafo.
    pub ef: Option<u32>,
}

impl Default for SearchOpts {
    fn default() -> Self {
        Self { k: 8, min_score: None, nprobe: None, ef: None }
    }
}

/// Un resultado. `score` es siempre «mayor es mejor»: el producto escalar
/// (o coseno) para `Dot`/`Cosine`, y `−‖v − q‖²` para `L2`.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// Posición de la base en la lista de [`search`]; 0 en
    /// [`Collection::search`].
    pub base: usize,
    pub id: u64,
    pub score: f32,
    pub uri: String,
    pub chunk: u32,
    pub span: (u64, u64),
    pub text: String,
    pub content_hash: [u8; 32],
    pub indexed_at: u64,
}

/// Contadores de la colección.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub count: u64,
    pub sources: u64,
    /// 0 mientras el índice es plano.
    pub nlist: u32,
    /// `count` en el último `train`; 0 si nunca se entrenó.
    pub n_at_last_train: u64,
    /// Nodos del grafo HNSW; 0 sin grafo. Los vectores insertados después
    /// de construirlo no están en él.
    pub graph_nodes: u64,
}

/// Páginas de caché por base abierta con [`Collection::create`] y
/// [`Collection::open`]. El motor usa 4 por defecto para que una base
/// abierta cueste ~32 KiB; una colección las sube porque la búsqueda lee
/// el int8 y los payloads con `get` sueltos, y con 1.024 páginas la caché
/// sirve la mayoría: a D = 768 y 100.000 vectores, 50 lecturas al
/// almacenamiento por consulta en vez de 122 y 1.199 consultas/s por hilo
/// en vez de 929 (`diseno-vectorial.md` §12). Cuesta 4 MiB por base con
/// páginas de 4 KB (D ≤ 768) y 8 MiB con las de 8 KB. Quien quiera otra
/// cifra la da con `create_with`/`open_with`.
pub const DEFAULT_CACHE_PAGES: usize = 1024;

/// Tamaño de página recomendado para `dim`: la menor potencia de dos ≥ 4 KB
/// con `n + 4 ≤ (página − holgura) / 4`, hasta el máximo del motor (32 KB).
/// Así un int8 cruza el borde de una página de región en como mucho una de
/// cada cuatro lecturas, y el código RaBitQ cabe en línea hasta D ≈ 65.000.
/// Desde el esquema 4 no es un requisito: cualquier página sirve.
pub fn required_page_size(dim: u32) -> u32 {
    let n = quant::padded_dim(dim as usize) as u32;
    let mut p = 4096u32;
    while (p - CIPHER_SLACK) / 4 < quant::int8::encoded_len(n as usize) as u32 && p < crate::MAX_PAGE_SIZE {
        p *= 2;
    }
    p
}

pub struct Collection {
    db: Db,
    info: Info,
    rot: Rotation,
    /// Dónde están los int8, según el esquema.
    store: region::Store,
    /// Hasta cuántos bytes de int8 se cargan en RAM para el re-rank.
    /// Empieza en [`RERANK_RAM_MAX`]; no se guarda en la base.
    rerank_ram_max: AtomicU64,
    /// Centroides y códigos ya leídos, por instantánea. Ver `hot.rs`. En
    /// `Arc` para que el presupuesto de RAM lo alcance (`budget.rs`).
    hot: Arc<hot::Hot>,
    /// El presupuesto de RAM al que se unió la base, si alguno.
    budget: Option<budget::Membership>,
    /// Registros compactos (esquema 6): SOURCE_RANGE en vez de SOURCE_IDS,
    /// y PAYLOAD sin fuente ni fragmento (`records::encode_text`).
    compact: bool,
}

// Claves de META.
const M_SCHEMA: &[u8] = b"schema";
const M_MODEL: &[u8] = b"model";
const M_DIM: &[u8] = b"dim";
const M_METRIC: &[u8] = b"metric";
const M_RERANK: &[u8] = b"rerank";
const M_SEED: &[u8] = b"seed";
const M_IVF_THRESHOLD: &[u8] = b"ivf_threshold";
pub(crate) const M_NEXT_ID: &[u8] = b"next_id";
pub(crate) const M_NEXT_SOURCE: &[u8] = b"next_source";
pub(crate) const M_COUNT: &[u8] = b"count";
pub(crate) const M_SOURCES: &[u8] = b"sources";
pub(crate) const M_NLIST: &[u8] = b"nlist";
pub(crate) const M_N_AT_LAST_TRAIN: &[u8] = b"n_at_last_train";
const M_MIN_SCORE: &[u8] = b"min_score";
const M_PROBE: &[u8] = b"probe";
const M_LEXICAL: &[u8] = b"lexical";
/// Bytes por página de la región plana (esquema 4 con re-rank).
const M_REGION_CAP: &[u8] = b"region_cap";
/// Bits por coordenada del código RaBitQ (esquema 5): un byte, 2 a 4.
const M_CODE_BITS: &[u8] = b"code_bits";

fn metric_byte(m: Metric) -> u8 {
    match m {
        Metric::Cosine => 0,
        Metric::Dot => 1,
        Metric::L2 => 2,
    }
}

fn metric_from(b: u8) -> Result<Metric> {
    match b {
        0 => Ok(Metric::Cosine),
        1 => Ok(Metric::Dot),
        2 => Ok(Metric::L2),
        _ => Err(Error::CorruptRecord { ns: NS_META }),
    }
}

impl Collection {
    /// Crea una colección con las opciones de motor por defecto, el tamaño
    /// de página que pide la dimensión ([`required_page_size`]) y
    /// [`DEFAULT_CACHE_PAGES`] páginas de caché.
    pub fn create(storage: Box<dyn Storage>, opts: CollectionOpts) -> Result<Self> {
        let engine = Options { page_size: required_page_size(opts.dim), cache_pages: DEFAULT_CACHE_PAGES, ..Options::default() };
        Self::create_with(storage, opts, engine)
    }

    /// Crea una colección con opciones de motor explícitas (sincronización,
    /// caché, cifrado).
    pub fn create_with(storage: Box<dyn Storage>, opts: CollectionOpts, engine: Options) -> Result<Self> {
        quant::check_dim(opts.dim as usize)?;
        quant::exrabitq::check_bits(opts.code_bits)?;
        let rot = Rotation::new(opts.dim as usize, opts.seed)?;
        let db = Db::create(storage, engine)?;
        let mut tx = db.begin_write()?;
        // Una página de región por página de overflow, con el tamaño lógico
        // real (el cifrado descuenta su prefijo).
        let cap = crate::tree::overflow_capacity(tx.logical_page_size());
        let store = if opts.rerank {
            region::Store::Region(region::Region::new(quant::int8::encoded_len(rot.padded_dim()), cap)?)
        } else {
            region::Store::None
        };
        tx.put(NS_META, M_SCHEMA, &SCHEMA.to_le_bytes())?;
        if opts.code_bits > 1 {
            tx.put(NS_META, M_CODE_BITS, &[opts.code_bits])?;
        }
        if opts.rerank {
            tx.put(NS_META, M_REGION_CAP, &u32::try_from(cap).map_err(|_| Error::Full)?.to_le_bytes())?;
        }
        tx.put(NS_META, M_MODEL, opts.model.as_bytes())?;
        tx.put(NS_META, M_DIM, &opts.dim.to_le_bytes())?;
        tx.put(NS_META, M_METRIC, &[metric_byte(opts.metric)])?;
        tx.put(NS_META, M_RERANK, &[u8::from(opts.rerank)])?;
        tx.put(NS_META, M_SEED, &opts.seed.to_le_bytes())?;
        tx.put(NS_META, M_IVF_THRESHOLD, &opts.ivf_threshold.to_le_bytes())?;
        tx.put(NS_META, M_NEXT_ID, &0u64.to_le_bytes())?;
        tx.put(NS_META, M_NEXT_SOURCE, &0u32.to_le_bytes())?;
        tx.put(NS_META, M_COUNT, &0u64.to_le_bytes())?;
        tx.put(NS_META, M_SOURCES, &0u64.to_le_bytes())?;
        tx.put(NS_META, M_NLIST, &0u32.to_le_bytes())?;
        tx.put(NS_META, M_N_AT_LAST_TRAIN, &0u64.to_le_bytes())?;
        if opts.lexical {
            tx.put(NS_META, M_LEXICAL, &[1])?;
            tx.put(NS_META, lexical::M_LEX_DOCS, &0u64.to_le_bytes())?;
            tx.put(NS_META, lexical::M_LEX_TOKENS, &0u64.to_le_bytes())?;
        }
        tx.commit()?;
        let info = Info {
            model: opts.model,
            dim: opts.dim,
            metric: opts.metric,
            rerank: opts.rerank,
            ivf_threshold: opts.ivf_threshold,
            seed: opts.seed,
            lexical: opts.lexical,
        };
        Ok(Self { db, info, rot, store, rerank_ram_max: AtomicU64::new(RERANK_RAM_MAX), hot: Arc::default(), budget: None, compact: true })
    }

    /// Abre una colección con las opciones de motor por defecto y
    /// [`DEFAULT_CACHE_PAGES`] páginas de caché.
    pub fn open(storage: Box<dyn Storage>) -> Result<Self> {
        Self::open_with(storage, Options { cache_pages: DEFAULT_CACHE_PAGES, ..Options::default() })
    }

    pub fn open_with(storage: Box<dyn Storage>, engine: Options) -> Result<Self> {
        Self::from_db(Db::open(storage, engine)?)
    }

    /// La colección que guarda `db`, ya abierta.
    fn from_db(db: Db) -> Result<Self> {
        let r = db.begin_read();
        let get = |k: &[u8]| r.get(NS_META, k)?.ok_or(Error::NotACollection);
        let schema = decode_u32(&get(M_SCHEMA)?, NS_META)?;
        if schema > SCHEMA {
            return Err(Error::SchemaTooNew { found: schema, supported: SCHEMA });
        }
        if schema < MIN_SCHEMA {
            return Err(Error::SchemaTooOld { found: schema, supported: MIN_SCHEMA });
        }
        let model = String::from_utf8(get(M_MODEL)?).map_err(|_| Error::CorruptRecord { ns: NS_META })?;
        let dim = decode_u32(&get(M_DIM)?, NS_META)?;
        let metric = metric_from(*get(M_METRIC)?.first().ok_or(Error::CorruptRecord { ns: NS_META })?)?;
        let rerank = match get(M_RERANK)?.as_slice() {
            [0] => false,
            [1] => true,
            _ => return Err(Error::CorruptRecord { ns: NS_META }),
        };
        let seed = decode_u64(&get(M_SEED)?, NS_META)?;
        let ivf_threshold = decode_u32(&get(M_IVF_THRESHOLD)?, NS_META)?;
        // El esquema 3 es exactamente «con índice léxico»; del 4 en
        // adelante lo dicen la marca o su ausencia.
        let lexical = match (schema, r.get(NS_META, M_LEXICAL)?.as_deref()) {
            (2 | 4..=6, None) => false,
            (3..=6, Some([1])) => true,
            _ => return Err(Error::CorruptRecord { ns: NS_META }),
        };
        // El esquema 5 es exactamente «con más de 1 bit», y los anteriores no
        // tienen la marca. En el 6, la marca o su ausencia.
        let bits = meta_code_bits(r.get(NS_META, M_CODE_BITS)?)?;
        if schema < SCHEMA && (bits > 1) != (schema == EXT_SCHEMA) {
            return Err(Error::CorruptRecord { ns: NS_META });
        }
        let rot = Rotation::new(dim as usize, seed)?;
        let len = quant::int8::encoded_len(rot.padded_dim());
        // El esquema 4 es exactamente «con re-rank, en la región plana»; el
        // 5 y el 6 la usan si tienen re-rank.
        let store = match (schema, rerank) {
            (4..=6, true) => region::Store::Region(region::Region::new(len, decode_u32(&get(M_REGION_CAP)?, NS_META)? as usize)?),
            (4, false) => return Err(Error::CorruptRecord { ns: NS_META }),
            (5 | 6, false) => region::Store::None,
            (_, true) => region::Store::Vecs { len },
            (_, false) => region::Store::None,
        };
        drop(r);
        let info = Info { model, dim, metric, rerank, ivf_threshold, seed, lexical };
        let compact = schema == SCHEMA;
        Ok(Self { db, info, rot, store, rerank_ram_max: AtomicU64::new(RERANK_RAM_MAX), hot: Arc::default(), budget: None, compact })
    }

    /// Une la base a un presupuesto de RAM compartido con otras bases
    /// (`budget.rs`). Desde entonces, al terminar cada búsqueda o escritura
    /// en una base del presupuesto, si entre todas retienen más que su
    /// límite se vacían las ociosas menos recientes. Si ya estaba en otro,
    /// lo deja.
    pub fn with_budget(mut self, budget: &Budget) -> Self {
        self.budget = None;
        let held = Arc::new(budget::Held { hot: Arc::clone(&self.hot), pages: self.db.page_cache() });
        self.budget = Some(budget.join(held));
        self
    }

    /// El presupuesto de RAM al que pertenece la base, si alguno.
    pub fn budget(&self) -> Option<&Budget> {
        self.budget.as_ref().map(budget::Membership::budget)
    }

    /// Marca el principio de una operación para el presupuesto, si hay.
    /// Ver `budget::Membership::enter`.
    pub(crate) fn enter_budget(&self, stamp: u64) -> Option<budget::InUse<'_>> {
        self.budget.as_ref().map(|m| m.enter(stamp))
    }

    /// RAM que retiene la base por lo que se ha consultado: el índice en
    /// memoria ([`hot_bytes`](Self::hot_bytes)) más las páginas en caché.
    /// Es lo que cuenta un [`Budget`]. No incluye el coste fijo de tenerla
    /// abierta.
    pub fn ram_bytes(&self) -> usize {
        self.hot.bytes() + self.db.page_cache().bytes()
    }

    /// Suelta el índice en memoria y la caché de páginas. Es lo que hace un
    /// [`Budget`] con las bases que desaloja.
    pub fn drop_caches(&self) {
        self.hot.clear();
        self.db.page_cache().clear();
    }

    /// RAM que ocupa ahora el índice en memoria de esta base: los
    /// centroides y los códigos de las listas que han recorrido las
    /// búsquedas desde el último commit (`hot.rs`). Crece hasta el tamaño
    /// de todos los códigos, ~120 B por vector a D = 768.
    pub fn hot_bytes(&self) -> usize {
        self.hot.bytes()
    }

    /// Suelta el índice en memoria. La siguiente búsqueda lo vuelve a
    /// llenar desde el árbol, lista a lista.
    pub fn drop_hot(&self) {
        self.hot.clear();
    }

    /// Cambia hasta cuántos bytes de int8 se cargan enteros en RAM para el
    /// re-rank (por defecto [`RERANK_RAM_MAX`]). Por encima, cada candidato
    /// se lee del almacenamiento. Suelta el índice en memoria, para que la
    /// siguiente búsqueda decida con el valor nuevo. Solo dura mientras la
    /// base esté abierta.
    pub fn set_rerank_ram_max(&self, bytes: u64) {
        self.rerank_ram_max.store(bytes, Ordering::Relaxed);
        self.hot.clear();
    }

    pub(crate) fn rerank_ram_max(&self) -> u64 {
        self.rerank_ram_max.load(Ordering::Relaxed)
    }

    pub fn info(&self) -> &Info {
        &self.info
    }

    /// Bits por coordenada de los códigos RaBitQ vigentes: los de
    /// [`CollectionOpts::code_bits`], o los que puso `train` al subirlos
    /// ([`TrainOpts::disk_bits`]).
    pub fn code_bits(&self) -> Result<u8> {
        meta_code_bits(self.db.begin_read().get(NS_META, M_CODE_BITS)?)
    }

    /// El motor de debajo, para que quien integra guarde sus propios datos
    /// en los espacios `0x40..=0x7F`, que la colección no toca.
    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn stats(&self) -> Result<Stats> {
        let r = self.db.begin_read();
        let count = meta_u64(r.get(NS_META, M_COUNT)?)?;
        let sources = meta_u64(r.get(NS_META, M_SOURCES)?)?;
        let nlist = meta_u32(r.get(NS_META, M_NLIST)?)?;
        let n_at_last_train = meta_u64(r.get(NS_META, M_N_AT_LAST_TRAIN)?)?;
        let graph_nodes = graph::meta(&r)?.map_or(0, |m| m.nodes);
        Ok(Stats { count, sources, nlist, n_at_last_train, graph_nodes })
    }

    /// ¿Conviene llamar a [`train`](Self::train)? Sí cuando el índice es
    /// plano y `count` alcanzó `ivf_threshold`, o cuando ya hay IVF y
    /// `count` se ha duplicado desde el último entrenamiento. Con grafo,
    /// cuando los insertados después de construirlo, que se buscan en
    /// plano, llegan a `ivf_threshold`, o `count` se ha duplicado. Es un
    /// consejo: kioku no entrena por su cuenta (§5.4).
    pub fn train_advised(&self) -> Result<bool> {
        let s = self.stats()?;
        let r = self.db.begin_read();
        if let Some(m) = graph::meta(&r)? {
            let next_id = meta_u64(r.get(NS_META, M_NEXT_ID)?)?;
            let since = next_id.saturating_sub(m.watermark);
            return Ok(since >= u64::from(self.info.ivf_threshold) || s.count >= 2 * s.n_at_last_train.max(1));
        }
        drop(r);
        Ok(self.info.rerank
            && if s.nlist == 0 {
                s.count >= u64::from(self.info.ivf_threshold)
            } else {
                s.count >= 2 * s.n_at_last_train.max(1)
            })
    }

    /// Número de vectores en cada lista IVF (una sola, la 0, si el índice es
    /// plano). Recorre las claves de CODES: O(n).
    pub fn list_sizes(&self) -> Result<Vec<u64>> {
        let r = self.db.begin_read();
        let nlist = meta_u32(r.get(NS_META, M_NLIST)?)?.max(1);
        let mut sizes = vec![0u64; nlist as usize];
        let mut cur = r.scan(NS_CODES, &[], &upper(10))?;
        while let Some((k, _)) = cur.next()? {
            let (l, _) = parse_code_key(&k)?;
            *sizes.get_mut(usize::from(l)).ok_or(Error::CorruptRecord { ns: NS_CODES })? += 1;
        }
        Ok(sizes)
    }

    /// Puntuación mínima por defecto de esta base, la que aplica una
    /// búsqueda con `SearchOpts::min_score = None`. Depende del modelo: la
    /// fija griu tras calibrar, kioku no la adivina.
    pub fn set_default_min_score(&self, score: Option<f32>) -> Result<()> {
        let mut tx = self.db.begin_write()?;
        match score {
            Some(s) => tx.put(NS_META, M_MIN_SCORE, &s.to_le_bytes())?,
            None => {
                tx.delete(NS_META, M_MIN_SCORE)?;
            }
        }
        tx.commit()
    }

    pub fn default_min_score(&self) -> Result<Option<f32>> {
        let r = self.db.begin_read();
        match r.get(NS_META, M_MIN_SCORE)? {
            None => Ok(None),
            Some(v) => {
                let a: [u8; 4] = v.as_slice().try_into().map_err(|_| Error::CorruptRecord { ns: NS_META })?;
                Ok(Some(f32::from_le_bytes(a)))
            }
        }
    }

    /// Guarda el embedding de un texto canónico (§6), para detectar después
    /// que el modelo con el mismo nombre ya no produce los mismos vectores.
    pub fn set_probe(&self, embedding: &[f32]) -> Result<()> {
        let v = self.prepare(embedding)?;
        let bytes = quant::int8::encode(&v, v.len())?;
        let mut tx = self.db.begin_write()?;
        tx.put(NS_META, M_PROBE, &bytes)?;
        tx.commit()
    }

    /// Coseno entre el probe guardado y `embedding` (el mismo texto
    /// canónico, embebido ahora). `None` si no hay probe. Cerca de 1, el
    /// modelo es el mismo; qué umbral aceptar lo decide quien llama.
    pub fn probe_similarity(&self, embedding: &[f32]) -> Result<Option<f32>> {
        let r = self.db.begin_read();
        let Some(bytes) = r.get(NS_META, M_PROBE)? else {
            return Ok(None);
        };
        let q = self.prepare(embedding)?;
        let stored = quant::int8::Int8::parse(&bytes, q.len())?;
        let num = stored.dot(&q);
        let den = quant::fmath::sqrt(stored.norm_sq()) * quant::fmath::sqrt(quant::dot(&q, &q));
        Ok(Some(if den > 0.0 { num / den } else { 0.0 }))
    }

    /// Valida, normaliza si la métrica es coseno y rota: el vector tal como
    /// vive en la colección (longitud `padded_dim`).
    pub(crate) fn prepare(&self, v: &[f32]) -> Result<Vec<f32>> {
        quant::check_vector(v, self.info.dim as usize)?;
        if self.info.metric == Metric::Cosine {
            let mut n = v.to_vec();
            if !quant::normalize(&mut n) {
                return Err(Error::ZeroVector);
            }
            self.rot.apply_vec(&n)
        } else {
            self.rot.apply_vec(v)
        }
    }

    pub(crate) fn padded(&self) -> usize {
        self.rot.padded_dim()
    }

    /// Bytes int8 por vector en VECS: 0 sin re-rank.
    pub(crate) fn int8_len(&self) -> usize {
        if self.info.rerank { quant::int8::encoded_len(self.padded()) } else { 0 }
    }
}

pub(crate) fn meta_u64(v: Option<Vec<u8>>) -> Result<u64> {
    decode_u64(&v.ok_or(Error::NotACollection)?, NS_META)
}

pub(crate) fn meta_u32(v: Option<Vec<u8>>) -> Result<u32> {
    decode_u32(&v.ok_or(Error::NotACollection)?, NS_META)
}

/// Bits del código RaBitQ según `M_CODE_BITS` de una instantánea: sin la
/// clave, 1 (esquemas 2 a 4); con ella, de 2 a `MAX_BITS`. Se leen por
/// transacción, no de `Info`, porque `train` puede subirlos y la búsqueda
/// debe parsear los códigos con los bits de su misma instantánea.
pub(crate) fn meta_code_bits(v: Option<Vec<u8>>) -> Result<u8> {
    match v.as_deref() {
        None => Ok(1),
        Some(&[b]) if b > 1 && quant::exrabitq::check_bits(b).is_ok() => Ok(b),
        _ => Err(Error::CorruptRecord { ns: NS_META }),
    }
}
