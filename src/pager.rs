use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::{Mutex, MutexGuard, RwLock};

use crate::crypto::Encryption;
use crate::header::Geometry;
use crate::page::ValidPage;
use crate::{PageNo, Result, Storage};

/// Hueco de la caché. `prev` y `next` enlazan los huecos ocupados en orden
/// de uso, del más reciente al menos reciente; son índices en
/// `Cache::slots`, con `NIL` como fin de lista. Índices y no punteros: la
/// lista doblemente enlazada queda en código seguro, y un hueco liberado se
/// reutiliza sin que la memoria de la caché pase nunca de `budget` huecos.
///
/// Guarda una página YA VALIDADA, no los bytes crudos. Ver el comentario de
/// `Pager::read` para el argumento entero: qué se amortiza con eso, y por
/// qué la invalidación no cambia ni una línea al hacerlo.
struct Slot {
    page_no: PageNo,
    page: ValidPage,
    prev: u32,
    next: u32,
}

/// Fin de lista en `Slot::prev`/`Slot::next` y en `Cache::head`/`tail`.
const NIL: u32 = u32::MAX;

/// Hash de un número de página para el mapa de la caché: una multiplicación
/// por la constante de Fibonacci de 64 bits. SipHash, el de `HashMap` por
/// defecto, cuesta varias veces más por búsqueda y protege contra un
/// adversario que elige las claves para provocar colisiones; aquí las claves
/// son números de página, y lo peor que consigue un fichero hecho para
/// colisionar es una caché más lenta, nunca una respuesta equivocada ni más
/// memoria que `budget` entradas.
#[derive(Default)]
struct PageHasher(u64);

impl core::hash::Hasher for PageHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u32(&mut self, n: u32) {
        self.0 = u64::from(n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

type PageMap = HashMap<PageNo, u32, BuildHasherDefault<PageHasher>>;

/// Lectura y escritura de páginas con una caché de tamaño fijo.
///
/// El presupuesto es en páginas, no en bytes, y no crece nunca: es la garantía
/// de RAM acotada por base abierta. Es un techo, no una reserva: la caché
/// ocupa lo que se ha leído. Con `cache_pages = 0` cada lectura va al
/// medio de almacenamiento y se delega el cacheo al sistema operativo.
pub struct Pager {
    storage: Box<dyn Storage>,
    /// `RwLock`, no un campo plano (tarea 18): la reubicación de la meta B
    /// necesita cambiarlo en caliente (`set_geometry`, más abajo) desde
    /// `WriteTxn`, que solo tiene `&Db` — nunca `&mut` — así que la mutación
    /// tiene que vivir detrás de una interior. `Geometry` es `Copy` de 48
    /// bytes: se lee una vez por operación (`geometry()` devuelve una copia,
    /// no una referencia) y el coste de esa copia es irrelevante frente a
    /// una lectura de página.
    geometry: RwLock<Geometry>,
    /// `geometry().page_size`, que no cambia nunca (ver `set_geometry`),
    /// copiado aquí para que una lectura no tome el `RwLock` de la
    /// geometría: con varios hilos leyendo a la vez, hasta un cerrojo de
    /// lectura hace rebotar su línea de caché entre núcleos.
    pub(crate) page_size: u32,
    /// La caché, partida en [`Shards`]. En `Arc` para que [`PageCache`] la
    /// alcance desde fuera del `Db`: el presupuesto de RAM entre bases
    /// (`collection::budget`) vacía la caché de una base ociosa sin pasar
    /// por ella.
    cache: Arc<Shards>,
    /// Páginas escritas por la transacción en curso y todavía NO en el medio.
    ///
    /// Vive aquí y no en `WriteTxn` porque aquí es donde pasa toda lectura:
    /// el árbol lee por `WriteTxn::read_page`, pero la lista de libres, el
    /// catálogo y los índices leen por el pager directamente. Con el buffer
    /// en la transacción, esos tres caminos leían del fichero páginas que
    /// todavía estaban en RAM y se llevaban un `UnexpectedEof` —el fichero
    /// aún no ha crecido hasta ellas—. 186 pruebas lo dijeron a la primera.
    ///
    /// **No las ve ningún lector**, y no por cortesía: el copy-on-write
    /// escribe siempre en páginas NUEVAS, así que ninguna meta confirmada
    /// referencia una página pendiente. Un lector con un snapshot antiguo no
    /// tiene forma de nombrarlas.
    pending: Mutex<alloc::collections::BTreeMap<PageNo, Arc<[u8]>>>,
    /// Si `pending` puede tener algo. Lo pone `stage` y lo quitan
    /// `take_pending` y `drop_pending`, siempre con el cerrojo de `pending`
    /// tomado. `read` lo mira antes de tomar ese cerrojo: sin transacción
    /// de escritura en curso, que es lo normal en una búsqueda, la lectura
    /// no toca el `Mutex` de `pending`, que era uno más compartido por
    /// todos los hilos.
    ///
    /// Un `false` leído aquí solo puede saltarse páginas que este hilo no
    /// necesita: las aparcadas solo las nombra la transacción que las
    /// aparcó (ver el comentario de `pending`), y esa transacción las
    /// aparcó antes, en su mismo hilo, así que ve su propio `true`.
    staged: AtomicBool,
    /// Número de llamadas a `read` desde la creación del `Pager`. Cuenta
    /// TODA llamada, acierto de caché o no: lo que la tarea 15 necesita
    /// medir es cuántas veces el código del árbol PIDE una página durante
    /// un recorrido (el coste que `delete_range` promete mantener
    /// proporcional a las páginas internas), no cuántas de esas peticiones
    /// tuvieron que llegar de verdad al medio de almacenamiento — eso ya lo
    /// mide `MemStorage::read_count`, a una capa de distancia, y con otro
    /// propósito (el coste de `Db::open` en `tx.rs`).
    ///
    /// Repartido por shards (`Shard::reads`) y sumado en `pages_read`: un
    /// contador único era otra línea de caché que todos los hilos escribían
    /// en cada lectura.
    /// Cifrado por página activo, si la base se abrió con una clave de datos
    /// ya desenvuelta (tarea 17). Existe siempre — no solo bajo la feature
    /// `encryption` — porque `Encryption` en sí es un tipo simple sin
    /// dependencia de `chacha20poly1305`/`aes-gcm` (ver `crypto.rs`); lo que
    /// SÍ está tras esa feature es la capacidad de hacer algo útil con él
    /// (`seal_and_write`/`decrypt`, más abajo). Se fija después de `new`,
    /// no en el constructor: la clave de datos no se conoce hasta leer (o
    /// generar) la meta, y la meta se lee/escribe A TRAVÉS de este mismo
    /// `Pager` en `Db::open`/`Db::create` — ver `with_encryption`.
    encryption: Option<Encryption>,
}

/// La caché propiamente dicha. Dos invariantes, desde la 0.5.1 (ver
/// `docs/invariantes.md` §16):
///
/// 1. **Nunca dos entradas para el mismo `page_no`.** `fill` lo comprueba
///    antes de añadir, bajo el mismo cerrojo.
/// 2. **Ninguna entrada es más vieja que la última escritura de su página.**
///    `invalidate` sube `epoch` en cada escritura; un relleno que empezó
///    (`lookup` que falló) antes de esa subida no entra.
///
/// Búsqueda, relleno y desalojo son O(1): un mapa de número de página a
/// hueco y una lista doblemente enlazada en orden de uso, que da la víctima
/// LRU exacta en la cola. Antes era un `Vec` recorrido entero en cada
/// búsqueda y en cada desalojo: con 1.024 páginas, cada acierto costaba más
/// que lo que ahorraba (`docs/diseno-vectorial.md` §12).
struct Cache {
    map: PageMap,
    slots: Vec<Slot>,
    /// Huecos de `slots` que una invalidación dejó libres, para reutilizar.
    free: Vec<u32>,
    /// Hueco usado más recientemente, o `NIL` si la caché está vacía.
    head: u32,
    /// Hueco usado menos recientemente: la próxima víctima.
    tail: u32,
    budget: usize,
    /// Contador de invalidaciones: sube con cada `Pager::write` y cada
    /// `Pager::truncate`. Un fallo de caché anota el valor que vio al
    /// fallar, y su relleno solo entra si nadie lo ha movido mientras tanto
    /// — ver `fill`.
    ///
    /// Es uno global y no uno por página a propósito: por página haría
    /// falta recordar páginas que YA NO están en la caché (justo las que una
    /// escritura acaba de echar), es decir, un mapa que crece sin tope en
    /// un motor cuya caché promete RAM constante. El precio del global es
    /// que un lector que falla mientras el escritor vuelca su commit no deja
    /// su página cacheada: la devuelve igual, solo que la próxima lectura
    /// vuelve al medio. Medido en el informe de la 0.5.1: sin efecto
    /// visible.
    epoch: u64,
}

impl Pager {
    pub fn new(storage: Box<dyn Storage>, geometry: Geometry, cache_pages: usize) -> Self {
        Self {
            storage,
            page_size: geometry.page_size,
            geometry: RwLock::new(geometry),
            pending: Mutex::new(Default::default()),
            staged: AtomicBool::new(false),
            cache: Arc::new(Shards::new(cache_pages)),
            encryption: None,
        }
    }

    /// Activa el cifrado por página con la clave de datos ya desenvuelta.
    /// Separado de `new` a propósito (ver el comentario del campo
    /// `encryption`): no rompe ninguna de las llamadas existentes a
    /// `Pager::new` (pruebas de este módulo y de `freelist.rs` incluidas),
    /// que siguen construyendo un `Pager` sin cifrar sin cambiar una línea.
    pub fn with_encryption(mut self, encryption: Option<Encryption>) -> Self {
        self.encryption = encryption;
        self
    }

    /// Copia de la geometría actual. Antes de la tarea 18 devolvía `&Geometry`
    /// — la geometría era fija desde `Pager::new` hasta el `Drop`, así que una
    /// referencia prestada del campo era válida durante toda la vida del
    /// `Pager`. Ya no: la reubicación de la meta B (`set_geometry`, más abajo)
    /// puede cambiarla en caliente, así que una referencia prestada dejaría
    /// de reflejar la geometría vigente en cuanto esa mutación ocurriera. Una
    /// copia no tiene ese problema.
    pub fn geometry(&self) -> Geometry {
        *self.geometry.read().unwrap()
    }

    /// Bytes útiles de una página lógica: lo que `PageBuilder` y todo lo que
    /// construye páginas (`tree.rs`, `freelist.rs`) debe usar en vez de
    /// `geometry().page_size`. Con cifrado, CUARENTA menos: veinticuatro de
    /// nonce en claro y dieciséis de tag (`crypto::CIPHER_PREFIX`). Sin
    /// cifrado, coincide con el tamaño físico.
    ///
    /// Eran veinticuatro menos (8 de contador + 16 de tag) hasta el cambio
    /// a nonces aleatorios: el nonce ya no se deriva de `página ||
    /// contador`, se almacena entero, así que la página lógica encoge otros
    /// 16 bytes. Con páginas de 512 B eso deja 472 útiles (antes 488) y con
    /// 4096 B deja 4056 (antes 4072).
    ///
    /// No depende del algoritmo, a propósito: el campo de nonce mide 24 B
    /// para los dos, aunque AES-256-GCM-SIV solo use 12 — ver
    /// `crypto::STORED_NONCE_LEN` para por qué el tamaño de página lógica
    /// no puede depender de un dato que el fichero no contiene.
    pub fn logical_page_size(&self) -> u32 {
        match &self.encryption {
            Some(_) => self.page_size - crate::crypto::CIPHER_PREFIX as u32,
            None => self.page_size,
        }
    }

    /// Si esta base tiene cifrado por página activo. La usa `Db::create`/
    /// `Db::open` (`tx.rs`) para decidir si esta apertura necesita sortear
    /// un prefijo de nonce (`crypto::NonceStream`) o si puede prescindir de
    /// él por completo: sin cifrado no se sella ninguna página, así que una
    /// base sin cifrar no paga ni la lectura de `/dev/urandom` ni el estado
    /// del contador.
    pub fn is_encrypted(&self) -> bool {
        self.encryption.is_some()
    }

    /// La clave de datos de esta apertura, para quien tenga que sellar algo
    /// que NO es una página: la meta (`WriteTxn::seal_meta`, desde el
    /// formato 3). Las páginas no la necesitan — `write_encrypted`/`read`
    /// sellan y abren aquí dentro, sin que la clave salga del `Pager`.
    ///
    /// Devuelve una referencia y no una copia: `Encryption` es `Copy` (32
    /// bytes de clave), y repartir copias de material de clave por la pila
    /// es justo lo que su `Debug` a mano existe para desalentar.
    pub fn encryption(&self) -> Option<&Encryption> {
        self.encryption.as_ref()
    }

    fn offset(&self, page_no: PageNo) -> u64 {
        page_no as u64 * self.page_size as u64
    }

    /// `read` libera el cerrojo de la caché entre comprobar el fallo y
    /// volver a tomarlo para insertar la entrada nueva: el I/O de
    /// `storage.read_at` ocurre sin el cerrojo tomado. Esa ventana podría
    /// publicar una entrada obsoleta si un `write` a la misma página se
    /// colara justo en medio. Hasta la 0.5.0 lo impedía SOLO una
    /// precondición de quien llama: `write` (ver su documentación) solo
    /// reescribe páginas que ningún lector vivo puede estar todavía
    /// leyendo. Esa precondición se rompió (`Db::begin_read`, ver
    /// `docs/invariantes.md` §25), y además la ventana tenía un segundo
    /// agujero que ninguna precondición tapaba: dos fallos simultáneos de
    /// la misma página dejaban dos entradas. Desde la 0.5.1 esta capa lo
    /// impide por sí misma, sin fiarse de nadie: un fallo anota el `epoch`
    /// de la caché y el relleno no entra si una escritura lo movió, ni si
    /// otro hilo ya rellenó esa página. Ver `Cache::fill`.
    ///
    /// Las páginas de meta se escriben a través de este `Pager`, pero
    /// ningún lector llama nunca a `read` sobre una página de meta: la
    /// vista de un lector sale del estado ya confirmado en el momento de
    /// abrir su transacción, no de la caché del `Pager`. Las metas quedan
    /// a salvo por ese argumento distinto, no por el de arriba — y se
    /// rompe si algún código futuro empieza a leer una meta-página a
    /// través de `Pager::read`.
    ///
    /// # Por qué devuelve una página validada y no bytes
    ///
    /// Hasta este cambio la caché guardaba `Arc<[u8]>` y todo llamante
    /// hacía `PageRef::parse` sobre lo que recibía, así que **un acierto de
    /// caché volvía a verificar el CRC de la página entera y a recorrer
    /// otra vez el bucle de validación de slots**. El CRC no se amortizaba
    /// nunca: medido, un recorrido completo pagaba un CRC de 4092 bytes por
    /// ENTRADA devuelta, porque el cursor vuelve a pedir la misma hoja en
    /// cada `next`, y una búsqueda puntual pagaba uno por cada nivel del
    /// árbol aunque la raíz llevara cacheada desde la primera consulta.
    /// Guardar `ValidPage` convierte eso en "se valida una vez, al entrar
    /// en la caché".
    ///
    /// **`parse` sigue siendo el único punto de validación.** No se ha
    /// añadido ningún camino que produzca una página sin pasar por él: lo
    /// único que cambia es dónde se llama (aquí, una vez) y que el
    /// resultado se guarda en vez de tirarse. Ver `page::ValidPage` para
    /// por qué el par (bytes, disposición) no puede desparejarse.
    ///
    /// # Invalidación: qué cambia (nada)
    ///
    /// La pregunta peligrosa de este cambio es si una entrada validada
    /// puede servirse cuando ya no debería. **La respuesta es que las
    /// reglas de invalidación son exactamente las de antes, aplicadas a las
    /// mismas entradas y en los mismos sitios**, porque lo que cambia es el
    /// TIPO guardado, no cuándo se guarda ni cuándo se tira:
    ///
    /// 1. Solo hay una forma de que el contenido de una página cambie:
    ///    `Pager::write` (y su envoltorio `write_encrypted`). Sigue
    ///    borrando la entrada de la caché justo después de escribir, así
    ///    que ninguna lectura POSTERIOR a esa escritura puede acertar
    ///    contra la entrada vieja — ni validada ni cruda. Es la misma línea
    ///    de código que antes.
    /// 2. `truncate` sigue descartando toda entrada por encima del corte,
    ///    antes de recortar, por el mismo motivo que ya documenta.
    /// 3. Una escritura de la transacción en curso pasa siempre por
    ///    `WriteTxn::write_page` → `Pager::write_encrypted` → `Pager::write`
    ///    (`tx.rs`), así que entra en el punto 1. No hay ninguna vía que
    ///    escriba una página del árbol saltándose `Pager::write`: la única
    ///    escritura directa al medio es la de la cabecera en
    ///    `relocate_meta_b`, sobre la página 0, que nadie lee por aquí.
    /// 4. Quien ya SOSTIENE una página puede seguir viéndola después de que
    ///    otro la reescriba — pero eso pasaba idéntico cuando lo que
    ///    sostenía era `Arc<[u8]>`: los bytes clonados no se enteraban de
    ///    la escritura. Que ningún lector vivo sostenga una página que el
    ///    escritor va a reescribir no lo garantiza esta capa, sino la de
    ///    transacciones (lista de libres más tabla de lectores); ver la
    ///    documentación de `write`, más abajo, que ya lo decía y sigue
    ///    valiendo palabra por palabra.
    ///
    /// Dicho al revés: si este cambio pudiera servir una página validada
    /// obsoleta, la versión anterior habría servido los BYTES obsoletos de
    /// esa misma página, y el `parse` del llamante los habría aceptado —
    /// son bytes con su CRC correcto, solo que de otro momento. El fallo
    /// que hay que evitar no es "validar demasiado pronto", es "no
    /// invalidar", y de eso no se ha tocado nada.
    pub fn read(&self, page_no: PageNo) -> Result<ValidPage> {
        self.read_keeping(page_no, |_| true)
    }

    /// Como [`read`](Self::read), pero una página leída del medio solo entra
    /// en la caché si `keep` dice que sí. Un acierto sirve igual. Es para
    /// quien recorre páginas una vez y se queda con su contenido
    /// decodificado (`tx::Bulk`): guardarlas además aquí sería tenerlo dos
    /// veces en RAM.
    pub fn read_keeping(&self, page_no: PageNo, keep: impl FnOnce(&ValidPage) -> bool) -> Result<ValidPage> {
        let shard = self.cache.of(page_no);
        shard.reads.fetch_add(1, Ordering::Relaxed);
        // Lo pendiente manda sobre el medio y sobre la caché: es la versión
        // más reciente de esa página y todavía no ha salido de la RAM.
        if self.staged.load(Ordering::Acquire)
            && let Some(bytes) = self.pending.lock().unwrap().get(&page_no)
        {
            return ValidPage::parse(Arc::clone(bytes), page_no);
        }
        // El fallo anota el `epoch` del shard: el relleno de más abajo solo
        // entra si ninguna escritura lo ha movido mientras este hilo leía
        // del medio sin el cerrojo tomado. Ver `Cache::fill`.
        let seen = match shard.lock().lookup(page_no) {
            Ok(page) => return Ok(page),
            Err(epoch) => epoch,
        };

        let mut buf = vec![0u8; self.page_size as usize];
        self.storage.read_at(self.offset(page_no), &mut buf)?;

        // Descifrar, si procede, ANTES de cachear: la caché guarda texto
        // plano (ver el comentario de `Pager`, arriba de la struct), así que
        // un acierto de caché —el caso frecuente— no vuelve a pagar el coste
        // de autenticar. `page_no` va a los datos asociados, igual que en la
        // escritura (`crypto::seal`): es lo que ata cada página a SU número
        // ahora que el nonce se almacena en vez de derivarse de él — sin
        // eso, copiar los bytes de una página encima de otra pasaría la
        // autenticación.
        let bytes: Arc<[u8]> = match &self.encryption {
            None => Arc::from(buf.into_boxed_slice()),
            Some(enc) => Arc::from(self.decrypt(enc, page_no, buf)?.into_boxed_slice()),
        };

        // Validar ANTES de cachear, por el mismo motivo por el que se
        // descifra antes de cachear: una entrada de caché es una respuesta
        // ya preparada, y una página que no pasa `parse` no es una
        // respuesta que se pueda dar. Una página corrupta, además, no entra
        // en la caché — así que no ocupa sitio ni se le vuelve a preguntar.
        let page = ValidPage::parse(bytes, page_no)?;

        if keep(&page) {
            shard.lock().fill(page_no, seen, page.clone());
        }
        Ok(page)
    }

    /// Bytes crudos de una página, SIN validar y sin tocar la caché.
    ///
    /// Solo pruebas: las dos que escriben una página que a propósito no es
    /// una página válida (`commit_makes_writes_visible_to_new_readers` en
    /// `tx.rs`, que usa un relleno reconocible como marca) o que esperan
    /// que el descifrado falle antes de cualquier otra cosa
    /// (`a_sealed_page_moved_to_another_number_fails_to_open` en
    /// `crypto.rs`). No cachea a propósito: lo que devuelve no ha pasado
    /// por `parse`, así que no tiene nada que hacer en una caché cuya
    /// invariante es justo la contraria.
    #[cfg(test)]
    pub fn read_bytes(&self, page_no: PageNo) -> Result<Arc<[u8]>> {
        let mut buf = vec![0u8; self.page_size as usize];
        self.storage.read_at(self.offset(page_no), &mut buf)?;
        Ok(match &self.encryption {
            None => Arc::from(buf.into_boxed_slice()),
            Some(enc) => Arc::from(self.decrypt(enc, page_no, buf)?.into_boxed_slice()),
        })
    }

    /// Descifra `buf` (el contenido físico completo recién leído) y devuelve
    /// solo la porción de página lógica en claro, con el prefijo de
    /// nonce+tag ya recortado. Un fallo de autenticación —clave
    /// incorrecta o página manipulada— se propaga como `Error::Decrypt`, no
    /// como una página corrupta cualquiera: quien llama necesita distinguir
    /// los dos casos (ver las pruebas `a_wrong_key_fails_to_decrypt...` y
    /// `a_tampered_page_is_rejected` en `crypto.rs`).
    #[cfg(feature = "encryption")]
    fn decrypt(&self, enc: &Encryption, page_no: PageNo, mut buf: Vec<u8>) -> Result<Vec<u8>> {
        crate::crypto::open(enc, page_no, &mut buf)?;
        Ok(buf[crate::crypto::CIPHER_PREFIX..].to_vec())
    }

    /// Sin la feature `encryption`, `self.encryption` solo puede llegar aquí
    /// como `Some` si alguien construyó un `Encryption` dentro del propio
    /// crate sin pasar por la reexportación pública (gateada, ver `lib.rs`)
    /// y lo coló en `Options` — no hay ningún camino de producción que lo
    /// haga hoy. Falla alto en vez de tratar el cifrado como texto plano:
    /// devolver `buf` tal cual convertiría cabecera+tag+texto cifrado en
    /// "la página", que ni `PageRef::parse` va a aceptar como válida ni,
    /// si por algún accidente numérico lo hiciera, sería el dato real.
    #[cfg(not(feature = "encryption"))]
    fn decrypt(&self, _enc: &Encryption, _page_no: PageNo, _buf: Vec<u8>) -> Result<Vec<u8>> {
        Err(crate::Error::BadFormat)
    }

    /// Precondición que debe garantizar quien llama, no `Pager`: toda
    /// página que se reescribe aquí es, o bien recién asignada más allá de
    /// cualquier `n_pages` que un lector vivo haya visto jamás, o bien
    /// reciclada de la lista de libres solo después de que ningún lector
    /// vivo preceda a la transacción que la liberó. Esa garantía la
    /// impone la capa de transacciones — lista de libres y tabla de
    /// lectores —, no `Pager`, que no la comprueba. De ella depende que
    /// `read` (ver su documentación) nunca publique una entrada obsoleta.
    pub fn write(&self, page_no: PageNo, bytes: &[u8]) -> Result<()> {
        debug_assert_eq!(bytes.len(), self.page_size as usize);
        self.storage.write_at(self.offset(page_no), bytes)?;
        // Invalidar en vez de actualizar: una página reescrita puede además
        // haber cambiado de dueño tras pasar por la lista de libres, y servir
        // contenido antiguo bajo el mismo número sería corrupción silenciosa.
        //
        // Y DESPUÉS de escribir en el medio, no antes: quien falle en la
        // caché después de esta invalidación lee ya los bytes nuevos, y
        // quien falló antes anotó un `epoch` que esta línea deja viejo, así
        // que su relleno —con los bytes que fueran— no entra. Ver
        // `Cache::fill` para el entrelazado entero.
        self.cache.of(page_no).lock().invalidate(page_no);
        Ok(())
    }

    /// Como `write`, pero cifrando primero si esta base lo tiene activo.
    /// `plain` debe medir `logical_page_size()`: quien construye la página
    /// (`WriteTxn::write_page` en `tx.rs`, `Freelist::flush`) ya usa ese
    /// tamaño, así que el resultado, una vez sellado, mide exactamente
    /// `geometry().page_size` — lo que `write` exige.
    ///
    /// `stream` es el flujo de nonces de ESTA apertura (`WriterState::
    /// nonce_stream`, `tx.rs`), del que `crypto::seal` saca el nonce de
    /// esta escritura concreta. `None` significa "esta base no está
    /// cifrada", y entonces esta función es exactamente `write`.
    ///
    /// **Un `&mut` que atraviesa, no un contador suelto**, y a propósito:
    /// el nonce ya no puede construirse a partir de argumentos sueltos que
    /// alguien podría inventarse mal (la versión anterior tomaba un `u64` y
    /// dependía de que el llamante lo hiciera monótono). Al pedir el flujo
    /// entero, el único que puede producir un nonce es el propio flujo, que
    /// no existe sin un prefijo aleatorio y que avanza solo — ver
    /// `crypto::NonceStream`.
    ///
    /// Que `stream` sea `Some` cuando la base está cifrada lo garantiza
    /// `Db::create`/`Db::open`, que construyen los dos campos a la vez. Si
    /// aun así llegara `None` sobre una base cifrada, esto falla alto
    /// (`Error::BadFormat`) en vez de escribir la página en claro bajo la
    /// apariencia de que se cifró.
    /// Aparca una página escrita por la transacción en curso. Sale al medio
    /// en `take_pending`, al cerrar el commit — ver el campo `pending`.
    pub fn stage(&self, page_no: PageNo, bytes: &[u8]) {
        let mut pending = self.pending.lock().unwrap();
        pending.insert(page_no, Arc::from(bytes));
        self.staged.store(true, Ordering::Release);
    }

    /// Muta EN EL SITIO una página que esta transacción ya tiene aparcada,
    /// sin volver a copiarla ni asignarle un número nuevo.
    ///
    /// **Por qué es seguro saltarse el copy-on-write aquí**: es el propio
    /// invariante del buffer `pending` (ver su comentario). Una página
    /// aparcada la escribió esta transacción y todavía no ha salido a disco,
    /// así que ninguna meta confirmada la referencia y ningún lector puede
    /// nombrarla. Reescribirla no puede romper el snapshot de nadie: lo que
    /// el copy-on-write protege es la versión CONFIRMADA de la página, y
    /// esta no lo es.
    ///
    /// Devuelve `None` —y no toca nada— en los dos casos en los que no se
    /// puede: la página no está aparcada (nunca lo estuvo, o ya se derramó
    /// al medio por presión de buffer), o alguien más tiene viva una
    /// referencia a esos bytes (`ValidPage`), en cuyo caso mutarlos por
    /// debajo le dejaría una página validada que ya no cuadra con su
    /// validación. El llamante reconstruye por el camino de siempre.
    pub fn with_pending_mut<R>(&self, page_no: PageNo, f: impl FnOnce(&mut [u8]) -> R) -> Option<R> {
        let mut pending = self.pending.lock().unwrap();
        let arc = pending.get_mut(&page_no)?;
        let bytes = Arc::get_mut(arc)?;
        Some(f(bytes))
    }

    /// Cuántas páginas hay aparcadas. La transacción lo usa para decidir si
    /// derrama.
    pub fn pending_len(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    /// Se lleva lo aparcado, en orden de página —que es secuencial en el
    /// fichero—. El sellado no puede hacerse aquí: la clave de nonce vive en
    /// el estado del escritor, así que quien vacía es `WriteTxn::flush_dirty`.
    pub fn take_pending(&self) -> alloc::vec::Vec<(PageNo, Arc<[u8]>)> {
        let mut pending = self.pending.lock().unwrap();
        self.staged.store(false, Ordering::Release);
        core::mem::take(&mut *pending).into_iter().collect()
    }

    /// Descarta lo aparcado sin escribirlo: una transacción abandonada no deja
    /// rastro, que es lo que el contrato de `WriteTxn` promete.
    pub fn drop_pending(&self) {
        let mut pending = self.pending.lock().unwrap();
        self.staged.store(false, Ordering::Release);
        pending.clear();
    }

    pub fn write_encrypted(
        &self,
        page_no: PageNo,
        stream: Option<&mut crate::crypto::NonceStream>,
        plain: &[u8],
    ) -> Result<()> {
        match (&self.encryption, stream) {
            (None, _) => self.write(page_no, plain),
            (Some(enc), Some(stream)) => self.seal_and_write(enc, stream, page_no, plain),
            (Some(_), None) => Err(crate::Error::BadFormat),
        }
    }

    #[cfg(feature = "encryption")]
    fn seal_and_write(
        &self,
        enc: &Encryption,
        stream: &mut crate::crypto::NonceStream,
        page_no: PageNo,
        plain: &[u8],
    ) -> Result<()> {
        let mut raw = vec![0u8; self.page_size as usize];
        crate::crypto::seal(enc, stream, page_no, plain, &mut raw)?;
        self.write(page_no, &raw)
    }

    /// Mismo razonamiento que el `decrypt` gemelo, más arriba: sin la
    /// feature `encryption` no hay forma de producir un sellado real, así
    /// que falla alto en vez de escribir `plain` sin cifrar bajo la
    /// apariencia de que sí se cifró.
    #[cfg(not(feature = "encryption"))]
    fn seal_and_write(
        &self,
        _enc: &Encryption,
        _stream: &mut crate::crypto::NonceStream,
        _page_no: PageNo,
        _plain: &[u8],
    ) -> Result<()> {
        Err(crate::Error::BadFormat)
    }

    pub fn sync(&self) -> Result<()> {
        self.storage.sync()
    }

    /// Recorta el fichero a `pages` páginas y descarta de la caché todo lo
    /// que quede fuera. Único llamador: `Db::reclaim_tail` (`tx.rs`), con
    /// el candado de escritor tomado y con la meta que declara ese
    /// `n_pages` ya sincronizada — ver allí el orden completo.
    ///
    /// **La caché se limpia ANTES y DESPUÉS de recortar** (0.5.1). Una
    /// entrada cacheada de una página que ya no existe no puede servirse a
    /// nadie mientras el escritor tiene el candado, pero si el `truncate`
    /// falla a mitad y el llamante reintenta, o si la página vuelve a
    /// existir tras una extensión posterior, servir el contenido viejo bajo
    /// el mismo número sería exactamente la corrupción silenciosa que
    /// `write` evita invalidando en vez de actualizar (ver su comentario).
    ///
    /// Solo ANTES no basta: un hilo que falle en la caché entre la limpieza
    /// y el recorte del medio anota el `epoch` ya subido, lee la página
    /// todavía sin cortar y su relleno entra limpio — una entrada de una
    /// página que un instante después deja de existir. La pasada de
    /// DESPUÉS lo cierra igual que `write` cierra el suyo: sube `epoch`
    /// otra vez y purga, así que todo relleno cuyo fallo fue anterior al
    /// corte del medio, o ya entró y se purga, o llega tarde y se descarta;
    /// y todo fallo posterior lee el medio ya cortado. Corre aunque el
    /// recorte devuelva `Err`: un recorte a medias es justo el caso en el
    /// que no se sabe qué bytes quedaron. La pasada de ANTES se conserva:
    /// no cuesta nada y deja la caché limpia aunque `Storage::truncate`
    /// entre en pánico y la de después no llegue a correr.
    ///
    /// Ocupa el sitio del antiguo `invalidate(&[PageNo])`, que se conservaba
    /// sin llamador "para cuando haga falta invalidar un lote de páginas sin
    /// pasar por `write` una a una": ese caso ha llegado, y su forma real no
    /// es una lista de números —que en un recorte podría tener millones de
    /// entradas— sino un corte por encima del cual no queda nada. Esto
    /// cuesta O(entradas en caché), no O(páginas recortadas).
    pub fn truncate(&self, pages: PageNo) -> Result<()> {
        let len = pages as u64 * self.page_size as u64;
        self.cache.truncate(pages);
        self.cut_storage(pages, len)
    }

    /// La segunda mitad de `truncate`: recorta el medio y DESPUÉS vuelve a
    /// purgar y a subir `epoch`, pase lo que pase con el recorte. Separada
    /// solo para que una prueba pueda colar un relleno entre las dos
    /// mitades, que es el hueco que esta pasada existe para cerrar.
    fn cut_storage(&self, pages: PageNo, len: u64) -> Result<()> {
        let cut = self.storage.truncate(len);
        self.cache.truncate(pages);
        cut
    }

    /// Páginas que caben en el fichero actual. Se usa al abrir para detectar
    /// las que dejó una transacción interrumpida, y —desde la corrección de
    /// la clase "número de página leído de disco"— como la FRONTERA contra
    /// la que se valida todo número de página que sale del medio: ver
    /// `Db::open` en `tx.rs` y `PageDomain` en `freelist.rs`.
    ///
    /// **Satura en `u32::MAX` en vez de truncar.** El motor direcciona 2^32
    /// páginas, así que un fichero más largo que eso no es representable;
    /// con `as u32` a secas, un fichero de 3 TB con páginas de 512 B (6×10^9
    /// páginas) daba la vuelta y se presentaba como 1,7×10^9 — un número
    /// PEQUEÑO, y por tanto una frontera que deja pasar exactamente los
    /// números de página que tenía que rechazar. Saturar convierte ese caso
    /// en la cota más alta posible, que es lo único honesto que se puede
    /// decir de un fichero que no cabe en el espacio de numeración.
    pub fn file_pages(&self) -> Result<u32> {
        let len = self.storage.len()?;
        Ok((len / self.page_size as u64).min(u32::MAX as u64) as u32)
    }

    /// Acceso directo al medio, sin pasar por la caché ni la geometría
    /// cacheada. Lo necesita la reubicación de la meta B (tarea 18,
    /// `WriteTxn::relocate_meta_b` en `tx.rs`), que reescribe la cabecera —
    /// la única operación del motor que lo hace, y por tanto la única que
    /// necesita este acceso: la cabecera vive en la página `0`, pero
    /// escribirla a través de `write` la trataría como una página cifrada
    /// más y la sellaría con `write_encrypted`, cuando la cabecera nunca
    /// pasa por el cifrado por página (`header::Geometry::write` escribe
    /// bytes en claro directamente).
    pub fn storage(&self) -> &dyn Storage {
        self.storage.as_ref()
    }

    /// Actualiza la geometría en caliente tras mover la meta B (tarea 18).
    /// `&self`, no `&mut self`: `WriteTxn` solo tiene `&Db`, nunca `&mut Db`
    /// (ver el comentario del campo `geometry`, arriba), así que la mutación
    /// tiene que pasar por el `RwLock` en vez de por un préstamo exclusivo
    /// normal. El tamaño de página no cambia nunca — fijo al crear la base
    /// (ver `WriteTxn::page_size`) — así que la caché, que no depende de él
    /// más que a través de esta misma geometría, sigue siendo válida.
    pub fn set_geometry(&self, geometry: Geometry) {
        debug_assert_eq!(geometry.page_size, self.page_size, "el tamaño de página no cambia nunca");
        *self.geometry.write().unwrap() = geometry;
    }

    /// Devuelve el medio de almacenamiento, descartando la caché. Se usa al
    /// abrir, donde el pager provisional para leer la lista de libres se
    /// reemplaza por el definitivo.
    pub fn into_storage(self) -> Box<dyn Storage> {
        self.storage
    }

    /// Handle de la caché de páginas, para medirla y vaciarla desde fuera.
    pub(crate) fn page_cache(&self) -> PageCache {
        PageCache { cache: Arc::clone(&self.cache), page_size: self.page_size as usize }
    }

    #[cfg(test)]
    pub fn cached_pages(&self) -> usize {
        self.cache.shards.iter().map(|s| s.lock().map.len()).sum()
    }

    /// Cuenta de páginas leídas expuesta a `Db::pages_read` (`tx.rs`), para
    /// la prueba de coste de la tarea 15
    /// (`it_reads_far_fewer_pages_than_it_frees`) y para los bancos de la
    /// tarea 21 (`tests/size.rs`), que miden lecturas de apertura y de poda
    /// desde un binario de integración — de ahí que NO lleve `#[cfg(test)]`
    /// como `cached_pages`, justo arriba: ese binario enlaza la biblioteca
    /// compilada normalmente (sin `--cfg test`), así que un atributo
    /// `#[cfg(test)]` aquí lo dejaría invisible fuera del crate por mucho
    /// que `cargo test` esté ejecutando la prueba — la propia
    /// `pages_in_use` de `tx.rs` tiene la misma nota, con el mismo motivo.
    pub fn pages_read(&self) -> u64 {
        self.cache.shards.iter().map(|s| s.reads.load(Ordering::Relaxed)).sum()
    }

    /// Solo para pruebas: si no se pudiera espiar qué páginas concretas
    /// quedan cacheadas, no habría forma de distinguir un desalojo LRU real
    /// de uno que simplemente tira una entrada cualquiera.
    #[cfg(test)]
    pub fn is_cached(&self, page_no: PageNo) -> bool {
        self.cache.of(page_no).lock().map.contains_key(&page_no)
    }
}

/// La caché de páginas de un `Pager`, vista desde fuera: lo que retiene y
/// cómo soltarlo. Es lo que usa el presupuesto de RAM entre bases
/// (`collection::budget`) para vaciar la caché de una base que nadie está
/// usando.
pub(crate) struct PageCache {
    cache: Arc<Shards>,
    /// Fijo al crear la base: la geometría puede cambiar (meta B), el
    /// tamaño de página no.
    page_size: usize,
}

impl PageCache {
    /// Bytes de página retenidos: un hueco por página, incluidos los
    /// liberados por una invalidación, que conservan la suya hasta que otro
    /// relleno la pise (ver `Cache::release`). No cuenta el mapa ni la
    /// lista de huecos, que crecen con ellas: menos de 150 bytes por página.
    pub(crate) fn bytes(&self) -> usize {
        self.cache.shards.iter().map(|s| s.lock().slots.len()).sum::<usize>() * self.page_size
    }

    /// Suelta todas las páginas, shard a shard. Ver `Cache::clear`.
    pub(crate) fn clear(&self) {
        for s in self.cache.shards.iter() {
            s.lock().clear();
        }
    }
}

/// Shards como máximo. Con el `DEFAULT_CACHE_PAGES` de las colecciones
/// (1.024) salen 16 de 64 páginas: más que núcleos en una máquina de
/// escritorio, para que dos hilos rara vez pidan el mismo cerrojo.
const MAX_SHARDS: usize = 16;
/// Páginas por shard como mínimo. Por debajo, la LRU de cada shard es tan
/// corta que deja de parecerse a la global: una caché pequeña (las 4
/// páginas de `Options::default()`) se queda en un solo shard, con la LRU
/// exacta de siempre.
const MIN_SHARD_PAGES: usize = 64;

/// La caché de páginas partida en trozos independientes, cada uno con su
/// cerrojo, su LRU y su parte del presupuesto. Una página cae siempre en el
/// mismo shard, elegido por su número.
///
/// Con un solo `Mutex<Cache>`, cada lectura de página —también un acierto,
/// que mueve la página en la lista LRU— tomaba el mismo cerrojo, y con
/// varios hilos buscando en una misma base ese cerrojo era el cuello: a
/// D = 384 con 8 hilos, ~15 % del tiempo de los hilos se iba en esperarlo,
/// y daban menos consultas por segundo que con 4 (`docs/diseno-vectorial.md`
/// §12).
///
/// **Las dos invariantes de `Cache` siguen valiendo, por shard.** Una
/// página tiene un único shard, así que «una entrada por página» y «ninguna
/// entrada más vieja que la última escritura de su página» solo dependen de
/// lo que pasa en él: `write` invalida y sube el `epoch` del shard de su
/// página, que es el que su relleno compara. `truncate` sube el de todos.
///
/// **Lo que se pierde es la LRU global exacta**: cada shard echa su página
/// menos reciente, no la menos reciente de la caché. Con 64 páginas por
/// shard y páginas repartidas por un hash, la diferencia es la de una LRU
/// con asociatividad 64.
///
/// **Nunca se toman dos cerrojos de shard a la vez**: `truncate`, `clear`,
/// `bytes` y los recuentos los recorren uno detrás de otro.
pub(crate) struct Shards {
    shards: Box<[Shard]>,
    /// `log2` del número de shards; 0 con uno solo.
    bits: u32,
}

/// Un shard, alineado a 128 bytes para que el cerrojo de uno no comparta
/// línea de caché con el de su vecino (128 y no 64 por el prefetcher de
/// pares de líneas de los x86 actuales).
#[repr(align(128))]
struct Shard {
    cache: Mutex<Cache>,
    /// Llamadas a `Pager::read` de páginas de este shard. Ver `pages_read`.
    reads: AtomicU64,
}

impl Shards {
    fn new(budget: usize) -> Self {
        let n = (budget / MIN_SHARD_PAGES).clamp(1, MAX_SHARDS);
        // Potencia de dos, para elegir shard con un desplazamiento.
        let n = 1usize << n.ilog2();
        let shards = (0..n)
            .map(|i| Shard {
                // El presupuesto entero, repartido: los primeros shards se
                // llevan el resto de la división.
                cache: Mutex::new(Cache::new(budget / n + usize::from(i < budget % n))),
                reads: AtomicU64::new(0),
            })
            .collect();
        Self { shards, bits: n.ilog2() }
    }

    /// El shard de `page_no`: los bits altos de un hash multiplicativo, que
    /// reparte las páginas consecutivas de una lista o de un nodo del árbol
    /// por shards distintos.
    fn of(&self, page_no: PageNo) -> &Shard {
        let i = match self.bits {
            0 => 0,
            b => (page_no.wrapping_mul(0x9E37_79B1) >> (32 - b)) as usize,
        };
        &self.shards[i]
    }

    fn truncate(&self, pages: PageNo) {
        for s in self.shards.iter() {
            s.lock().truncate(pages);
        }
    }
}

impl Shard {
    /// El cerrojo del shard. Si otro hilo entró en pánico con él tomado, la
    /// lista y el mapa pueden haber quedado a medias —un mapa que apunta a
    /// un hueco con otra página serviría la página equivocada—, así que en
    /// vez de seguir con ellos o propagar el pánico se vacía el shard: lo
    /// que se pierde es solo caché, y las dos invariantes se cumplen
    /// trivialmente con el shard vacío. Vaciar no sube `epoch` (ver
    /// `Cache::clear`), y no hace falta: el pánico no pudo dejar en el medio
    /// nada que un relleno en curso no deba ver.
    fn lock(&self) -> MutexGuard<'_, Cache> {
        match self.cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                guard.clear();
                self.cache.clear_poison();
                guard
            }
        }
    }
}

impl Cache {
    fn new(budget: usize) -> Self {
        // Ni el mapa ni los huecos se reservan aquí: crecen con las páginas
        // que entran, hasta `budget`. Reservarlos enteros costaba ~82 KiB
        // por base abierta con el presupuesto de las colecciones (1.024
        // páginas), aunque la base tuviera cuarenta o nadie la leyera.
        // Un presupuesto que no cabe en un índice de 32 bits (`NIL` incluido)
        // se recorta: 2^32 - 1 páginas es más RAM de la que puede tener la
        // máquina.
        let budget = budget.min(NIL as usize);
        Self {
            map: PageMap::default(),
            slots: Vec::new(),
            free: Vec::new(),
            head: NIL,
            tail: NIL,
            budget,
            epoch: 0,
        }
    }

    /// Acierto: la página, con su uso refrescado. Fallo: el `epoch` vigente,
    /// que el llamante devuelve a `fill` con la página que lea del medio.
    fn lookup(&mut self, page_no: PageNo) -> core::result::Result<ValidPage, u64> {
        match self.map.get(&page_no) {
            Some(&i) => {
                self.touch(i);
                Ok(self.slots[i as usize].page.clone())
            }
            None => Err(self.epoch),
        }
    }

    /// Mete en la caché una página leída del medio tras un fallo que vio
    /// `seen` como `epoch`. Dos rechazos, uno por invariante:
    ///
    /// - **Ya hay una entrada para `page_no`** (otro hilo falló a la vez y
    ///   rellenó primero): no se añade otra. Era el defecto de la 0.5.0:
    ///   dos fallos simultáneos dejaban DOS entradas, `invalidate` —que
    ///   entonces era un `remove` de la primera coincidencia— se llevaba
    ///   una, y la otra seguía sirviendo el contenido viejo después de que
    ///   la página se reciclara: claves confirmadas que el escritor dejaba
    ///   de ver. Con el mapa, una segunda entrada ni siquiera se puede
    ///   representar. Se conserva la que ya estaba en vez de reemplazarla: las
    ///   dos son igual de válidas (ninguna escritura ha pasado desde
    ///   `seen`, o no se llegaría hasta aquí), y no tocarla es más barato.
    /// - **`epoch` se ha movido desde `seen`**: una escritura o un recorte
    ///   ocurrió mientras este hilo leía del medio, y los bytes que trae
    ///   pueden ser los de antes. «Insertar reemplazando» NO bastaría para
    ///   esto, y por eso existe el contador: el entrelazado peligroso es
    ///   lector falla → lector lee los bytes viejos → escritor escribe e
    ///   invalida → lector inserta. En ese orden no hay ninguna entrada que
    ///   reemplazar cuando el lector llega; sin el contador, la entrada
    ///   obsoleta entraría limpia y sobreviviría a la invalidación que
    ///   debía haberla impedido.
    ///
    /// Hoy la capa de transacciones ya impide que un escritor reescriba una
    /// página que algún lector vivo pueda estar leyendo (§7, §25), así que
    /// el segundo rechazo no debería dispararse por una página en uso. Está
    /// igual, porque es lo que hace que esta capa NO dependa de esa
    /// precondición para no servir bytes viejos: la 0.5.0 sí dependía, y
    /// cuando la precondición se rompió (`begin_read`, §25) la caché
    /// convirtió el daño de un lector en pérdida de datos del escritor.
    fn fill(&mut self, page_no: PageNo, seen: u64, page: ValidPage) {
        if self.budget == 0 || self.epoch != seen {
            return;
        }
        if let Some(&i) = self.map.get(&page_no) {
            self.touch(i);
            return;
        }
        let i = if let Some(i) = self.free.pop() {
            self.slots[i as usize] = Slot { page_no, page, prev: NIL, next: NIL };
            i
        } else if self.slots.len() < self.budget {
            self.slots.push(Slot { page_no, page, prev: NIL, next: NIL });
            (self.slots.len() - 1) as u32
        } else {
            // Llena y sin huecos libres: se reutiliza el de la víctima LRU.
            // `tail` no es `NIL` aquí, porque `budget > 0` y todos los huecos
            // están ocupados.
            let i = self.tail;
            self.unlink(i);
            let victim = core::mem::replace(
                &mut self.slots[i as usize],
                Slot { page_no, page, prev: NIL, next: NIL },
            );
            self.map.remove(&victim.page_no);
            i
        };
        self.map.insert(page_no, i);
        self.push_front(i);
    }

    /// Echa `page_no` y deja viejo todo relleno en curso. Con el mapa no
    /// puede haber dos entradas de la misma página (el defecto de la 0.5.0
    /// era quitar solo la primera de dos), así que basta con quitar una.
    fn invalidate(&mut self, page_no: PageNo) {
        self.epoch += 1;
        if let Some(i) = self.map.remove(&page_no) {
            self.release(i);
        }
    }

    /// Echa toda entrada desde `pages` en adelante, y deja viejo todo
    /// relleno en curso por el mismo motivo que `invalidate`. Recorre la
    /// caché entera: un recorte es raro y no está en el camino de lectura.
    fn truncate(&mut self, pages: PageNo) {
        self.epoch += 1;
        let cut: Vec<u32> = self
            .map
            .iter()
            .filter(|&(&page_no, _)| page_no >= pages)
            .map(|(_, &i)| i)
            .collect();
        for i in cut {
            let page_no = self.slots[i as usize].page_no;
            self.map.remove(&page_no);
            self.release(i);
        }
    }

    /// Vacía la caché y suelta las páginas, también las de los huecos
    /// liberados, y la memoria del mapa y de los huecos: una base vaciada
    /// queda como recién abierta.
    ///
    /// No sube `epoch`: vaciar no deja viejo ningún relleno en curso. Una
    /// página que un lector leyó del medio antes de esto sigue siendo la
    /// vigente si ninguna escritura la ha invalidado, y `fill` ya lo
    /// comprueba con el `epoch` que vio al fallar. Las dos invariantes de
    /// `Cache` se cumplen trivialmente con el mapa vacío.
    fn clear(&mut self) {
        self.map = PageMap::default();
        self.slots = Vec::new();
        self.free = Vec::new();
        self.head = NIL;
        self.tail = NIL;
    }

    /// Pasa el hueco `i`, ya en la lista, a la cabeza: el más reciente.
    fn touch(&mut self, i: u32) {
        if self.head != i {
            self.unlink(i);
            self.push_front(i);
        }
    }

    /// Saca el hueco `i` de la lista y lo deja para reutilizar. La página
    /// que guardaba se queda en el hueco hasta que otro relleno la pise: ya
    /// no la alcanza ninguna búsqueda, porque el mapa no apunta a él, y
    /// cuenta dentro de `budget` como cualquier otra, así que no pasa de la
    /// RAM prometida.
    fn release(&mut self, i: u32) {
        self.unlink(i);
        self.free.push(i);
    }

    fn unlink(&mut self, i: u32) {
        let (prev, next) = {
            let s = &self.slots[i as usize];
            (s.prev, s.next)
        };
        if prev == NIL {
            self.head = next;
        } else {
            self.slots[prev as usize].next = next;
        }
        if next == NIL {
            self.tail = prev;
        } else {
            self.slots[next as usize].prev = prev;
        }
        let s = &mut self.slots[i as usize];
        s.prev = NIL;
        s.next = NIL;
    }

    fn push_front(&mut self, i: u32) {
        let old = self.head;
        {
            let s = &mut self.slots[i as usize];
            s.prev = NIL;
            s.next = old;
        }
        if old == NIL {
            self.tail = i;
        } else {
            self.slots[old as usize].prev = i;
        }
        self.head = i;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::FORMAT_MAJOR;
    use crate::storage::MemStorage;

    fn geometry() -> Geometry {
        Geometry {
            page_size: 512, format_major: FORMAT_MAJOR, format_minor: 0, flags: 0,
            db_id: [0; 16], created_unix: 0, meta_a_page: 1, meta_b_page: 8,
        }
    }

    /// El presupuesto es un techo, no una reserva: abrir no reserva nada, y
    /// vaciar devuelve lo que creció.
    #[test]
    fn the_cache_reserves_nothing_until_pages_come_in() {
        let reserved = |p: &Pager| p.cache.shards.iter().map(|s| { let c = s.lock(); c.map.capacity() + c.slots.capacity() }).sum::<usize>();
        let p = pager(1024);
        assert_eq!(reserved(&p), 0);
        for n in 3..40 {
            p.write(n, &marked_page(n)).unwrap();
            p.read(n).unwrap();
        }
        let used = reserved(&p);
        assert!(used > 0 && used < 1024, "{used}");
        p.page_cache().clear();
        assert_eq!(reserved(&p), 0);
    }

    /// Una página que `keep` rechaza se sirve igual y no entra; una que ya
    /// estaba sigue siendo un acierto.
    #[test]
    fn a_rejected_page_is_served_but_not_cached() {
        let p = pager(8);
        p.write(3, &marked_page(3)).unwrap();
        assert_eq!(p.read_keeping(3, |_| false).unwrap().bytes(), marked_page(3));
        assert_eq!(p.page_cache().bytes(), 0);
        p.read(3).unwrap();
        let held = p.page_cache().bytes();
        assert!(held > 0);
        p.read_keeping(3, |_| false).unwrap();
        assert_eq!(p.page_cache().bytes(), held);
    }

    fn pager(cache_pages: usize) -> Pager {
        Pager::new(Box::new(MemStorage::new()), geometry(), cache_pages)
    }

    impl Cache {
        /// Páginas vivas recorriendo la lista desde la cabeza, de la más
        /// reciente a la menos. Comprueba de paso que la lista y el mapa
        /// cuentan lo mismo, que cada enlace hacia atrás deshace el de
        /// delante y que la cola es el último hueco recorrido.
        fn live(&self) -> alloc::vec::Vec<PageNo> {
            let mut out = alloc::vec::Vec::new();
            let (mut i, mut prev) = (self.head, NIL);
            while i != NIL {
                let s = &self.slots[i as usize];
                assert_eq!(s.prev, prev, "enlace hacia atrás roto en el hueco {i}");
                assert_eq!(self.map.get(&s.page_no), Some(&i), "la página {} no apunta a su hueco", s.page_no);
                out.push(s.page_no);
                assert!(out.len() <= self.slots.len(), "ciclo en la lista");
                (prev, i) = (i, s.next);
            }
            assert_eq!(self.tail, prev, "la cola no es el último hueco");
            assert_eq!(out.len(), self.map.len(), "lista y mapa no cuentan lo mismo");
            assert!(self.map.len() <= self.budget);
            out
        }
    }

    impl Pager {
        /// La página validada tal como está en el medio, sin pasar por la
        /// caché: lo que un hilo tiene en la mano entre su fallo y su
        /// relleno.
        fn read_valid_uncached(&self, page_no: PageNo) -> ValidPage {
            ValidPage::parse(self.read_bytes(page_no).unwrap(), page_no).unwrap()
        }
    }

    /// Una página VÁLIDA con una marca reconocible en su campo `extra`.
    ///
    /// Antes bastaba con `vec![0u8; 512]` y un byte suelto cambiado: la
    /// caché guardaba bytes crudos y `Pager::read` no miraba lo que
    /// devolvía. Desde que guarda páginas ya validadas, `read` llama a
    /// `PageRef::parse`, y un relleno arbitrario no es una página — sería
    /// `Err(Corrupt)`. La marca se lee de vuelta con `extra()` en vez de
    /// indexando un byte.
    fn marked_page(mark: u32) -> alloc::vec::Vec<u8> {
        let mut b = crate::page::PageBuilder::new(512, crate::page::PageType::Leaf);
        b.set_extra(mark);
        b.build(&[]).unwrap()
    }

    #[test]
    fn reads_back_a_written_page() {
        let p = pager(4);
        p.write(3, &marked_page(42)).unwrap();
        assert_eq!(p.read(3).unwrap().page().extra(), 42);
    }

    #[test]
    fn a_rewritten_page_is_not_served_stale_from_cache() {
        let p = pager(4);
        p.write(3, &marked_page(0)).unwrap();
        assert_eq!(p.read(3).unwrap().page().extra(), 0);
        p.write(3, &marked_page(9)).unwrap();
        assert_eq!(
            p.read(3).unwrap().page().extra(),
            9,
            "write invalida la entrada cacheada"
        );
    }

    /// El riesgo propio de cachear páginas YA VALIDADAS: que una entrada
    /// validada sobreviva a una escritura y se siga sirviendo como buena.
    /// La página 3 se cachea validada, y encima se escriben bytes que NO
    /// forman una página; la lectura siguiente tiene que ver la corrupción,
    /// no la validación vieja.
    #[test]
    fn a_page_overwritten_with_garbage_is_not_served_from_the_validated_entry() {
        let p = pager(4);
        p.write(3, &marked_page(7)).unwrap();
        assert_eq!(p.read(3).unwrap().page().extra(), 7);
        assert!(p.is_cached(3));

        p.write(3, &alloc::vec![0xabu8; 512]).unwrap();
        assert!(
            matches!(p.read(3), Err(crate::Error::Corrupt { page: 3, .. })),
            "una entrada validada no puede sobrevivir a la reescritura de su pagina"
        );
    }

    /// Una página que no pasa `parse` no entra en la caché: si entrara,
    /// ocuparía un hueco del presupuesto para no poder servirse nunca, y el
    /// error tendría que volver a producirse desde una entrada guardada.
    #[test]
    fn a_corrupt_page_is_rejected_and_never_cached() {
        let p = pager(4);
        p.write(3, &alloc::vec![0xabu8; 512]).unwrap();
        assert!(matches!(p.read(3), Err(crate::Error::Corrupt { page: 3, .. })));
        assert_eq!(p.cached_pages(), 0);
        assert!(!p.is_cached(3));
    }

    /// Dos hilos fallan a la vez sobre la página 3 y los dos rellenan: la
    /// caché tiene que quedarse con UNA entrada. Con dos (la 0.5.0), la
    /// invalidación de `write` se llevaba una y la otra seguía sirviendo el
    /// contenido viejo — es la prueba determinista de la carrera que
    /// `tests/concurrency.rs` solo puede provocar por estrés.
    #[test]
    fn two_concurrent_misses_of_one_page_leave_a_single_entry() {
        let p = pager(4);
        p.write(3, &marked_page(1)).unwrap();
        let old = p.read_valid_uncached(3);
        let (a, b) = {
            let mut c = p.cache.of(3).lock();
            (c.lookup(3).unwrap_err(), c.lookup(3).unwrap_err())
        };
        p.cache.of(3).lock().fill(3, a, old.clone());
        p.cache.of(3).lock().fill(3, b, old);
        assert_eq!(p.cache.of(3).lock().live().iter().filter(|&&n| n == 3).count(), 1);

        p.write(3, &marked_page(2)).unwrap();
        assert!(!p.is_cached(3), "una sola invalidacion tiene que dejar la pagina fuera");
        assert_eq!(p.read(3).unwrap().page().extra(), 2);
    }

    /// El entrelazado que «insertar reemplazando» NO cierra: el lector
    /// falla y lee los bytes viejos; el escritor escribe e invalida —no hay
    /// nada que invalidar todavía—; el lector inserta lo viejo. Sin el
    /// `epoch`, esa entrada entraba limpia y servía la versión anterior a la
    /// escritura.
    #[test]
    fn a_fill_that_started_before_a_write_is_dropped() {
        let p = pager(4);
        p.write(3, &marked_page(1)).unwrap();
        let seen = p.cache.of(3).lock().lookup(3).unwrap_err();
        let old = p.read_valid_uncached(3);
        p.write(3, &marked_page(2)).unwrap();
        p.cache.of(3).lock().fill(3, seen, old);
        assert!(!p.is_cached(3), "un relleno anterior a la escritura no puede entrar");
        assert_eq!(p.read(3).unwrap().page().extra(), 2);
        assert!(p.is_cached(3), "el relleno posterior a la escritura sí entra");
    }

    /// Lo mismo con `truncate` en lugar de `write`: una página recortada no
    /// puede volver a la caché de la mano de un relleno que empezó antes.
    #[test]
    fn a_fill_that_started_before_a_truncate_is_dropped() {
        let p = pager(4);
        p.write(3, &marked_page(1)).unwrap();
        let seen = p.cache.of(3).lock().lookup(3).unwrap_err();
        let old = p.read_valid_uncached(3);
        p.truncate(3).unwrap();
        p.cache.of(3).lock().fill(3, seen, old);
        assert!(!p.is_cached(3));
    }

    /// El hueco de DENTRO de `truncate`: la caché ya se limpió pero el medio
    /// todavía no se ha cortado. Un fallo ahí anota el `epoch` nuevo, lee la
    /// página aún entera y su relleno entra; la pasada posterior al corte
    /// tiene que echarlo. Sin ella, la página 3 seguiría cacheada después
    /// de dejar de existir.
    #[test]
    fn a_fill_between_the_cache_cut_and_the_storage_cut_does_not_survive() {
        let p = pager(4);
        p.write(3, &marked_page(1)).unwrap();
        p.cache.of(3).lock().truncate(3);
        let seen = p.cache.of(3).lock().lookup(3).unwrap_err();
        let old = p.read_valid_uncached(3);
        p.cache.of(3).lock().fill(3, seen, old);
        assert!(p.is_cached(3), "el hueco existe: el relleno entra antes del corte del medio");
        p.cut_storage(3, 3 * 512).unwrap();
        assert!(!p.is_cached(3), "la pasada posterior al corte tiene que echar la página cortada");
    }

    #[test]
    fn cache_never_grows_past_its_budget() {
        let p = pager(2);
        for n in 0..10 {
            p.write(n, &marked_page(n)).unwrap();
            p.read(n).unwrap();
        }
        // No basta con "<= 2": un `insert` que no hiciera nada con ningún
        // presupuesto (no solo con 0) también pasaría esa comprobación.
        assert_eq!(p.cached_pages(), 2);
        // Las páginas tempranas quedaron fuera; solo sobreviven las dos
        // últimas tocadas.
        for n in 0..8 {
            assert!(!p.is_cached(n), "la pagina {n} deberia haber sido desalojada");
        }
        assert!(p.is_cached(8));
        assert!(p.is_cached(9));
    }

    #[test]
    fn eviction_prefers_the_least_recently_used_entry() {
        let p = pager(2);
        for n in 0..3 {
            p.write(n, &marked_page(n)).unwrap();
        }
        p.read(0).unwrap();
        p.read(1).unwrap();

        // Tocar la página 0 la vuelve la más recientemente usada; la 1
        // queda como la menos usada, aunque la 0 se insertó primero. Un
        // desalojo por mero orden de inserción (FIFO) confundiría esto
        // con "la 0 es la más vieja" y desalojaría la equivocada.
        p.read(0).unwrap();

        p.read(2).unwrap();

        assert_eq!(p.cached_pages(), 2);
        assert!(p.is_cached(0), "la pagina tocada recientemente sobrevive");
        assert!(!p.is_cached(1), "la pagina menos usada se desaloja, no la mas vieja por insercion");
        assert!(p.is_cached(2), "la pagina recien insertada esta presente");
    }

    /// La caché contra un modelo LRU de referencia —un `Vec` en orden de
    /// uso, la implementación lineal de antes— en una secuencia larga de
    /// búsquedas, rellenos, invalidaciones y recortes con un generador fijo.
    /// Tras cada paso, mismas páginas y en el mismo orden de uso; `live`
    /// comprueba además los enlaces de la lista y el mapa.
    #[test]
    fn the_cache_matches_a_reference_lru_model() {
        let page = ValidPage::parse(Arc::from(marked_page(0).into_boxed_slice()), 0).unwrap();
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % n
        };
        for budget in [1usize, 2, 7, 64] {
            let mut c = Cache::new(budget);
            // De la más reciente a la menos reciente, como `live`.
            let mut model: alloc::vec::Vec<PageNo> = alloc::vec::Vec::new();
            for _ in 0..20_000 {
                let n = next(3 * budget as u64 + 3) as PageNo;
                match next(10) {
                    0..=5 => match c.lookup(n) {
                        Ok(_) => {
                            let at = model.iter().position(|&m| m == n).unwrap();
                            model.remove(at);
                            model.insert(0, n);
                        }
                        Err(seen) => {
                            assert!(!model.contains(&n));
                            c.fill(n, seen, page.clone());
                            model.insert(0, n);
                            model.truncate(budget);
                        }
                    },
                    6 => {
                        // Relleno de una página que ya está: solo la refresca.
                        if let Some(&m) = model.last() {
                            c.fill(m, c.epoch, page.clone());
                            model.pop();
                            model.insert(0, m);
                        }
                    }
                    7 | 8 => {
                        c.invalidate(n);
                        model.retain(|&m| m != n);
                    }
                    _ => {
                        c.truncate(n);
                        model.retain(|&m| m < n);
                    }
                }
                assert_eq!(c.live(), model, "presupuesto {budget}");
            }
        }
    }

    #[test]
    fn a_zero_page_budget_disables_caching() {
        let p = pager(0);
        p.write(1, &marked_page(1)).unwrap();
        p.read(1).unwrap();
        assert_eq!(p.cached_pages(), 0);
    }

    /// Vaciar desde fuera (`PageCache::clear`) suelta todas las páginas,
    /// también las de huecos liberados, y la caché sigue funcionando: la
    /// siguiente lectura va al medio, devuelve lo mismo y vuelve a entrar.
    #[test]
    fn clearing_from_outside_releases_every_page() {
        let p = pager(4);
        for n in 1..=3 {
            p.write(n, &marked_page(n)).unwrap();
            p.read(n).unwrap();
        }
        // Una invalidación deja un hueco liberado que aún retiene su página.
        p.write(2, &marked_page(20)).unwrap();
        let handle = p.page_cache();
        assert_eq!(handle.bytes(), 3 * 512);

        handle.clear();
        assert_eq!((handle.bytes(), p.cached_pages()), (0, 0));

        let before = p.pages_read();
        assert_eq!(p.read(2).unwrap().bytes(), &marked_page(20)[..]);
        assert!(p.is_cached(2));
        assert_eq!(handle.bytes(), 512);
        assert_eq!(p.pages_read(), before + 1);
    }

    /// El presupuesto se reparte entero entre los shards, sin perder ni
    /// sumar páginas, y una caché pequeña se queda en un solo shard: la LRU
    /// exacta de siempre, que es lo que comprueban las pruebas de arriba.
    #[test]
    fn shards_split_the_budget_exactly() {
        for (budget, shards) in [(0, 1), (1, 1), (4, 1), (127, 1), (128, 2), (1000, 8), (1024, 16), (5000, 16)] {
            let c = Shards::new(budget);
            assert_eq!(c.shards.len(), shards, "presupuesto {budget}");
            let total: usize = c.shards.iter().map(|s| s.lock().budget).sum();
            assert_eq!(total, budget);
        }
    }

    /// Con varios shards la caché tampoco pasa de su presupuesto, ni en
    /// total ni en ningún shard, las páginas se reparten por todos, y una
    /// reescritura invalida la entrada en el shard que toca: ninguna
    /// lectura posterior ve el contenido viejo.
    #[test]
    fn a_sharded_cache_stays_within_budget_and_invalidates_the_right_shard() {
        let p = pager(256);
        assert_eq!(p.cache.shards.len(), 4);
        for n in 0..2_000 {
            p.write(n, &marked_page(n)).unwrap();
            p.read(n).unwrap();
        }
        assert!(p.cached_pages() <= 256);
        for s in p.cache.shards.iter() {
            let c = s.lock();
            assert!(c.map.len() <= c.budget);
            assert!(c.map.len() > c.budget / 2, "las páginas se reparten por todos los shards");
        }
        assert_eq!(p.pages_read(), 2_000);

        let cached: alloc::vec::Vec<PageNo> = (0..2_000).filter(|&n| p.is_cached(n)).collect();
        assert!(cached.len() > 200);
        for &n in &cached {
            p.write(n, &marked_page(n + 10_000)).unwrap();
            assert!(!p.is_cached(n));
            assert_eq!(p.read(n).unwrap().page().extra(), n + 10_000);
        }
    }

    /// Un pánico con el cerrojo de un shard tomado no deja la caché
    /// inservible ni a medias: el shard se vacía y la lectura siguiente va
    /// al medio y devuelve la página correcta.
    #[test]
    fn a_poisoned_shard_is_emptied_and_keeps_working() {
        let p = pager(4);
        p.write(3, &marked_page(3)).unwrap();
        p.read(3).unwrap();
        assert!(p.is_cached(3));
        let poisoned = std::thread::scope(|s| {
            s.spawn(|| {
                let _guard = p.cache.of(3).lock();
                panic!("pánico a propósito con el cerrojo del shard tomado");
            })
            .join()
        });
        assert!(poisoned.is_err());
        assert!(!p.is_cached(3), "el shard envenenado se vacía");
        assert_eq!(p.read(3).unwrap().page().extra(), 3);
        assert!(p.is_cached(3), "y vuelve a cachear");
    }

    /// Una página aparcada manda sobre el medio y sobre la caché mientras
    /// esté aparcada, y deja de hacerlo en cuanto se descarta: el atajo de
    /// `staged` no puede saltársela ni dejarla visible después.
    #[test]
    fn a_staged_page_shadows_the_medium_only_while_staged() {
        let p = pager(4);
        p.write(5, &marked_page(1)).unwrap();
        assert_eq!(p.read(5).unwrap().page().extra(), 1);
        p.stage(5, &marked_page(2));
        assert_eq!(p.read(5).unwrap().page().extra(), 2);
        p.drop_pending();
        assert_eq!(p.read(5).unwrap().page().extra(), 1);
        p.stage(5, &marked_page(3));
        assert_eq!(p.read(5).unwrap().page().extra(), 3);
        assert_eq!(p.take_pending().len(), 1);
        assert_eq!(p.read(5).unwrap().page().extra(), 1);
    }

    #[test]
    fn file_pages_rounds_down_to_whole_pages() {
        let p = pager(1);
        p.write(4, &marked_page(0)).unwrap();
        assert_eq!(p.file_pages().unwrap(), 5);
    }

    #[test]
    fn file_pages_floors_a_partial_trailing_page() {
        // Fuera de `Pager`, a través del `Storage` subyacente: deja el
        // fichero en 1001 bytes, una página completa (0..512) más una cola
        // parcial de 489 bytes que no llega a formar una página entera. El
        // suelo es correcto porque un `alloc` posterior sobrescribe esa
        // cola con una página completa; lo que este test verifica es que
        // `file_pages` no la cuenta antes de que eso pase.
        let storage = MemStorage::new();
        storage.write_at(1000, &[7]).unwrap();
        let p = Pager::new(Box::new(storage), geometry(), 1);
        assert_eq!(p.file_pages().unwrap(), 1);
    }
}
