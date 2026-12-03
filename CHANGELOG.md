# Changelog

## Sin publicar

### Añadido

- Feature `pq`: envoltorio híbrido post-cuántico de la clave de datos. La
  clave se envuelve con X-Wing (X25519 + ML-KEM-768) para entre 1 y 16 claves
  públicas (`Db::create_for_recipients`), y cualquier destinatario abre la base
  con su clave privada o con un `pq::Decapsulator` que la custodie fuera del
  proceso (`Db::open_with_decapsulator`). Tipos nuevos en `inro::pq`:
  `PublicKey`, `SecretKey` y el trait `Decapsulator`. No garantiza quién creó
  la base: cualquiera con una clave pública puede crear una que la privada
  abra. Ver `docs/criptografia.md` §4.3.
- `Error::InvalidPublicKey`: una clave pública X-Wing que no pasa la
  comprobación de FIPS 203.

### Formato

- Formato 4 (`FORMAT_MAJOR_RECIPIENTS`), solo para las bases con
  destinatarios: esquema `key_wrap` = 1, referencia a los envoltorios en los
  bytes 40..52 de la meta y los envoltorios en páginas propias desde la 3. Las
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
