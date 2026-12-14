# Changelog

## Sin publicar (kioku)

### Formato

- Esquema de colección 4: con re-rank, los int8 van en una región plana
  (espacio `0x0D` REGION) en vez de uno por id en VECS. Cada página de región
  es un valor de exactamente una página de overflow. La dimensión deja de
  estar limitada por el tamaño de página: antes, con re-rank, D ≤ ~8.100; ahora
  llega a `MAX_DIM`. Un binario anterior dice `SchemaTooNew` sobre una base 4.
  Las bases 2 y 3 se siguen leyendo y escribiendo con VECS. Las bases sin
  re-rank se siguen creando con el esquema 2 o 3. Ver
  `docs/diseno-vectorial.md` §9.
- Esquema de colección 5: códigos RaBitQ de 2 a 4 bits por coordenada
  (`CollectionOpts::code_bits`, guardado en META). El código de 1 bit va
  delante sin cambios; detrás, los planos de bits bajos y un `f32`. Solo se
  escribe con `code_bits > 1`; con 1 bit la base sigue siendo del esquema
  2, 3 o 4. Ver `docs/diseno-vectorial.md` §4.4 y §9.
- `Collection::train` puede pasar una base del esquema 4 al 5 al subir sus
  bits (`TrainOpts::disk_bits`), y desde entonces los binarios anteriores no
  la abren.

### Añadido

- `RERANK_RAM_MAX` y `Collection::set_rerank_ram_max`: por encima de ese
  tamaño, los int8 no se cargan en RAM y el re-rank lee cada candidato de la
  región.
- `CollectionOpts::code_bits` y `quant::exrabitq` (RaBitQ extendido). Por
  defecto `⌈384 / padded_dim(D)⌉` bits, entre 1 y 4: 3 a D = 128, 2 a 192 y
  256, 1 desde 384. El escaneo sigue sobre el bit alto; los demás afinan la
  estimación y la cota de los candidatos antes del re-rank. A D = 128 con
  100.000 vectores: de 719 a 31 re-ranks por consulta con el mismo recall,
  ~810 → ~3.900 consultas/s con el int8 leído del almacenamiento y +2 % con
  el int8 en RAM. Sin re-rank, el recall sube mucho (~0,26 → ~0,70 en
  `tests/code_bits.rs`).
- `TrainOpts::disk_bits` (2 por defecto): al entrenar IVF, si los int8 no
  caben en RAM (`count × int8 > rerank_ram_max`), los códigos de menos bits
  se suben a esos. A D = 768 con 100.000 vectores y el int8 leído del
  almacenamiento, ~1.130 → ~2.500 consultas/s con el mismo recall. Nunca se
  bajan; `disk_bits: 1` lo desactiva. `TrainReport::code_bits` dice con
  cuántos quedó.
- `Collection::code_bits`: los bits vigentes del código, leídos de META.
- `Error::InvalidCodeBits`, al crear con `code_bits` o entrenar con
  `disk_bits` fuera de `1..=4`.
- `profile::Phase::Refine` y `profile::Count::Refined`.

### Cambiado

- **Bases grandes con modelos como e5.** El grafo, que se elegía solo desde
  200.000 vectores, daba recall@10 de 0,61 con 600.000. Ahora centra la
  consulta en el eje de los datos y entra también por los 32 centroides más
  cercanos (0,79 con el mismo `ef`, más que el HNSW de FAISS). Si los
  vectores están muy concentrados en una dirección, `IndexKind::Auto` sigue
  con el IVF hasta `CONCENTRATED_GRAPH_THRESHOLD` (un millón; 0,984 en esos
  datos) y el grafo usa `ef` 1.024 por defecto (`CONCENTRATED_EF`; 0,958). Los
  grafos ya guardados se leen y ganan las entradas sin reentrenar; los nuevos
  de coseno y producto escalar (`KHG2`) no los leen los binarios anteriores.
- **Recall con modelos que concentran los vectores**, como la familia e5. Con
  `multilingual-e5-base`, el recall@10 por defecto sube de 0,84–0,95 a
  0,95–0,98 con 100.000 vectores, y el tiempo por consulta baja a algo más de
  la mitad. El formato no cambia. Ver `docs/diseno-vectorial.md` §5.5.
  - Con coseno, las listas IVF se eligen por `2⟨c, q⟩ − ‖c‖²/2`.
  - Los vectores int8 nuevos se guardan con la escala que conserva su norma
    (`quant::int8::encode_keeping_norm`). Los ya escritos valen igual.
  - La consulta se centra en cada lista cuando eso acorta la cota.
  - `ivf::default_nprobe` desde D = 768 pasa de `⌈2·nlist/9⌉` a, como
    mínimo, `⌈nlist/5⌉ + 16`.
- **RAM por base abierta:** de ~94 a ~14 KiB recién abierta, y a menos de la
  mitad tras buscar en bases pequeñas. La caché de páginas ya no se reserva al
  abrir, y lo que se carga en el índice en RAM no se guarda también en ella.
  Ver `docs/diseno-vectorial.md` §3.
- `Info` pierde `code_bits`, que `train` puede cambiar con la base abierta:
  se lee con `Collection::code_bits`.

- **Las colecciones nuevas de D < 384 se crean con el esquema 5** por el
  valor por defecto de `code_bits`, y los binarios anteriores no las abren.
  `code_bits: 1` mantiene el comportamiento anterior.
- `Collection::create_with` ya no falla con `PageTooSmall` cuando el int8 no
  cabe en línea en la página: con la región plana cualquier página sirve.
  `required_page_size` pasa a ser una recomendación.

## 0.8.0

> **`ojime` es experimental.** Su API puede cambiar en una versión menor. El
> formato de las filas y de los registros del catálogo queda descrito en
> `docs/ojime.md` §4 y §5.

### Añadido

- Feature `ojime`, desactivada por defecto y sin dependencias: un esquema tipado y
  un lenguaje de consultas pequeño sobre el núcleo clave-valor
  (`inro::ojime::{Schema, Statement, Row, Value}`). Cada sentencia se compila una
  vez a una sola primitiva (`get`, `scan`, el scan de un índice, `put` o
  `delete_range`), y lo que tendría que leer fuera de un rango de clave solo
  compila si se escribe `filter` o `all`. Las filas se guardan sin ninguna
  sobrecarga por fila. `Schema::attach` guarda en el catálogo un registro por
  tabla y por índice y, en cada apertura, comprueba que el esquema declarado
  coincide con el guardado. Los índices declarados en el esquema se mantienen
  en la misma transacción. Diseño y medidas en `docs/ojime.md`.
- `Error::NamespaceOwned`: `put`, `delete` y `delete_range` crudos fallan
  sobre un espacio de claves que una capa superior (hoy, `ojime`) reclama en el
  catálogo. Leer sigue permitido. Así una escritura cruda no puede dejar
  desfasados los índices de `ojime`.

## 0.7.1

### Documentación

- docs.rs genera la documentación con las features `aes` y `pq`, así que
  `inro::pq` y las APIs de cifrado aparecen. En la 0.7.0 solo salían las
  features por defecto. El código no cambia.

## 0.7.0

> **`pq` es experimental.** X-Wing sigue siendo un borrador del IETF y
> `ml-kem` y `ml-dsa` no tienen auditoría. El formato 4 puede cambiar en una
> versión futura sin camino de migración. Las bases simétricas y sin cifrar
> (formato 3) no se ven afectadas.

### Añadido

- Feature `pq`: envoltorio híbrido post-cuántico de la clave de datos. La
  clave se envuelve con X-Wing (X25519 + ML-KEM-768) para entre 1 y 16 claves
  públicas (`Db::create_for_recipients`), y cualquier destinatario abre la base
  con su clave privada o con un `pq::Decapsulator` que la custodie fuera del
  proceso (`Db::open_with_decapsulator`). Tipos nuevos en `inro::pq`:
  `PublicKey`, `SecretKey` y el trait `Decapsulator`. Ver
  `docs/criptografia.md` §4.3.
- Firma obligatoria del creador en las bases con destinatarios: Ed25519 +
  ML-DSA-65, y tienen que verificar las dos. `Db::create_for_recipients`
  recibe un `pq::Signer` y `Db::open_with_decapsulator` la
  `pq::VerifyingKey` del creador, y comprueba la firma antes de desencapsular
  nada. Así una base fabricada con la clave pública de un destinatario no se
  abre. Tipos nuevos en `inro::pq`: `SigningKey`, `VerifyingKey` y el trait
  `Signer`, para dejar la clave de firma en un HSM.
- `Error::InvalidPublicKey`: una clave pública X-Wing que no pasa la
  comprobación de FIPS 203, o una clave de verificación cuya parte Ed25519
  no es válida o es de orden pequeño.
- `Error::BadSignature`: la firma del creador no verifica con la clave dada,
  o el `pq::Signer` devolvió al crear una firma que no verifica con su propia
  clave.
- `Error::SigningFailed`: `pq::SigningKey` no pudo calcular la firma
  ML-DSA-65 (probabilidad despreciable; reintentar sortea otra
  aleatoriedad).

### Formato

- Formato 4 (`FORMAT_MAJOR_RECIPIENTS`), solo para las bases con
  destinatarios: esquema `key_wrap` = 1, referencia a los envoltorios en los
  bytes 40..52 de la meta y los envoltorios, seguidos de la firma del creador,
  en páginas propias desde la 3. Las
  bases simétricas y sin cifrar siguen en el formato 3, sin cambiar ni un
  byte, y la 0.5 y la 0.6 las siguen leyendo. Un binario anterior dice
  `VersionTooNew` sobre una base 4. Detalles en `docs/formato-en-disco.md`
  §5.2.1.

## 0.6.0

### Cambios que rompen compatibilidad

- `Error` es ahora `#[non_exhaustive]`. Fuera del crate, un `match` sobre
  `Error` necesita un brazo `_`. A cambio, las variantes futuras ya no
  romperán compatibilidad.
- Nueva variante `Error::UnsupportedKeyWrap { scheme }`: la base usa un
  esquema de envoltorio de clave que esta versión no conoce.

### Formato

- El byte 32 de cada ranura de meta identifica el esquema de envoltorio de la
  clave de datos (`meta::KEY_WRAP_OFF`). El único esquema es `0`
  (`KEY_WRAP_SYMMETRIC`). Ese byte ya valía cero en todos los ficheros del
  formato 3, así que los ficheros existentes se leen igual y `FORMAT_MAJOR`
  sigue en 3. Detalles en `docs/criptografia.md` §4.
