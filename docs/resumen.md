# kioku: estado para empezar con griu

Resumen para poner en contexto a otra persona o a otra IA antes de integrar
kioku en griu. El detalle está en `diseno-vectorial.md`; el benchmark contra
otros motores, en `bench/rivales/README.md`.

## Qué es

Motor de base de datos vectorial embebido, en Rust puro. Es la memoria de
**griu**, una IA local. Guarda cada embedding junto con el texto del que sale
y su procedencia, así que toda respuesta se puede rastrear hasta su fuente. Es
un fork de **inro** (motor clave-valor de mínimo consumo) y mantiene su
criterio: gastar lo menos posible de disco, RAM y CPU.

## Forma de uso prevista

- Muchas bases pequeñas en vez de una grande: una por proyecto y otra por
  tema dentro de él.
- Una base es un fichero y una colección, de hasta unos 100.000 vectores.
- Una consulta busca solo en las bases que le importan y aplica un umbral de
  relevancia: si nada es lo bastante relevante, no devuelve nada.

## Qué espera kioku de quien lo usa

kioku no sabe nada del modelo de embedding: recibe vectores `f32` ya
calculados. Lo que griu tiene que darle o decidir:

- **Al crear una base:** un nombre de modelo (texto libre), la dimensión
  (cualquiera) y la métrica (`Cosine`, `Dot` o `L2`). Quedan fijados: insertar
  o buscar con otra dimensión da error, y buscar a la vez en bases con modelo,
  dimensión o métrica distintos da `ModelMismatch`, porque sus puntuaciones no
  serían comparables.
- **Cambios del modelo con el mismo nombre:** `set_probe(embedding)` guarda el
  embedding de un texto canónico; más tarde, `probe_similarity(embedding)`
  compara con el que produce el modelo actual. Qué umbral aceptar lo decide
  griu.
- **Umbral de relevancia:** `set_default_min_score` por base, o
  `SearchOpts::min_score` por consulta. Depende del modelo, así que lo calibra
  griu; kioku no lo adivina.
- **Cuándo entrenar el IVF:** el entrenamiento es explícito. `train_advised()`
  dice cuándo conviene (al pasar de `ivf_threshold`, 20.000 vectores por
  defecto, o cuando la base ha doblado su tamaño desde el último
  entrenamiento), y griu llama a `train`. Por debajo del umbral la búsqueda es
  plana: recorre toda la base.
- **Búsqueda léxica:** si la base se crea con `CollectionOpts { lexical:
  true, .. }`, kioku indexa también `Chunk::text` con BM25. No se puede
  activar después.
- **RAM:** si griu abre muchas bases a la vez, un `Budget` compartido acota la
  RAM total. Sin él no hay límite.

## API principal (`src/collection/`)

```rust
let c = Collection::create(storage, CollectionOpts::new("modelo", dim, Metric::Cosine))?;
let c = Collection::open(storage)?.with_budget(&budget);   // budget opcional

// Escritura por fuente (un documento, un fichero, una URL...)
let src = SourceRef { uri: "docs/a.md", content_hash, indexed_at };
let ids = c.insert(&src, &[Chunk { embedding: &v, text: "…", span: (0, 120) }])?;
c.replace_source(&src, &chunks)?;   // reindexar un documento de forma atómica
c.delete_source("docs/a.md")?;
c.delete(id)?;

// Búsqueda en una base o en varias a la vez
let hits = c.search(&q, &SearchOpts { k: 8, min_score: None, nprobe: None })?;
let hits = kioku::search(&[&a, &b], &q, &opts)?;
// Hit { base, id, score, uri, chunk, span, text, content_hash, indexed_at }

// Búsqueda léxica BM25 (solo bases creadas con `lexical: true`)
let hits = c.search_text("parseKeyValue E4021", 8)?;
let hits = kioku::search_text(&[&a, &b], "retry policy", 8)?;

// Híbrida: vectorial + BM25 fundidas por posición (RRF). `score` es el RRF.
let hits = c.search_hybrid(&q, "retry policy E4021", &HybridOpts { k: 8, ..HybridOpts::default() })?;
let hits = kioku::search_hybrid(&[&a, &b], &q, "retry policy", &HybridOpts::default())?;

c.stats()?; c.train_advised()?; c.train(&TrainOpts::default())?; c.check()?;
```

## Diseño

- **Búsqueda.** Códigos RaBitQ de 1 bit sobre una rotación aleatoria
  estructurada; los candidatos se re-rankean con vectores int8. La poda usa
  cotas de error, así que el número de re-ranks lo decide la cota, no una
  constante.
- **Índice.** Plano por debajo de `ivf_threshold`; IVF por encima, con cada
  lista invertida como rango contiguo de claves en el B+tree.
- **Motor heredado de inro.** B+tree copy-on-write, free list, transacciones
  de un solo escritor con lectores sin bloqueo, borrado de rangos y cifrado
  autenticado por página como opción.
- **Restricciones.** Dependencias de runtime por defecto: `wide`, para SIMD
  con API segura, y en x86_64 `safe_arch`, que ya llega con `wide`
  (precarga y `pclmulqdq`). `unsafe` prohibido en todo el crate.
  `.cargo/config.toml` compila para x86-64-v3 (AVX2) más `pclmulqdq`.
- **Al estilo de FAISS** (`diseno-vectorial.md` §15): escaneo FastScan en
  bloques de 32 códigos, y los int8 del re-rank en RAM.
- **Features opcionales.** `aes`, `pq` (envoltura de claves post-cuántica,
  experimental) y `ojime` (esquema tipado con un lenguaje de consulta
  pequeño).

## Cifras con embeddings reales

Medido el 2026-12-06 y 07 con embeddings MiniLM reales (D=384) de DBpedia, en
un Ryzen 7 3700X, 1 hilo y caché del sistema operativo caliente.

**Una base de 100.000 vectores**, IVF de 316 listas, con SIMD, FastScan y
re-rank en RAM (2026-12-09, recall@8 con `k` = 8):

| `nprobe` | recall@8 | consultas/s |
|---|---|---|
| **53 (por defecto, `nlist/6`)** | **0,950** | **~4.000; 8.700–8.900 tras §15.1** |
| 80 | 0,964 | ~3.450 |
| 160 | 0,981 | ~2.400 |
| 316 (todas) | 0,994 | ~1.380 |

Antes de esos cambios, con `nprobe` por defecto daba ~1.020 consultas/s, y
con 316, ~355.

- El recall perdido es de la partición IVF, no de la cuantización: con todas
  las listas da 0,994.
- Más recall se pide por consulta con `SearchOpts::nprobe`.
- **Bases de menos de 20.000 vectores no usan IVF:** se recorren enteras y
  el recall queda en torno a 0,99. Es el caso normal de griu.

**Frente a sqlite-vec y LanceDB** (`bench/rivales/`):

- **Una base de 100.000:** kioku daba 1,3–3 veces las consultas/s de LanceDB
  a igual recall, antes de §15, que las multiplica por ~3,7. Usaba 14 MiB de
  RAM frente a 104–127 MiB; con el re-rank en RAM son ~39 MiB más (sin
  volver a medir). Ocupa 607 bytes de disco por vector frente a 1.566–2.359. sqlite-vec es búsqueda exacta: recall 1,0,
  pero 18 consultas/s.
- **1.000 bases de 200 vectores** (2026-12-14): ~20.000 consultas/s frente
  a 950–2.800 de sqlite-vec y 720–1.010 de LanceDB. Recién abiertas ocupa
  13,5 MiB, el que menos. Tras las consultas, 89 MiB frente a 58–61 de
  LanceDB y 140 de sqlite-vec; con un `Budget` de 25 MiB, 37 MiB a ~14.800
  consultas/s.
- **Construcción:** es lo único en que pierde en una base grande: 14 s frente
  a 1–9 s.

**Frente a FAISS, USearch y Qdrant**, a igual recall y con un hilo
(2026-12-14, `bench/rivales/README.md`): con 100.000 vectores el IVF de kioku es
el más rápido en siete de ocho comparaciones. Con un millón y recall 0,95, el
HNSW con SQ8 de FAISS da un 18 % más a D = 384 y un 48 % más a D = 768, con más
RAM.

**RAM por base:** abrir una base cuesta ~14 KiB (eran ~94 hasta el
2026-12-14). Lo demás es el índice en RAM, que incluye los int8 del re-rank
(`dim + 12` bytes por vector), y la caché de páginas, que crece con lo que se
lee y no guarda una segunda copia de lo que ya está en el índice. El `Budget`
suelta primero las páginas de las bases ociosas y luego su índice, en orden
LRU.

## Límites conocidos y pendientes

- **Objetivo original, cumplido:** recall ≥ 0,99 y ≥ 1.000 consultas/s a la
  vez en una base de 100.000. Se alcanza con `nprobe` = todas las listas
  (0,994 a ~1.380). `nprobe` por defecto sigue en `nlist/6` por debajo de
  D = 768; desde ahí es `nlist/5 + 16` (80 de 316 listas). Con
  `multilingual-e5-base` da recall@10 de 0,95–0,98 a ~2.600–2.900
  consultas/s (`diseno-vectorial.md` §5.5).
- **Sin medir tras §15:** la RAM en el escenario de 1.000 bases, D = 768 y
  la primera búsqueda tras un commit (carga VECS entero).
- **e5 por encima de 200.000 vectores:** el HNSW va mal con sus consultas (el
  de FAISS también), así que kioku sigue con el IVF hasta un millón y, con
  grafo, usa `ef` 1.024. Con 600.000 vectores: IVF, recall@10 0,984 a ~370
  consultas/s (0,968 a ~670 con `nprobe` 80); grafo, 0,958 a 410–530. Sin medir por encima
  (`diseno-vectorial.md` §16).
- **RAM con muchas bases abiertas:** los ~14 KiB fijos por base no los
  acota el `Budget`.
- **Sin medir:** varios hilos con datos reales, caché fría, D=768 con datos
  reales, recall en el escenario de muchas bases.
- **Por decidir en griu:** si el paso a IVF debe ser automático dentro del
  `commit` (es poco código) y si se baja `ivf_threshold`.
- **Búsqueda léxica (BM25) e híbrida, hechas.** El tokenizador es
  para inglés: Porter, stopwords de Lucene, y los identificadores se indexan
  enteros y por partes. Con 100.000 textos de DBpedia, ~470 B de disco por
  fragmento. Construir es lento, ~1 ms por fragmento frente a ~0,06 ms sin
  índice léxico. `search_text` poda con MaxScore: ~6.000 consultas/s.
  `search_hybrid` funde la lista vectorial y la BM25 con *Reciprocal Rank
  Fusion* (`rrf_k` = 60, 20 candidatos por lista, pesos ajustables,
  re-rank vectorial con tope de 80): ~3.700 consultas/s por hilo con
  100.000 fragmentos (1.010–1.080 antes de §15). `search_text`, ~7.000. Detalle en
  `diseno-vectorial.md` §13 y §14.
