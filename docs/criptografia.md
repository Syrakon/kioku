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
aparecen en ninguna parte del motor. **inro no necesita cambios para resistir
ataques cuánticos.** Lo que sí se ha preparado es el formato, para poder añadir
otro esquema de envoltorio de clave sin romper nada (sección 4).

---

## 1. Inventario de primitivas

| Uso | Primitiva | Clave | Dónde | Frente a un ataque cuántico |
|---|---|---|---|---|
| Cifrado de página (por defecto) | XChaCha20-Poly1305 | 256 bits (clave de datos) | `crypto::seal`/`open` | Resiste (Grover: ~128 bits) |
| Cifrado de página (`--features aes`) | AES-256-GCM-SIV (RFC 8452) | 256 bits (clave de datos) | `crypto::seal`/`open` | Resiste (Grover: ~128 bits) |
| Envoltorio de la clave de datos | ChaCha20-Poly1305, nonce de 12 B | 256 bits (clave maestra) | `crypto::wrap_key`/`unwrap_key` | Resiste |
| Sellado de la meta (MAC) | El algoritmo de página, texto plano vacío | 256 bits (clave de datos) | `crypto::seal_meta`/`verify_meta` | Resiste |
| Clave de datos y prefijos de nonce | `/dev/urandom` bajo `std`; el llamante bajo `no_std` | — | `crypto::read_random` | No aplica |
| Detección de escrituras desgarradas | CRC-32 IEEE | — | `crc32.rs` | No es criptografía: no protege frente a nadie |

Implementaciones: `chacha20poly1305` 0.10.1 y `aes-gcm-siv` 0.11.1, ambas de
RustCrypto, en Rust puro y solo tras feature. inro no tiene ninguna primitiva
de clave pública, ni de intercambio de claves, ni de firma.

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

Solo dos cambios de diseño, y ninguno existe hoy:

1. **Envolver la clave de datos con una clave pública** (para varios
   destinatarios, custodia de claves, o un nodo que escribe y no puede leer).
   Con X25519 o RSA, ese envoltorio sí sería el objetivo de «guardar ahora,
   descifrar después». Si se añade, tiene que ser post-cuántico desde el
   principio (sección 4.2).
2. **Firmar páginas o metas** con una firma de clave pública. Hoy la
   autenticidad la dan tags simétricos, que no tienen ese problema.

---

## 4. Agilidad criptográfica en el formato

### 4.1 El byte `key_wrap` (meta, byte 32)

Hasta ahora la meta guardaba la clave de datos envuelta en 60 bytes fijos sin
decir con qué esquema. Cambiar de esquema habría obligado a deducirlo de otros
datos o a romper el formato a ciegas. Desde la versión posterior a 0.5.1, el byte 32 de cada ranura de
meta identifica el esquema (`meta::KEY_WRAP_OFF`):

| Valor | Esquema |
|---|---|
| `0` | ChaCha20-Poly1305 bajo la clave maestra simétrica de 256 bits (`meta::KEY_WRAP_SYMMETRIC`). El único que existe |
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

### 4.2 Requisitos para añadir un segundo esquema

Quien añada un esquema (por ejemplo, envoltorio a clave pública post-cuántica)
tiene que cumplir esto. No es opcional: cada punto cierra un fallo concreto.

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
| 2 | Esquema híbrido X25519 + ML-KEM-768 tras feature, según la sección 4.2 | Solo si aparece un caso que necesite clave pública |
| 3 | Transporte de la clave maestra y replicación con TLS híbrido | Fuera del motor: responsabilidad de quien integra inro |
