# Criptografía de inro y la transición post-cuántica

Este documento responde a dos preguntas: qué criptografía usa inro, y qué pasa
con ella cuando existan ordenadores cuánticos capaces de atacarla. El detalle
byte a byte del formato está en `formato-en-disco.md` (secciones 5 y 9); aquí
está el porqué y el plan.

**Resumen.** Todo lo que inro cifra o autentica usa criptografía **simétrica
con claves de 256 bits**. Esa familia no la rompe ningún algoritmo cuántico
conocido: el mejor ataque genérico (Grover) deja una clave de 256 bits con unos
128 bits de seguridad efectiva, que sigue siendo el nivel que se exige hoy. Los
algoritmos que un ordenador cuántico sí rompe (RSA, curvas elípticas: Shor) no
aparecen en el motor por defecto. **inro no necesita cambios para resistir
ataques cuánticos.** El formato está preparado para otros esquemas de
envoltorio de clave (sección 4), y la feature `pq` añade uno: la clave de datos
envuelta para claves públicas con X-Wing (X25519 + ML-KEM-768), híbrido y
post-cuántico desde el principio (sección 4.3).

---

## 1. Inventario de primitivas

| Uso | Primitiva | Clave | Dónde | Frente a un ataque cuántico |
|---|---|---|---|---|
| Cifrado de página (por defecto) | XChaCha20-Poly1305 | 256 bits (clave de datos) | `crypto::seal`/`open` | Resiste (Grover: ~128 bits) |
| Cifrado de página (`--features aes`) | AES-256-GCM-SIV (RFC 8452) | 256 bits (clave de datos) | `crypto::seal`/`open` | Resiste (Grover: ~128 bits) |
| Envoltorio de la clave de datos | ChaCha20-Poly1305, nonce de 12 B | 256 bits (clave maestra) | `crypto::wrap_key`/`unwrap_key` | Resiste |
| Envoltorio a claves públicas (`--features pq`) | X-Wing: X25519 + ML-KEM-768, combinados con SHA3-256 | Pública de 1216 B, privada de 32 B | `pq::seal_blob`/`open_blob` | Resiste mientras ML-KEM-768 resista (sección 4.3) |
| Envoltorio de la clave de datos bajo el secreto X-Wing (`--features pq`) | ChaCha20-Poly1305, nonce de 12 B | 256 bits (secreto compartido) | `crypto::wrap_key_with_ad` | Resiste |
| Sellado de la meta (MAC) | El algoritmo de página, texto plano vacío | 256 bits (clave de datos) | `crypto::seal_meta`/`verify_meta` | Resiste |
| Clave de datos y prefijos de nonce | `/dev/urandom` bajo `std`; el llamante bajo `no_std` | — | `crypto::read_random` | No aplica |
| Detección de escrituras desgarradas | CRC-32 IEEE | — | `crc32.rs` | No es criptografía: no protege frente a nadie |

Implementaciones: `chacha20poly1305` 0.10.1, `aes-gcm-siv` 0.11.1 y `x-wing`
0.1.1 (con `ml-kem` 0.3 y `x25519-dalek` 3), todas de RustCrypto o dalek, en
Rust puro y solo tras feature. Sin `pq`, inro no tiene ninguna primitiva de
clave pública, ni de intercambio de claves, ni de firma. Con `pq` tiene un KEM
(X-Wing) y ninguna firma.

**La longitud de clave la impone el tipo, no una comprobación.** Tanto la
clave maestra como la de datos son `[u8; 32]` (`crypto::Encryption::key`,
`wrap_key`). No existe ninguna vía para abrir o crear una base con una clave
más corta, así que no hay un modo de 128 bits que se pueda elegir por error.

**Lo que inro NO hace con la clave maestra:** no la deriva de una contraseña
(no hay Argon2 ni PBKDF2) ni la transporta. La recibe ya hecha, 32 bytes. Si el
llamante la deriva de una contraseña, la fuerza real es la de esa contraseña,
con o sin ordenadores cuánticos.

---

## 2. Modelo de amenaza cuántico

Dos algoritmos cuánticos importan aquí:

- **Shor** rompe en tiempo polinómico la factorización y el logaritmo
  discreto: RSA, Diffie-Hellman, ECDH (X25519), ECDSA, Ed25519. Es la amenaza
  real y por ella existen los estándares post-cuánticos (FIPS 203 ML-KEM,
  FIPS 204 ML-DSA, FIPS 205 SLH-DSA, de agosto de 2024). **inro no usa ninguno
  de los algoritmos afectados.**
- **Grover** acelera la búsqueda por fuerza bruta de forma cuadrática: una
  clave de *n* bits pasa a costar del orden de 2^(n/2). Con 256 bits quedan
  ~128 bits, y además Grover se paraleliza mal, así que el coste práctico es
  bastante mayor. Por eso las guías (NIST, BSI, ANSSI) dan AES-256 y
  ChaCha20 con claves de 256 bits por válidos frente a ataques cuánticos.

Los tags de 128 bits (Poly1305, POLYVAL) no son un punto débil: falsificar un
tag exige consultas en línea a quien verifica, no búsqueda fuera de línea, y
Grover no ayuda ahí de forma útil.

### «Guardar ahora, descifrar después»

Es el ataque que justifica la prisa: alguien captura hoy datos cifrados y
espera a tener un ordenador cuántico. **Para un fichero de inro no funciona**,
porque todo lo que hay en el disco depende solo de claves simétricas de 256
bits. **Sí funciona contra el camino por el que llega la clave maestra**, que
está fuera de inro (sección 5).

---

## 3. Qué dejaría vulnerable a inro

Solo dos cambios de diseño:

1. **Envolver la clave de datos con una clave pública** (para varios
   destinatarios o custodia de claves). Con X25519 o RSA solos, ese envoltorio
   sí sería el objetivo de «guardar ahora, descifrar después». Existe desde la
   feature `pq`, y por eso es híbrido y post-cuántico desde el principio
   (sección 4.3).
2. **Firmar páginas o metas** con una firma de clave pública. Hoy la
   autenticidad la dan tags simétricos, que no tienen ese problema.

---

## 4. Agilidad criptográfica en el formato

### 4.1 El byte `key_wrap` (meta, byte 32)

Hasta ahora la meta guardaba la clave de datos envuelta en 60 bytes fijos sin
decir con qué esquema. Cambiar de esquema habría obligado a deducirlo de otros
datos o a romper el formato a ciegas. Desde la 0.6.0, el byte 32 de cada ranura de
meta identifica el esquema (`meta::KEY_WRAP_OFF`):

| Valor | Esquema |
|---|---|
| `0` | ChaCha20-Poly1305 bajo la clave maestra simétrica de 256 bits (`meta::KEY_WRAP_SYMMETRIC`) |
| `1` | X-Wing a una o varias claves públicas (`meta::KEY_WRAP_RECIPIENTS`, feature `pq`). Solo en bases con `FORMAT_MAJOR_RECIPIENTS` = 4 (sección 4.3) |
| cualquier otro | Desconocido → `Error::UnsupportedKeyWrap { scheme }` |

Propiedades:

- **No cambia el formato.** El byte era el primero del hueco reservado 32..40,
  que todo fichero del formato 3 ya tenía a cero, así que los ficheros
  existentes se leen exactamente igual y `FORMAT_MAJOR` sigue en 3.
- **Está autenticado.** Queda dentro de la región que cubre el tag de la meta
  (0..108), así que en una base cifrada no se puede cambiar sin la clave de
  datos.
- **Se comprueba antes de desenvolver nada**, sobre la ranura ganadora y sin
  caer a la otra (ver `Meta::load_verified`). Un esquema desconocido sale como
  `UnsupportedKeyWrap`, no como `Decrypt`: «clave incorrecta» sería el
  diagnóstico equivocado para un fichero sano escrito por una versión más
  nueva.

### 4.2 Requisitos para añadir un esquema

Quien añada un esquema (por ejemplo, envoltorio a clave pública post-cuántica)
tiene que cumplir esto. No es opcional: cada punto cierra un fallo concreto. La
sección 4.3 explica cómo los cumple el esquema `1`.

1. **Subir `FORMAT_MAJOR`.** Los lectores de 0.5.1 y anteriores no miran el
   byte 32: intentarían desenvolver con ChaCha20-Poly1305 y dirían «clave
   incorrecta» sobre un fichero sano. Con la versión subida dicen
   `VersionTooNew`, que es lo correcto.
2. **Híbrido, no solo post-cuántico.** Combinar un KEM clásico y uno
   post-cuántico (X25519 + ML-KEM-768, la construcción X-Wing) de modo que
   romper la clave exija romper los dos. ML-KEM es joven; si apareciera un
   fallo en él, X25519 sigue protegiendo hasta que llegue el ordenador
   cuántico, y al revés.
3. **El envoltorio no va en la meta.** Un texto cifrado de ML-KEM-768 mide
   1088 bytes y una clave pública 1184; los 60 bytes de 40..100 no dan. Va en
   una página propia que la meta referencia, y **solo la paga quien activa el
   esquema**: una base con el esquema `0` no crece ni un byte. El objetivo de
   menos de 2 KB para una base recién creada se mantiene para el caso por
   defecto.
4. **El identificador de esquema entra en los datos asociados del
   envoltorio.** El esquema `0` usa datos asociados vacíos y no le hace falta
   (es el único). Con dos o más, atar el identificador impide que un
   envoltorio se interprete bajo otro esquema.
5. **Tras feature y sin `unsafe`.** Sin la feature, el build no enlaza la
   dependencia, igual que hoy `encryption` y `aes`. Antes de elegir crate,
   verificar que funciona en `no_std`, que no tiene `unsafe` sin justificar y
   que sigue FIPS 203 final, no un borrador anterior.

### 4.3 El esquema `1`: X-Wing a claves públicas (feature `pq`)

**Para qué sirve.** La base se crea con las claves públicas de sus
destinatarios (`Db::create_for_recipients`) y se abre con la privada de
cualquiera de ellos (`Db::open_with_decapsulator`). Quien crea no necesita
ningún secreto. Quien abre no tiene por qué tener la privada en el proceso: el
trait `pq::Decapsulator` recibe el texto cifrado y devuelve el secreto
compartido, así que la privada puede vivir en un HSM o en un servicio de
custodia. Con varios destinatarios, lo recomendable es al menos dos: el
operativo y uno de recuperación guardado fuera de línea.

**Cómo funciona.** Al crear se genera una clave de datos aleatoria, igual que
en el esquema `0`. Para cada destinatario:

1. Se encapsula con X-Wing contra su clave pública, con 64 bytes de
   `/dev/urandom` (`EncapsulationKey::encapsulate_deterministic`). Sale un
   texto cifrado de 1120 bytes y un secreto compartido de 32.
2. La clave de datos se envuelve con ChaCha20-Poly1305 bajo ese secreto, con
   datos asociados `"inro/key-wrap/x-wing" || 1 || db_id`.

Al abrir se prueban las entradas en orden. ML-KEM rechaza de forma implícita un
texto cifrado que no es para esa clave (da un secreto aleatorio), así que una
entrada ajena falla al desenvolver y se pasa a la siguiente. Si ninguna abre,
`Error::Decrypt { page: 0 }`, como con una maestra equivocada. Después se
comprueba el tag de la meta con la clave de datos, exactamente igual que en el
esquema `0`.

**Cómo cumple la sección 4.2.**

1. **Versión.** Las bases con este esquema se escriben con
   `FORMAT_MAJOR_RECIPIENTS` = 4; las simétricas siguen en 3 y las leen igual la
   0.5 y la 0.6. Un binario anterior dice `VersionTooNew` sobre una base 4.
   `Meta::load_verified` exige que esquema y versión de la meta (autenticada)
   coincidan en los dos sentidos.
2. **Híbrido.** X-Wing combina los secretos de X25519 y ML-KEM-768 con
   SHA3-256 (borrador `draft-connolly-cfrg-xwing-kem`; la implementación sigue
   el 06 y del 06 al 11 no cambia ningún byte).
3. **Fuera de la meta.** Los envoltorios (`1 + 1180 × n` bytes) van en páginas
   crudas a partir de la 3, saltando la posición definitiva de la meta B. La
   meta guarda en 40..52 la primera página, la longitud y un CRC32
   (`meta::RecipientsRef`). Una base simétrica no crece ni un byte: sigue en
   1536 bytes con páginas de 512.
4. **Esquema en los datos asociados.** Sí, junto con el `db_id`: un envoltorio
   trasplantado de otra base no abre.
5. **Feature y `unsafe`.** Todo tras `pq` (que activa `encryption` y `std`).
   `x-wing`, `ml-kem`, `sha3`, `kem` y `module-lattice` prohíben `unsafe`. Lo
   llevan las piezas de bajo nivel que comparten casi todos los crates de
   RustCrypto: `curve25519-dalek` (backends SIMD), `keccak`, `hybrid-array`,
   `cmov` (selección en tiempo constante) y `cpufeatures`. Es el mismo caso que
   `chacha20`, que ya usaba `unsafe` en sus backends SIMD con la feature
   `encryption`. inro sigue sin `unsafe` propio.

**Tamaño.** 1181 bytes con un destinatario, 2361 con dos, 3541 con tres.
Con páginas de 512 B, una base nueva con dos destinatarios ocupa 4 KB en vez
de 1,5 KB. El tope es `pq::MAX_RECIPIENTS` = 16.

**Integridad de las páginas de envoltorios.** El CRC32 de la meta solo
distingue un medio dañado (`Corrupt { kind: Checksum }` en la página 3) de una
clave equivocada. La autenticidad viene de dos sitios: el AEAD de cada
envoltorio y el tag de la meta, que cubre la referencia y el CRC. Si alguien
cambia un envoltorio y arregla el CRC, el resultado depende de quién abra:

- Otro destinatario, cuya entrada está intacta, desenvuelve la clave de datos,
  el tag de la meta no cuadra y la apertura da `Corrupt { kind: MetaAuth }`.
- El destinatario de la entrada alterada no puede desenvolverla. El tag de la
  meta no llega a comprobarse, porque sin clave de datos no hay con qué, y la
  apertura da `Decrypt { page: 0 }`, igual que con una clave equivocada.

En los dos casos la apertura falla; lo que no siempre se puede es distinguir
la manipulación de una clave que no es destinataria.

**Algoritmo equivocado.** El fichero no guarda el `algorithm` de las páginas,
ni en este esquema ni en el simétrico. Abrir con uno distinto del de la
creación da `Corrupt { kind: MetaAuth }`, el mismo error que una meta
manipulada, porque el tag se comprueba con el algoritmo que se pasa.

**Lo que este esquema NO garantiza: quién creó la base.** Con el esquema `0`,
solo quien tiene la maestra puede fabricar un fichero que abra. Con claves
públicas, cualquiera que tenga la pública de un destinatario puede crear una
base entera, con su propia clave de datos, que la privada abre sin quejarse.
Si quien abre necesita saber quién escribió la base, hace falta firmarla
(ML-DSA, por ejemplo), y eso queda fuera de este esquema.

**Riesgos que se aceptan.**

- `ml-kem` no tiene auditoría independiente (lo dice su README). El diseño
  híbrido es la mitigación: un fallo en ML-KEM deja X25519, que resiste a un
  atacante clásico.
- X-Wing sigue siendo un borrador individual del IETF, no un RFC. Si el RFC
  final cambiara algún byte, haría falta un esquema `2`, no reescribir el `1`.
- Las claves privadas no tienen el mismo tratamiento en todas partes:
  `pq::SecretKey` borra la semilla al soltarse (`zeroize` de `x-wing`), pero la
  clave de datos y los secretos intermedios no se borran, igual que en el
  esquema `0`.

**Fuera de esta versión.** Cambiar los destinatarios de una base existente y
convertir una base simétrica a este esquema. Los dos exigen reescribir los
envoltorios de una base viva y tienen su propio análisis de cortes de
corriente.

---

## 5. Lo que queda fuera de inro y sí está expuesto

inro recibe la clave maestra ya hecha. **El canal por el que llega es la
superficie cuántica real del sistema**, y no se arregla dentro del motor:

- **KMS o servicio de claves por red:** el TLS de ese canal debe negociar el
  intercambio híbrido post-cuántico (`X25519MLKEM768`). Si alguien graba hoy ese
  tráfico con un intercambio clásico, recuperará la clave maestra cuando tenga
  un ordenador cuántico, y con ella todas las bases que proteja.
- **Replicación o sincronización** entre nodos del resto de Syrakon: el mismo
  requisito para el transporte.
- **Integridad de las releases:** las firmas de los artefactos publicados son
  clave pública; cuando el ecosistema (crates.io, Sigstore) ofrezca firmas
  post-cuánticas, adoptarlas.

---

## 6. Plan

| Fase | Qué | Estado |
|---|---|---|
| 0 | Este documento: inventario, modelo de amenaza y requisitos | Hecho |
| 1 | Byte `key_wrap` en la meta, rechazo explícito de esquemas desconocidos | Hecho |
| 2 | Esquema híbrido X25519 + ML-KEM-768 tras feature, según la sección 4.2 | Hecho: feature `pq`, sección 4.3. Pendiente: cambiar destinatarios y convertir bases simétricas |
| 3 | Transporte de la clave maestra y replicación con TLS híbrido | Fuera del motor: responsabilidad de quien integra inro |
