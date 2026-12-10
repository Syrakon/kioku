//! # kioku
//!
//! Minimum-footprint embedded vector database engine, in pure Rust.
//!
//! kioku is a fork of the inro key-value engine, turned into a store for
//! embeddings and the text they were computed from. It keeps inro's single
//! dominant criterion — the smallest possible consumption of disk, RAM and
//! CPU — and targets many small databases open at once, one per project or
//! topic, each holding up to about a hundred thousand vectors.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod error;
pub(crate) mod crc32;
pub(crate) mod varint;
pub mod storage;
// Tipos y constantes de cifrado por página (tarea 17). Se declara SIN
// `#[cfg(feature = "std")]` ni `#[cfg(feature = "encryption")]`, a
// diferencia de `pager`/`tx`/`tree` más abajo: `meta.rs` necesita
// `crypto::WRAPPED_KEY_LEN` incluso en una compilación `no_std` sin
// cifrado, porque es parte del formato de fichero puro (bytes 40..100 de
// cada meta-ranura), igual que `header`/`page`. Dentro del propio módulo,
// solo lo que de verdad toca `chacha20poly1305`/`aes-gcm` — `seal`, `open`,
// `wrap_key`, `unwrap_key`, `generate_data_key` — está tras
// `#[cfg(feature = "encryption")]`; los tipos (`Algorithm`, `Encryption`) y
// las constantes de tamaño no dependen de ninguna de las dos.
pub(crate) mod crypto;
// `header`, `meta` y `page` son el formato de fichero puro — estructuras y
// funciones sobre `&[u8]`, sin `std::sync`/`std::fs` — deliberadamente
// utilizables sin la parte `std` del motor (`tx`/`tree`/`pager`/`freelist`,
// más abajo), a diferencia de esos cuatro. Por eso NO se tocan en la ronda 3
// de revisión de la tarea 16, aunque el mismo razonamiento que reduce el
// resto del API a `Db`/`WriteTxn`/`ReadTxn` se aplique a primera vista:
// hacerlos `pub(crate)` sí se probó, y `cargo build --no-default-features`
// pasó de cero avisos a treinta — sin `tx`/`tree` (que son su único
// consumidor interno, y están tras `#[cfg(feature = "std")]`) esas
// estructuras dejan de tener NINGÚN llamador dentro del crate en una
// compilación `no_std`, y el análisis de código muerto las señala en
// cascada hasta `crc32`/`varint`. Mantenerlos como el resto del crate
// (`pub mod`, exactamente como ya estaban) preserva ese uso — sí
// intencional, no un descuido — sin reabrir ninguna vía de escritura: nada
// de lo que hay aquí dentro deja tocar un `Db` vivo, porque para eso hacen
// falta `WriteTxn::write_page`/`alloc`/`set_root`, que sí quedan cerrados
// más abajo. `MIN_PAGE_SIZE`/`MAX_PAGE_SIZE` de `header` se reexportan
// sueltas más abajo por comodidad: es el único sitio donde se puede
// consultar el rango válido de `Options::page_size` sin adivinarlo a base
// de `Db::create` fallando con `BadFormat`.
pub mod header;
pub mod meta;
pub mod page;
#[cfg(feature = "std")]
pub(crate) mod pager;
#[cfg(feature = "std")]
pub(crate) mod freelist;
// `tx` se queda `pub(crate)` por la misma razón: `WriteTxn`/`ReadTxn` viven
// aquí, pero el módulo en sí no debe ser navegable desde fuera del crate —
// solo los tipos que de verdad forman el API público, reexportados sueltos
// más abajo. La diferencia entre "el tipo es público" y "el módulo que lo
// define es público" es exactamente lo que cierra este hallazgo: antes,
// `pub mod tx` hacía navegable `kioku::tx::WriteTxn::write_page` aunque nadie
// lo pensara como parte del API — ahora ese camino no existe, solo
// `kioku::WriteTxn` con los métodos que de verdad pertenecen al contrato.
#[cfg(feature = "std")]
pub(crate) mod tx;
// Envoltorio post-cuántico de la clave de datos (feature `pq`). Público:
// `PublicKey`, `SecretKey` y el trait `Decapsulator` son el API con el que se
// crean y se abren las bases con destinatarios.
#[cfg(feature = "pq")]
pub mod pq;
// `tree` es el árbol crudo: `put`/`delete`/`delete_range`/`get` aquí no
// saben nada de índices ni de espacios de claves con significado — son las
// funciones que `WriteTxn::put`/`delete`/`delete_range` envuelven
// precisamente para mantener el índice a la vez que el dato (tarea 16).
// Antes de esta ronda, `pub mod tree` las dejaba llamables directamente
// desde fuera del crate con una clave `[ns] ++ pk` construida a mano,
// saltándose el envoltorio entero y dejando el índice divergiendo en
// silencio — la revisión lo demostró así. `pub(crate)` cierra ese camino
// por construcción: ningún `pub fn` de dentro de `tree` es alcanzable desde
// fuera del crate mientras el propio módulo no lo sea, sin tener que
// auditar cada función una a una (mismo patrón que ya usan `crc32`/
// `varint` en este fichero).
//
// `Cursor` es la única excepción: `ReadTxn::scan` lo devuelve, así que
// tiene que poder nombrarse desde fuera aunque el módulo que lo define no
// sea navegable — se reexporta suelto más abajo. Su constructor
// (`Cursor::new`) se queda `pub(crate)` en `tree.rs`: la única forma
// sancionada de conseguir un `Cursor` es `ReadTxn::scan`, que ya fija su
// `root` al de la transacción — un constructor público habría dejado
// reconstruir uno con un `root` arbitrario, otro camino para leer el árbol
// sin pasar por `Db`.
#[cfg(feature = "std")]
pub(crate) mod tree;
#[cfg(feature = "std")]
pub mod index;
// Cuantización de vectores (fase 1 de `docs/diseno-vectorial.md`):
// rotación estructurada, RaBitQ de 1 bit e int8. Sin `#[cfg(feature =
// "std")]`, como el formato de página: es `alloc` a secas, sin estado
// residente más allá de una semilla, y un integrador `no_std` la puede usar
// sin `Db`.
pub mod quant;
// Colección vectorial sobre `Db` (fase 2 de `docs/diseno-vectorial.md`).
// Necesita `Db`, y por tanto `std`.
#[cfg(feature = "std")]
pub mod collection;
// Desglose de la búsqueda por fases (fase 5). Público solo con la feature
// `profile`; sin ella, la búsqueda usa sus versiones vacías.
#[cfg(feature = "profile")]
pub mod profile;
#[cfg(all(feature = "std", not(feature = "profile")))]
pub(crate) mod profile;
// Esquema tipado y lenguaje de consulta sobre el núcleo clave-valor
// (`docs/ojime.md`). Tras su propia feature, apagada por defecto.
#[cfg(feature = "ojime")]
pub mod ojime;

pub use error::{CorruptKind, Error, IoError, Result};
#[cfg(feature = "std")]
pub use collection::{search, search_hybrid, search_text, Budget, Chunk, Collection, CollectionOpts, Hit, HybridOpts, IndexKind, SearchOpts, SourceRef, TrainOpts, TrainReport};
pub use quant::Metric;
pub use storage::Storage;
pub use header::{MAX_PAGE_SIZE, MIN_PAGE_SIZE};
#[cfg(feature = "std")]
pub use tx::{Db, Options, ReadTxn, Sync, WriteTxn};
#[cfg(feature = "std")]
pub use index::IndexDef;
#[cfg(feature = "std")]
pub use tree::Cursor;
// Solo bajo `encryption`, a diferencia del resto de reexportaciones de
// arriba: `Algorithm`/`Encryption` son datos inertes sin esta feature (ver
// el comentario de `crypto` más arriba), pero dejarlos alcanzables como
// `kioku::Encryption` de todos modos invitaría a construir un
// `Options { encryption: Some(...), .. }` que `Db::create`/`open` van a
// rechazar en tiempo de ejecución (`Error::BadFormat`, ver `tx.rs`) en vez
// de en tiempo de compilación. Gatearlo aquí convierte ese error en "no
// existe el tipo `Encryption`" al compilar, que es antes y más claro.
//
// **`NonceStream` y `seal`/`open` son el API de cifrado para `no_std`**, y
// por eso se reexportan aquí y no solo dentro del crate: bajo `no_std` no
// existe `Db` (pide `std`), así que quien integre su propio almacenamiento
// necesita poder sellar y descifrar páginas por su cuenta. Ese llamante
// aporta los 16 bytes de prefijo aleatorio de la sesión
// (`NonceStream::from_prefix`) igual que ya aporta la clave de datos, por
// la misma razón: sin sistema operativo no hay fuente de entropía portable.
// Bajo `std` no hace falta — `Db::create`/`Db::open` sortean el prefijo
// ellos mismos de `/dev/urandom`, una vez por apertura — pero el tipo se
// exporta igual en los dos builds: es el mismo contrato, y no hay forma de
// sellar sin él (`seal` toma `&mut NonceStream`, ver `crypto.rs`).
#[cfg(feature = "encryption")]
pub use crypto::{
    open as open_page, seal as seal_page, Algorithm, Encryption, NonceStream, CIPHER_PREFIX,
    NONCE_PREFIX_LEN,
};

/// Número de página. El fichero direcciona 2^32 páginas: 2 TB con páginas de
/// 512 bytes, 16 TB con páginas de 4 KB.
pub type PageNo = u32;

/// Identificador de transacción. Monótono y nunca reutilizado: de él depende
/// la unicidad del nonce de cifrado (tarea 18).
pub type TxnId = u64;
