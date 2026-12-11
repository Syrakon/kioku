use crate::PageNo;

/// Todos los errores del motor. `Copy` a propósito: nada de `String` ni de
/// `Box<dyn Error>`, que en IoT cuestan memoria y tamaño de binario.
///
/// `#[non_exhaustive]`: añadir una variante no rompe a quien use la librería.
/// Fuera del crate, un `match` sobre `Error` necesita un brazo `_`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    Io(IoError),
    /// Una página no valida su suma de comprobación o su estructura interna.
    /// Identifica la página concreta para que el llamante pueda decidir entre
    /// reintentar, degradar o recrear la base.
    Corrupt { page: PageNo, kind: CorruptKind },
    /// El fichero no es una base kioku.
    BadFormat,
    /// El fichero usa una versión de formato que este binario no entiende.
    VersionTooNew { found: u16, supported: u16 },
    /// El fichero usa una versión de formato ANTERIOR a la mínima que este
    /// binario sabe leer. Existe desde el cambio de diseño a nonces
    /// aleatorios, que rompe el formato: la disposición de una página
    /// cifrada pasó de `contador (8) || tag (16) || texto cifrado` a
    /// `nonce (24) || tag (16) || texto cifrado`, y la meta dejó de llevar
    /// el techo de contador en los bytes 100..108.
    ///
    /// **Por qué un error y no una lectura "compatible".** Un fichero del
    /// formato 1 SIN cifrar es, byte a byte, estructuralmente legible por
    /// este binario (la diferencia vive toda en las páginas cifradas y en
    /// un campo de la meta que ya no se lee). Aceptarlo dejaría el motor
    /// con dos reglas — "acepto el formato 1 si además no está cifrado" —
    /// y con un fichero cifrado del formato 1 que se abriría sin quejarse
    /// para fallar más tarde y peor: los primeros 8 bytes de cada página
    /// eran un contador y ahora se leen como el principio de un nonce, así
    /// que el descifrado falla como si la clave fuera incorrecta o la
    /// página estuviera manipulada. Rechazar por versión, una sola regla
    /// para todos, dice exactamente lo que pasa.
    ///
    /// **El formato 3 (meta autenticada) añade un motivo que el 2 no
    /// tenía, y es de seguridad, no de comodidad.** Una ranura de meta pasó
    /// de 112 a 152 bytes, con el CRC32 mudándose de 108..112 a 148..152:
    /// leída con la disposición vieja, una ranura nueva falla el CRC, así
    /// que un fichero del formato 3 nunca se malinterpretaría por un
    /// binario del 2. Al revés sí importaría: si este binario aceptara
    /// ficheros del formato 2, existiría una vía de apertura SIN
    /// autenticar, y bastaría bajar el `format_major` de la cabecera —que
    /// no está autenticada, ni puede estarlo: hay que leerla para saber
    /// dónde vive la meta que lleva la clave— para volver a colar metas
    /// falsificadas con solo un CRC32 recalculado. Un rechazo limpio por
    /// versión cierra esa puerta sin tener que autenticar la cabecera.
    VersionTooOld { found: u16, supported: u16 },
    /// Este proceso ya tiene abierto ese mismo fichero (`FileStorage::open`,
    /// comparando rutas CANONICALIZADAS: `./base` y `/abs/base` son la
    /// misma). Dos asas independientes sobre un fichero significan dos
    /// `Db::write_lock` distintos: el escritor único deja de serlo, y el
    /// copy-on-write de dos escritores concurrentes es corrupción — con
    /// cifrado o sin él.
    ///
    /// **Ya no es además un fallo de confidencialidad** (cambio de diseño a
    /// nonces aleatorios). Antes lo era, y era lo peor de los dos daños:
    /// las dos asas arrancaban su contador de nonce desde el mismo
    /// `write_counter` de la meta, así que repartían LOS MISMOS nonces bajo
    /// la misma clave de datos. Ahora cada apertura sortea su propio
    /// prefijo de 16 bytes (`crypto::NonceStream`), así que dos asas no
    /// pueden colisionar aunque este rechazo no existiera. Lo que queda —
    /// la corrupción del árbol por dos escritores copy-on-write — sigue
    /// siendo motivo de sobra para rechazar la segunda asa.
    ///
    /// No cubre un SEGUNDO PROCESO: ver la sección 3.4 de la
    /// especificación. Quien reparta un mismo fichero entre varios procesos
    /// tiene que excluirlos por su cuenta.
    AlreadyOpen,
    /// Ya hay una transacción de escritura en curso en este proceso.
    WriterBusy,
    /// La transacción de escritura anterior entró en pánico mientras tenía
    /// el candado de escritor tomado (p. ej. dentro de un extractor de
    /// índice que no debía entrar en pánico nunca — ver `IndexDef::extract`)
    /// y lo dejó envenenado. A diferencia de `WriterBusy`, este candado
    /// nunca se libera solo: confundir los dos casos bajo el mismo error
    /// dejaría cualquier `begin_write` posterior fallando para siempre con
    /// un mensaje que sugiere "espera y reintenta" cuando la base en
    /// realidad necesita intervención.
    WriterPoisoned,
    /// El extractor registrado no coincide con el que construyó el índice.
    IndexVersionMismatch { id: u8, stored: u32, provided: u32 },
    /// Un índice único ya contiene ese valor indexado.
    DuplicateKey { id: u8 },
    /// El catálogo EN DISCO declara el índice `id` sobre el espacio de
    /// claves `ns`, pero este `Db` no lo tiene registrado: nadie ha llamado
    /// a `define_index` con él desde que se abrió la base. Una escritura
    /// sobre `ns` en ese estado no puede mantener el índice — el extractor
    /// es un puntero a función, código del llamante, y no viaja en el
    /// fichero (ver `IndexDef::encode`, que guarda versión, unicidad, `ns`
    /// y nombre, pero no puede guardar `extract`) — así que el motor sabe
    /// lo bastante para NEGARSE aunque no sepa lo bastante para MANTENER.
    ///
    /// Sin este error, esa escritura seguía adelante por el camino sin
    /// índices: la fila se guardaba sin entrada de índice, o se borraba
    /// dejando la suya huérfana, y la divergencia solo se manifestaba en
    /// otra apertura, la que sí declara sus índices, como una respuesta
    /// EQUIVOCADA de `scan_index` — claves primarias de filas ya borradas y
    /// ausencia de filas recién insertadas. Es un error distinto de
    /// `DeleteRangeIndexed` a propósito: aquí la acción correctora existe y
    /// es concreta — declara tus índices con `define_index` y repite la
    /// operación — mientras que `DeleteRangeIndexed` significa que la
    /// operación no está disponible sobre ese `ns` por mucho que se declare.
    IndexNotDeclared { id: u8, ns: u8 },
    /// `delete_range` sobre un `ns` con índices definidos: el borrado por
    /// rango libera subárboles enteros sin visitar cada entrada (ver el
    /// comentario de `WriteTxn::delete_range`), así que no hay forma barata
    /// de saber qué entradas de índice retirar. Enrutarlo por `delete` clave
    /// a clave sería correcto pero destruiría la garantía de coste que
    /// justifica `delete_range` — justo para el caso de uso, poda diaria por
    /// retención, que más se beneficia de tener también un índice. Fallar
    /// alto y claro es preferible a divergir en silencio.
    ///
    /// **"Con índices definidos" se decide contra el CATÁLOGO en disco**, no
    /// solo contra los `IndexDef` registrados en este `Db` — si no, este
    /// error no llegaba a dispararse nunca en el único proceso donde de
    /// verdad importa: un podador de retención no tiene ningún motivo para
    /// llamar a `define_index` (ni forma de hacerlo: no tiene el extractor),
    /// así que su lista de índices registrados está vacía y `delete_range`
    /// se colaba por el camino sin índices, huerfanando de golpe todas las
    /// entradas del rango. A diferencia de `IndexNotDeclared`, declarar el
    /// índice no cambia el resultado: la operación sigue rechazada.
    DeleteRangeIndexed { ns: u8 },
    /// Escritura por la API pública sobre un espacio de claves RESERVADO al
    /// motor: `CATALOG_NS` (0x00) o cualquiera desde `INDEX_NS_BASE` (0x80)
    /// arriba, que son los árboles de índice.
    ///
    /// `define_index` ya rechazaba definir un índice sobre esos espacios,
    /// pero `put`/`delete`/`delete_range` no comprobaban nada — y ahí estaba
    /// el agujero: como NINGÚN `IndexDef` puede tener un `ns` reservado, la
    /// negativa de `delete_range` (que busca índices declarados sobre `ns`)
    /// nunca saltaba para `ns = INDEX_NS_BASE | id`. Es decir, un
    /// `delete_range(0x80 | id, b"", b"\xff")` **borraba el índice entero
    /// dejando vivas todas las filas**, sin error, y `audit_pages` seguía
    /// devolviendo `true` porque la propiedad de páginas quedaba impecable:
    /// las entradas simplemente ya no estaban.
    ///
    /// El motor escribe en esos espacios por dentro con `put_raw`/
    /// `delete_raw`, que no pasan por aquí, así que cerrar la puerta pública
    /// no le quita nada a él.
    ReservedNamespace { ns: u8 },
    /// Escritura por la API cruda (`put`, `delete`, `delete_range`) sobre un
    /// espacio de claves que el catálogo declara propiedad de una capa
    /// superior — hoy, una tabla o un índice de `ojime`. Esa capa mantiene
    /// invariantes que la API cruda no conoce: la forma de cada fila según su
    /// esquema y las entradas de sus índices, que viven en otro espacio.
    /// Una escritura cruda dejaría el índice divergiendo en silencio, el
    /// mismo defecto que `IndexNotDeclared` cierra para los índices del
    /// núcleo. Leer sigue permitido. Se decide contra el catálogo en disco,
    /// así que rige también en un proceso compilado sin la capa.
    NamespaceOwned { ns: u8 },
    KeyTooLarge { len: u32, max: u32 },
    /// No queda espacio direccionable: el fichero alcanzó 2^32 páginas.
    Full,
    /// El descifrado falló: clave incorrecta o página manipulada.
    Decrypt { page: PageNo },
    /// Comprobación interna, no un fallo del llamante: `WriteTxn::write_page`
    /// detectó que iba a sellar `page` con un número de escritura
    /// (`NonceStream::issued`) que ya se había usado dentro de esta misma
    /// transacción. Con el diseño actual (contador monótono por apertura,
    /// que no rebobina nunca) esto es matemáticamente inalcanzable si el
    /// resto del motor es correcto: convierte la invariante de unicidad del
    /// nonce, de la que depende toda la confidencialidad del cifrado por
    /// página, de una suposición no comprobada a algo que el propio motor
    /// verifica en cada escritura.
    NonceReuse { page: PageNo },
    /// El flujo de nonces de esta apertura se agotó y no hay forma de
    /// renovarlo. Solo alcanzable bajo `no_std` con AES-256-GCM-SIV: su
    /// nonce de 12 bytes deja un campo de contador de 32 bits, así que a
    /// las 2^32 escrituras de página de una misma apertura hace falta un
    /// prefijo aleatorio nuevo — bajo `std` se sortea de `/dev/urandom` y
    /// esto no llega a ocurrir, pero sin sistema operativo no hay de dónde
    /// sortearlo y el llamante solo aportó un prefijo. Fallar aquí es lo
    /// correcto: la alternativa sería repetir un nonce en silencio. Ver
    /// `crypto::NonceStream::next`.
    NonceExhausted,
    /// La meta dice que la clave de datos va envuelta con un esquema que
    /// este binario no conoce (`meta::KEY_WRAP_OFF`). Existen el simétrico
    /// (`meta::KEY_WRAP_SYMMETRIC`) y el de destinatarios
    /// (`meta::KEY_WRAP_RECIPIENTS`); cualquier otro valor viene de una
    /// versión más nueva del motor o de una ranura manipulada.
    ///
    /// Error propio y no `Decrypt`: con el esquema equivocado el
    /// desenvoltorio fallaría igual, pero diría "clave incorrecta" sobre un
    /// fichero que puede estar perfectamente sano.
    ///
    /// También es el error de abrir una base por la vía que no corresponde
    /// a su esquema: `Db::open` sobre una base con destinatarios
    /// (`scheme: 1`, ver `meta::KEY_WRAP_RECIPIENTS`) o
    /// `Db::open_with_decapsulator` sobre una simétrica (`scheme: 0`). Y el
    /// de abrir una base con destinatarios en un build sin la feature `pq`.
    UnsupportedKeyWrap { scheme: u8 },
    /// Una clave pública que no decodifica. En `pq::PublicKey::from_bytes`,
    /// la parte ML-KEM-768 no pasa la comprobación de FIPS 203. En
    /// `pq::VerifyingKey::from_bytes`, la parte Ed25519 no es un punto válido
    /// o es de orden pequeño.
    InvalidPublicKey,
    /// La firma del creador de una base con destinatarios no verifica con la
    /// clave que se ha dado a `Db::open_with_decapsulator`: la base no la
    /// creó esa clave, o alguien cambió el bloque de envoltorios y arregló
    /// su CRC (un daño accidental lo para antes el CRC, con `Corrupt`). No se
    /// puede distinguir un caso del otro.
    ///
    /// También al crear (`Db::create_for_recipients`), si el `pq::Signer`
    /// devuelve una firma que no verifica con su propia clave de
    /// verificación. En ese caso no se escribe nada.
    BadSignature,
    /// `pq::SigningKey` no pudo calcular la firma ML-DSA-65: el muestreo de
    /// rechazo de FIPS 204 agotó sus intentos. La probabilidad es
    /// despreciable; volver a intentarlo sortea otra aleatoriedad. Al crear,
    /// no se escribe nada.
    SigningFailed,
    /// Dimensión fuera del rango que admite la cuantización: cero, o más de
    /// `quant::MAX_DIM`.
    InvalidDimension { dim: u32 },
    /// Un vector o un búfer de salida no tiene la longitud que pide la
    /// dimensión con la que se construyó el cuantizador.
    DimensionMismatch { expected: u32, found: u32 },
    /// El vector trae `NaN` o un infinito. Se rechaza en la entrada: un solo
    /// `NaN` envenena la norma, los factores del código y cualquier
    /// distancia que se calcule después contra él.
    NonFiniteVector,
    /// Un código guardado no mide lo que su dimensión exige. Es corrupción o
    /// un código de otra colección, nunca algo que se pueda leer a medias.
    CodeLength { expected: u32, found: u32 },
    /// Bits por coordenada del código RaBitQ fuera de `1..=max`
    /// (`quant::exrabitq::MAX_BITS`).
    InvalidCodeBits { bits: u8, max: u8 },
    /// Vector nulo con métrica coseno: su dirección no está definida.
    ZeroVector,
    /// La base es un fichero kioku válido pero no tiene la META de una
    /// colección (o le falta un campo obligatorio).
    NotACollection,
    /// La colección se escribió con una versión de esquema más nueva que la
    /// que entiende este binario.
    SchemaTooNew { found: u32, supported: u32 },
    /// La colección es de un esquema anterior que este binario ya no lee.
    /// No hay migración: el esquema 2 se fijó antes de que hubiera bases en
    /// uso. `supported` es el más antiguo que se lee.
    SchemaTooOld { found: u32, supported: u32 },
    /// Búsqueda sobre varias bases con modelos, dimensiones o métricas
    /// distintos: sus puntuaciones no son comparables. `a` y `b` son las
    /// posiciones de las dos bases en la lista que se pasó.
    ModelMismatch { a: u32, b: u32 },
    /// El tamaño de página no deja guardar en línea un vector int8 de esta
    /// dimensión (iría a overflow, una página entera por vector).
    PageTooSmall { need: u32, have: u32 },
    /// Ya existe una fuente con esa URI. Para sustituirla está
    /// `Collection::replace_source`.
    SourceExists,
    /// Un registro de la colección no se puede decodificar: corrupción o un
    /// fichero escrito por otra cosa. `ns` es el espacio de claves.
    CorruptRecord { ns: u8 },
    /// `Collection::train` necesita los vectores int8 guardados: la colección
    /// está vacía o se creó sin re-rank (`diseno-vectorial.md` §4.3).
    TrainNeedsVectors,
    /// `Collection::compact_into` sobre una base con catálogo (índices o
    /// espacios reclamados por otra capa, como ojime): la copia no sabe
    /// rehacerlo, y copiar sin él dejaría índices incompletos.
    CatalogInUse,
    /// Búsqueda léxica en una base creada sin índice léxico
    /// (`CollectionOpts::lexical`). `base` es su posición en la lista.
    LexicalDisabled { base: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    NotFound,
    PermissionDenied,
    UnexpectedEof,
    WriteZero,
    Other(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorruptKind {
    Checksum,
    PageType,
    SlotOffset,
    CellBounds,
    FreelistLoop,
    /// El descenso del árbol superó la profundidad máxima legítima sin
    /// alcanzar una hoja: un ciclo de punteros a hijos, no un árbol válido.
    TreeLoop,
    /// El recorrido de una cadena de páginas de overflow (tarea 13) superó
    /// el número de páginas que le corresponden sin terminar: un ciclo en
    /// los punteros `next`, no una cadena válida. Ni `FreelistLoop` ni
    /// `TreeLoop` encajan: no es la lista de libres ni el descenso del
    /// árbol, es un tercer tipo de cadena de punteros con su propio
    /// recorrido acotado.
    OverflowLoop,
    MetaMismatch,
    /// Una meta-ranura COMPLETA (su CRC32 cuadra con sus propios bytes) que
    /// no lleva el tag de autenticación que le corresponde bajo la clave de
    /// datos de esta base. Solo alcanzable en una base CIFRADA: sin clave no
    /// hay nada con lo que autenticar (ver `meta::MetaSeal`).
    ///
    /// **Distinto de `Checksum`, y el distingo es toda la señal.** Una
    /// ranura desgarrada por un corte de corriente falla el CRC —los bytes
    /// que hay en el plato son mitad de una meta y mitad de otra, y ningún
    /// CRC certifica esa mezcla— y el motor la descarta en silencio para
    /// montar por la otra ranura: es exactamente el fallo que el diseño de
    /// dos ranuras existe para absorber. Una ranura que SÍ cuadra su CRC es,
    /// por construcción, una ranura entera: nadie la desgarró. Que además no
    /// autentique significa que alguien calculó ese CRC sobre un contenido
    /// que la clave no avala — manipulación, no un fallo del medio — y por
    /// eso `Db::open` se detiene aquí en vez de caer a la otra ranura. Ver
    /// `Meta::load_verified`.
    MetaAuth,
}

pub type Result<T> = core::result::Result<T, Error>;
