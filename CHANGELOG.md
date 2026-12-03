# Changelog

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
