//! `Collection::compact_into`: copia la base a un almacenamiento nuevo sin
//! las páginas libres que deja la copia al escribir.
//!
//! El motor no compacta en línea (`docs/arquitectura.md`): `reclaim_tail`
//! solo recorta páginas libres al final del fichero. `train` reescribe CODES
//! y LISTS enteros, y las páginas viejas quedan libres en medio, ~75 B por
//! vector a D = 384 que solo se reutilizan si la base vuelve a crecer. Copiar
//! en orden de clave a una base vacía deja cada espacio de claves en hojas
//! llenas, una tras otra. Solo queda libre la raíz vacía que escribe
//! `Db::create` y que la copia sustituye: una página.
//!
//! `Collection::compact_file` hace lo mismo sobre un fichero y lo sustituye
//! por la copia de forma atómica.

use std::vec::Vec;

use super::records::*;
use super::region::{Region, Store};
use super::{Collection, M_REGION_CAP};
use crate::tx::{Db, Options};
use crate::{Error, Result, Storage};

/// Primer espacio de claves que no es de usuario (`index::INDEX_NS_BASE`).
const USER_END: u8 = 0x80;

/// Bytes de int8 que se juntan antes de escribirlos en la región nueva.
const BATCH: usize = 4 << 20;

impl Collection {
    /// Copia la base, tal como está en una instantánea, a `storage`, que debe
    /// estar vacío, y la devuelve abierta. La copia no tiene más página libre
    /// que la raíz vacía de la base recién creada: es lo que recupera las que
    /// deja [`train`](Self::train). La base de origen no cambia, y las
    /// escrituras que se le hagan mientras tanto no pasan a la copia.
    ///
    /// Copia todos los espacios de usuario, también los `0x40..=0x7F` de
    /// quien integra. `engine` puede cambiar el tamaño de página o el cifrado:
    /// la región plana se reparte en páginas de la capacidad nueva. Falla con
    /// `CatalogInUse` si la base tiene catálogo (índices de inro o espacios
    /// reclamados por otra capa), que la copia no sabe rehacer.
    ///
    /// Sustituir el fichero de origen por la copia es cosa de quien llama:
    /// cerrar la base, renombrar y volver a abrir. Mientras tanto ocupan las
    /// dos.
    pub fn compact_into(&self, storage: Box<dyn Storage>, engine: Options) -> Result<Collection> {
        let r = self.db.begin_read();
        // El catálogo vive bajo `CATALOG_NS` en el árbol normal, con claves
        // de uno o dos bytes. Una colección nunca escribe ahí.
        if r.scan(crate::index::CATALOG_NS, &[], &[0xff; 3])?.next()?.is_some() {
            return Err(Error::CatalogInUse);
        }
        let db = Db::create(storage, engine)?;
        let mut tx = db.begin_write()?;
        let to = alloc::vec![0xff; crate::header::MAX_PAGE_SIZE as usize];
        for ns in 1..USER_END {
            if ns == NS_REGION {
                continue;
            }
            let mut cur = r.scan(ns, &[], &to)?;
            while let Some((k, v)) = cur.next()? {
                tx.put(ns, &k, &v)?;
            }
        }
        if let Store::Region(src) = self.store {
            let cap = crate::tree::overflow_capacity(tx.logical_page_size());
            let dst = Region::new(self.int8_len(), cap)?;
            let mut run: (u64, Vec<Vec<u8>>) = (0, Vec::new());
            let flush = |tx: &mut crate::tx::WriteTxn<'_>, run: &mut (u64, Vec<Vec<u8>>)| -> Result<()> {
                let refs: Vec<&[u8]> = run.1.iter().map(Vec::as_slice).collect();
                dst.append(tx, run.0, &refs)?;
                run.1.clear();
                Ok(())
            };
            // Los vivos en orden, en tramos de ids seguidos: así cada página
            // nueva se escribe una vez y no se crea ninguna sin vivos.
            src.for_each(&r, 0, |id, v| {
                if !run.1.is_empty() && (id != run.0 + run.1.len() as u64 || run.1.len() * v.len() >= BATCH) {
                    flush(&mut tx, &mut run)?;
                }
                if run.1.is_empty() {
                    run.0 = id;
                }
                run.1.push(v.to_vec());
                Ok(())
            })?;
            flush(&mut tx, &mut run)?;
            tx.put(NS_META, M_REGION_CAP, &u32::try_from(cap).map_err(|_| Error::Full)?.to_le_bytes())?;
        }
        super::graph::restamp(&mut tx)?;
        tx.commit()?;
        drop(r);
        Collection::from_db(db)
    }
}

/// Sufijo del fichero temporal de [`Collection::compact_file`], junto a la
/// base.
#[cfg(feature = "std")]
pub const COMPACT_SUFFIX: &str = ".compacting";

#[cfg(feature = "std")]
impl Collection {
    /// Compacta la base del fichero `path` en su sitio y la devuelve abierta:
    /// [`compact_into`](Self::compact_into) a un temporal junto a ella, que
    /// sustituye a la original con un renombrado atómico. Tras un corte en
    /// cualquier punto, en `path` queda la base vieja entera o la copia
    /// entera, nunca una a medias.
    ///
    /// La base no puede estar abierta: en este proceso `FileStorage` lo
    /// impide (`AlreadyOpen`), pero otro proceso que la tenga abierta
    /// seguiría escribiendo en el fichero viejo, ya sin nombre, y perdería
    /// esas escrituras. `engine` es con lo que se abre (cifrado, caché); la
    /// copia conserva su página y su cifrado. Para cambiarlos está
    /// `compact_into`.
    ///
    /// El temporal es `path` más [`COMPACT_SUFFIX`]. Si existe de antes, es
    /// el resto de una llamada que se cortó y se borra. Si la copia falla,
    /// también se borra y `path` no cambia. Mientras dura, ocupan las dos.
    pub fn compact_file(path: &std::path::Path, engine: Options) -> Result<Collection> {
        use crate::storage::{map_io, FileStorage};
        use std::sync::Arc;

        // La ruta real: renombrar sobre un enlace simbólico lo sustituiría
        // a él, no a la base.
        let path = path.canonicalize().map_err(map_io)?;
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(Error::Io(crate::IoError::NotFound));
        };
        let mut tmp_name = name.to_os_string();
        tmp_name.push(COMPACT_SUFFIX);
        let tmp = dir.join(tmp_name);

        let src = Collection::open_with(Box::new(FileStorage::open(&path)?), engine)?;
        let page_size = src.db.begin_write()?.page_size();
        match std::fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(map_io(e)),
        }
        let copied = (|| {
            let out = Arc::new(FileStorage::open(&tmp)?);
            drop(src.compact_into(Box::new(Arc::clone(&out)), Options { page_size, ..engine })?);
            // Con `Sync::Never` el commit no llega a disco: antes de que el
            // temporal sustituya a la base, tiene que estar entero.
            out.sync()
        })();
        drop(src);
        if let Err(e) = copied {
            // El error que importa es el de la copia. Si el temporal tampoco
            // se puede borrar, lo borra la próxima llamada, antes de copiar.
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        std::fs::rename(&tmp, &path).map_err(map_io)?;
        // El renombrado vive en el directorio: sin su `fsync`, un corte
        // puede devolver el nombre a la base vieja. En Windows no hay
        // `fsync` de directorio: el renombrado es atómico, pero un corte
        // justo después puede devolver la base vieja, que sigue entera.
        #[cfg(unix)]
        std::fs::File::open(dir).and_then(|d| d.sync_all()).map_err(map_io)?;
        Collection::open_with(Box::new(FileStorage::open(&path)?), engine)
    }
}
