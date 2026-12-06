# kioku: datos básicos

Resumen corto para poner en contexto a otra persona o a otra IA. El detalle
está en `diseno-vectorial.md`.

## Qué es

Motor de base de datos vectorial embebido, en Rust puro. Es la memoria de
**griu**, una IA local. Guarda cada embedding junto con el texto del que sale
y su procedencia, así que toda respuesta se puede rastrear hasta su fuente. Es
un fork de **inro** (motor clave-valor de mínimo consumo) y mantiene su
criterio: gastar lo menos posible de disco, RAM y CPU.

## Forma de uso

- Muchas bases pequeñas en vez de una grande: una por proyecto y otra por
  tema dentro de él.
- Cada base tiene hasta unos 100.000 vectores. Una base es un fichero y una
  colección.
- Una consulta busca solo en las bases que le importan y aplica un umbral de
  relevancia: si nada es lo bastante relevante, no devuelve nada.

## Diseño

- **Búsqueda.** Códigos RaBitQ de 1 bit sobre una rotación aleatoria
  estructurada. Los candidatos se re-rankean con vectores int8 en el espacio
  rotado. Admite cualquier dimensión.
- **Índice.** Búsqueda plana por defecto. Las bases grandes usan IVF:
  - el entrenamiento es explícito, nunca automático, y `train_advised()`
    avisa de cuándo conviene;
  - cada lista invertida es un rango contiguo de claves en el B+tree.
- **Modelo de embedding fijado** en cada base. Una dimensión o un modelo
  distintos dan error, no basura silenciosa.
- **Motor heredado de inro.** B+tree copy-on-write, free list, transacciones
  de un solo escritor con lectores sin bloqueo, borrado de rangos y cifrado
  autenticado por página como opción.
- **Restricciones.** Cero dependencias de runtime por defecto. `unsafe` está
  prohibido en todo el crate y no se usa SIMD.
- **Features opcionales.** `aes`, `pq` (envoltura de claves post-cuántica,
  experimental) y `ojime` (esquema tipado con un lenguaje de consulta
  pequeño).

## API principal (`src/collection/`)

- `Collection::create` / `open`, con `CollectionOpts::new(model, dim, metric)`.
- Insertar, reemplazar y borrar por fuente.
- `search` sobre una base, y `search(&[&Collection], …)` sobre varias a la
  vez.
- `SearchOpts` con umbral; cada `Hit` lleva su procedencia.
- `stats`, `train_advised` y un comprobador de invariantes.
- `Budget::new(limit)` y `.with_budget(&b)` para un límite de RAM compartido
  entre las bases abiertas. Por defecto no hay límite.

## Cifras

Ryzen 7 3700X, 100.000 vectores, IVF con nprobe 40, caché de 1.024 páginas
por base:

| D | p50 | consultas/s, 1 hilo | consultas/s, 8 hilos | recall@10 |
|---|---|---|---|---|
| 384 | 0,65 ms | ~1.500–1.800 | ~10.700 | 0,991 |
| 768 | 0,84 ms | ~1.170–1.400 | ~8.800 | 0,992 |
| 1024 | 1,10 ms | ~900–1.030 | ~6.900 | 0,994 |

- **Objetivo:** ≥1.000 consultas/s por hilo. D=1024 queda justo en el
  límite.
- **IVF frente a plana:** a 100.000 vectores, 5 ms con IVF frente a 28 ms en
  plana. A 20.000 vectores el IVF ya es 4–5 veces más rápido.
- **Disco:** ~1 KB por vector a D=768.
- **RAM por base:**
  - abrir una base cuesta ~94 KiB fijos;
  - sin límite, cada base acaba reteniendo ~887 KiB, y el 84 % es caché de
    páginas, casi todo int8 del re-rank.

## Muchas bases bajo un límite de RAM

1.000 bases × 2.000 vectores, D=384, acceso de Zipf, 1 hilo:

- Con límite, primero se suelta la caché de páginas de las bases ociosas, en
  orden LRU. Solo si no basta se suelta su índice en RAM.
- Con el 50 % de la RAM: de 5.987 a 7.191 consultas/s.
- Con el 25 %: de 4.884 a 5.933 consultas/s.
- Con el 5–10 %: solo un +3–4 %.

## Pendiente

- Decidir si el paso a IVF debe ser automático y si se baja `ivf_threshold`.
- Elegir el modelo de embedding de griu.
- Medir con varios hilos y con D=768 en el escenario de muchas bases.
