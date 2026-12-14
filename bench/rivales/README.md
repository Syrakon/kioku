# kioku frente a sqlite-vec y LanceDB

Benchmark con embeddings reales: el primer shard de
[`tazarov/dbpedia-entities-all-MiniLM-L6-v2-1M`](https://huggingface.co/datasets/tazarov/dbpedia-entities-all-MiniLM-L6-v2-1M),
con vectores de all-MiniLM-L6-v2, D = 384, ya normalizados, y coseno.

## Cómo se corre

```text
hf download tazarov/dbpedia-entities-all-MiniLM-L6-v2-1M --type dataset \
    --include data/train-00000-of-00004.parquet --local-dir target/kioku-fixtures/rivales/minilm
cd bench/rivales
uv run python -I preparar.py ../../target/kioku-fixtures/rivales/minilm/data/train-00000-of-00004.parquet \
    ../../target/kioku-fixtures/rivales/datos
uv run python -I correr.py ../../target/kioku-fixtures/rivales/datos ../../target/kioku-fixtures/rivales/trabajo
```

- `preparar.py` escribe los datos comunes, la verdad exacta y el orden de
  las consultas.
- `correr.py` construye cada motor y lanza cada medida en un proceso propio.
- El lado de kioku es `examples/rivales.rs`; el de los rivales,
  `motores.py`. Las versiones de los rivales están fijadas en
  `pyproject.toml` y `uv.lock`: sqlite-vec 0.1.9 y LanceDB 0.42.1.

## Escenarios

- **Una base:** 100.000 vectores y 1.000 consultas que no están en la base.
  - El recall@10 es frente al top-10 exacto en float32.
  - kioku y LanceDB usan IVF con 316 listas, barriendo `nprobe`.
  - LanceDB prueba dos índices: IVF_PQ (48 subvectores, `refine_factor` 10)
    e IVF_RQ, que es RaBitQ, el diseño más cercano al de kioku.
  - sqlite-vec 0.1 solo ofrece búsqueda exacta por fuerza bruta.
- **Muchas bases:** el patrón de griu.
  - 1.000 bases de 200 vectores, abiertas a la vez.
  - 5.000 consultas con acceso de Zipf s = 1, en el mismo orden para los
    tres motores.
  - Todos buscan por fuerza bruta: 200 filas no bastan para que LanceDB
    entrene un índice, y kioku solo pasa a IVF a partir de 20.000.
  - kioku corre sin `Budget`, igual que los demás, sin límite de RAM.

La RAM es el aumento de `VmRSS` desde antes de abrir. A los rivales no se les
cuenta el intérprete de Python ni las bibliotecas importadas.

## Resultados

Medido el 2026-12-06 en un Ryzen 7 3700X, con 1 hilo y el fichero en la caché
del sistema operativo.

### Una base: 100.000 vectores

| motor | nprobe | recall@10 | consultas/s | p50 (µs) | RAM al abrir (MiB) | RAM tras buscar (MiB) |
|---|---|---|---|---|---|---|
| kioku | 10 | 0,843 | 1.707 | 541 | 0,5 | 14,0 |
| kioku | 20 | 0,898 | 1.459 | 623 | 0,5 | 14,4 |
| kioku | 40 (por defecto) | 0,934 | 1.195 | 768 | 0,5 | 14,5 |
| kioku | 80 | 0,960 | 879 | 1.058 | 0,5 | 14,7 |
| kioku | 160 | 0,980 | 610 | 1.546 | 0,5 | 14,9 |
| sqlite-vec | — | 1,000 | 18 | 56.591 | 0,4 | 2,7 |
| lancedb-pq | 10 | 0,835 | 453 | 2.169 | 21,7 | 103,7 |
| lancedb-pq | 20 | 0,893 | 431 | 2.271 | 21,7 | 105,3 |
| lancedb-pq | 40 | 0,925 | 379 | 2.523 | 21,7 | 105,3 |
| lancedb-pq | 80 | 0,949 | 358 | 2.648 | 21,7 | 104,7 |
| lancedb-pq | 160 | 0,966 | 305 | 3.102 | 21,7 | 104,9 |
| lancedb-rq | 10 | 0,832 | 922 | 1.005 | 21,7 | 117,8 |
| lancedb-rq | 20 | 0,889 | 795 | 1.196 | 21,7 | 120,0 |
| lancedb-rq | 40 | 0,927 | 638 | 1.480 | 21,7 | 122,6 |
| lancedb-rq | 80 | 0,954 | 390 | 2.490 | 21,7 | 123,7 |
| lancedb-rq | 160 | 0,974 | 239 | 4.126 | 21,7 | 126,7 |

| motor | construcción (s) | disco (MiB) | bytes por vector |
|---|---|---|---|
| kioku | 14,3 | 57,9 | 607 |
| sqlite-vec | 1,3 | 149,4 | 1.566 |
| lancedb-pq | 8,9 | 157,9 | 1.656 |
| lancedb-rq | 2,0 | 225,0 | 2.359 |

### Muchas bases: 1.000 × 200 vectores

| motor | consultas/s | p50 (µs) | RAM al abrir (MiB) | RAM tras buscar (MiB) | disco (MiB) | construcción (s) |
|---|---|---|---|---|---|---|
| kioku | 11.810 | 68 | 92,5 | 185,3 | 152,3 | 10,9 |
| sqlite-vec | 2.307 | 368 | 67,4 | 139,8 | 1.539,1 | 18,3 |
| lancedb | 1.158 | 789 | 31,5 | 81,4 | 294,9 | 1,6 |

Repetido el 2026-12-14 en el mismo equipo, tras reducir la RAM por base
(`docs/diseno-vectorial.md` §3). Dos pasadas de cada motor:

| motor | consultas/s | p50 (µs) | RAM al abrir (MiB) | RAM tras buscar (MiB) |
|---|---|---|---|---|
| kioku | 20.150–20.410 | 28 | 13,5 | 89,3 |
| sqlite-vec | 950–2.830 | 333–342 | 67,4 | 139,7 |
| lancedb | 720–1.010 | 943–977 | 22,4–24,5 | 58,0–61,2 |

Con un `Budget` de 25 MiB, kioku se queda en 36,9 MiB a ~14.800 consultas/s.

## Lectura

Lo que sigue se escribió con las tablas del 2026-12-06; lo de la RAM con
muchas bases ya no vale.

**Una base.**
- **Velocidad:** kioku gana a igual `nprobe` y a igual recall: 2,6–3 veces
  las consultas/s de LanceDB IVF_PQ y 1,3–2,5 veces las de IVF_RQ.
- **RAM:** ~14 MiB tras buscar, frente a 104–127 MiB.
- **Disco:** 607 bytes por vector, 2,6–3,9 veces menos que los rivales.
- **Construcción:** es lo único en que pierde: 14 s frente a 1–9 s.

**Muchas bases.**
- **Velocidad:** kioku es el más rápido, con 5 veces las consultas/s de
  sqlite-vec y 10 veces las de LanceDB.
- **RAM:** es el que más usa, 185 MiB frente a 81 MiB de LanceDB. Solo abrir
  cuesta ~94 KiB por base, y la caché de páginas crece tras buscar.
  - El `Budget` puede acotar lo segundo, pero no lo primero.
  - Contra el criterio de huella mínima, este es hoy el punto débil.
- **Disco:** ~780 bytes por vector, porque una base pequeña desperdicia
  páginas. sqlite-vec reserva ~1,6 MB por base aunque tenga 200 vectores.

**Recall con datos reales.** Con embeddings reales el recall de kioku baja
frente a los datos sintéticos:
- 0,934 con el `nprobe` por defecto, cuando con sintéticos daba 0,991;
- 0,98 con `nprobe` 160.

Los rivales caen igual (LanceDB IVF_RQ, 0,927 a `nprobe` 40), así que es cosa
del IVF sobre estos datos y no de la cuantización de kioku: recorriendo las
316 listas, kioku da 0,994. Tras esta medida el `nprobe` por defecto pasó de
`nlist/8` (40) a `nlist/6` (53): 0,948 a ~1.020 consultas/s. Las tablas de
arriba son de antes del cambio. Más detalle en la fase 5 de
`docs/diseno-vectorial.md`.

## FAISS, USearch y Qdrant, a igual recall

`indices.py` y `comparar.py`, medido el 2026-12-14 en el mismo equipo, con FAISS
1.16.1, USearch 2.26.6 y Qdrant 1.20.3.

```text
cd bench/rivales
QDRANT_BIN=<binario> uv run python comparar.py <trabajo> <datos>...
```

- **Cómo se compara.** De cada motor se barre el parámetro que cambia recall por
  velocidad, y la tabla da las consultas por segundo con recall@10 de 0,95 y
  0,98, interpoladas entre los dos puntos vecinos.
- **Un hilo por consulta**, fijado a un núcleo. La construcción usa todos los
  que cada motor sepa usar.
- **FAISS y USearch reciben las 1.000 consultas en una llamada**, así que no
  pagan Python por consulta. kioku las recibe de una en una y lee además la
  procedencia de cada acierto.
- **Qdrant es un servidor**: cada consulta paga un viaje por gRPC y Python, que
  es buena parte de su tiempo. Su cifra no mide solo el índice.
- **Grafos**: M = 16 y `efConstruction` = 256 en todos. IVF: √n listas.
- **RAM**: la máxima tras consultar. FAISS y USearch cargan el índice entero.
- `kioku-ivf` y `kioku-grafo` fuerzan el índice. Por defecto kioku usa IVF por
  debajo de 200.000 vectores y el grafo desde ahí.

#### DBpedia con MiniLM, D = 384, 100,000 vectores

| motor | q/s a 0,95 | q/s a 0,98 | recall máximo | RAM (MiB) | disco (MiB) | construcción (s) |
|---|---|---|---|---|---|---|
| kioku-ivf | 10166 | 5990 | 0,994 | 48 | 52 | 6 |
| kioku-grafo | 6972 | 3558 | 0,985 | 39 | 78 | 6 |
| faiss-ivf-rabitq | 3522 | 1645 | 0,991 | 82 | 43 | 1 |
| faiss-ivf-pqfs | 9629 | 4520 | 0,992 | 85 | 47 | 1 |
| faiss-hnsw | 7030 | 4108 | 0,996 | 162 | 160 | 18 |
| faiss-hnsw-sq8 | 9348 | 4385 | 0,989 | 53 | 50 | 7 |
| usearch-f32 | 2958 | 1589 | 0,996 | 175 | 161 | 17 |
| usearch-i8 | no llega | no llega | 0,939 | 65 | 51 | 4 |
| qdrant | 2137 | 1807 | 0,996 | 235 | 354 | 15 |

#### arXiv con instructor-xl, D = 768, 100,000 vectores

| motor | q/s a 0,95 | q/s a 0,98 | recall máximo | RAM (MiB) | disco (MiB) | construcción (s) |
|---|---|---|---|---|---|---|
| kioku-ivf | 5369 | 3371 | 0,992 | 90 | 98 | 10 |
| kioku-grafo | 4968 | 3120 | 0,990 | 64 | 144 | 13 |
| faiss-ivf-rabitq | 2389 | 1179 | 0,992 | 124 | 85 | 2 |
| faiss-ivf-pqfs | 4491 | 2402 | 0,992 | 116 | 94 | 2 |
| faiss-hnsw | 5031 | 2923 | 0,998 | 309 | 307 | 50 |
| faiss-hnsw-sq8 | 5887 | 2686 | 0,990 | 89 | 87 | 14 |
| usearch-f32 | 1996 | 1145 | 0,997 | 321 | 307 | 47 |
| usearch-i8 | no llega | no llega | 0,899 | 101 | 87 | 9 |
| qdrant | 1905 | 1624 | 0,999 | 303 | 537 | 25 |

#### Wikipedia en español con multilingual-e5-base, D = 768, 100,000 vectores

| motor | q/s a 0,95 | q/s a 0,98 | recall máximo | RAM (MiB) | disco (MiB) | construcción (s) |
|---|---|---|---|---|---|---|
| kioku-ivf | 4572 | 2266 | 0,987 | 92 | 98 | 10 |
| kioku-grafo | 1481 | no llega | 0,954 | 64 | 144 | 13 |
| faiss-ivf-rabitq | 1572 | 759 | 0,985 | 124 | 85 | 2 |
| faiss-ivf-pqfs | 3020 | 1525 | 0,985 | 116 | 94 | 4 |
| faiss-hnsw | 2544 | 1408 | 0,996 | 309 | 307 | 49 |
| faiss-hnsw-sq8 | 2638 | 958 | 0,982 | 89 | 87 | 13 |
| usearch-f32 | 1033 | 566 | 0,993 | 321 | 307 | 42 |
| usearch-i8 | no llega | no llega | 0,797 | 101 | 87 | 8 |
| qdrant | 1507 | 1130 | 0,996 | 296 | 537 | 26 |

#### Código Python, C y JS con multilingual-e5-base, D = 768, 100,000 vectores

| motor | q/s a 0,95 | q/s a 0,98 | recall máximo | RAM (MiB) | disco (MiB) | construcción (s) |
|---|---|---|---|---|---|---|
| kioku-ivf | 3695 | 1980 | 0,986 | 93 | 98 | 11 |
| kioku-grafo | no llega | no llega | 0,935 | 64 | 144 | 11 |
| faiss-ivf-rabitq | 1055 | 514 | 0,980 | 124 | 85 | 2 |
| faiss-ivf-pqfs | 1802 | no llega | 0,977 | 116 | 94 | 2 |
| faiss-hnsw | 1487 | no llega | 0,972 | 309 | 307 | 41 |
| faiss-hnsw-sq8 | 1310 | no llega | 0,961 | 89 | 87 | 11 |
| usearch-f32 | 590 | no llega | 0,973 | 321 | 307 | 43 |
| usearch-i8 | no llega | no llega | 0,749 | 101 | 87 | 9 |
| qdrant | 755 | 475 | 0,982 | 574 | 1008 | 20 |

#### DBpedia con MiniLM, D = 384, 980,300 vectores

| motor | q/s a 0,95 | q/s a 0,98 | recall máximo | RAM (MiB) | disco (MiB) | construcción (s) |
|---|---|---|---|---|---|---|
| kioku-ivf | 1770 | 870 | 0,987 | 187 | 552 | 177 |
| kioku-grafo | 4852 | 2916 | 0,988 | 349 | 773 | 98 |
| faiss-ivf-rabitq | 1588 | 556 | 0,983 | 463 | 421 | 13 |
| faiss-ivf-pqfs | 2963 | 1037 | 0,984 | 497 | 459 | 11 |
| faiss-hnsw | 5554 | 2673 | 0,995 | 1574 | 1571 | 292 |
| faiss-hnsw-sq8 | 5726 | 2087 | 0,987 | 497 | 494 | 131 |
| usearch-f32 | 2136 | 1085 | 0,995 | 1668 | 1575 | 306 |
| usearch-i8 | no llega | no llega | 0,939 | 592 | 498 | 106 |
| qdrant | 1868 | 1461 | 0,996 | 709 | 2048 | 207 |

#### arXiv con instructor-xl, D = 768, 1,000,000 de vectores

| motor | q/s a 0,95 | q/s a 0,98 | recall máximo | RAM (MiB) | disco (MiB) | construcción (s) |
|---|---|---|---|---|---|---|
| kioku-ivf | 740 | 383 | 0,984 | 330 | 1076 | 334 |
| kioku-grafo | 3029 | 1833 | 0,987 | 602 | 1439 | 204 |
| faiss-ivf-rabitq | 749 | 290 | 0,981 | 886 | 844 | 26 |
| faiss-ivf-pqfs | 956 | 398 | 0,981 | 953 | 929 | 27 |
| faiss-hnsw | 3979 | 2063 | 0,996 | 3070 | 3067 | 744 |
| faiss-hnsw-sq8 | 4489 | 1456 | 0,985 | 873 | 870 | 218 |
| usearch-f32 | 1578 | 810 | 0,995 | 3168 | 3071 | 720 |
| usearch-i8 | no llega | no llega | 0,895 | 972 | 874 | 191 |
| qdrant | 1690 | 1341 | 0,998 | 1151 | 3914 | 445 |

**Lectura**

- **Con 100.000 vectores, el IVF de kioku es el más rápido** en siete de las ocho
  comparaciones. La otra, a 0,95 con instructor-xl, la gana el HNSW con SQ8 de
  FAISS por un 10 %. Con e5 da entre 1,5 y 3,9 veces las consultas del mejor
  rival.
- **Con un millón gana FAISS a 0,95**: su HNSW con SQ8 da un 18 % más que el
  grafo de kioku a D = 384 y un 48 % más a D = 768. A 0,98, kioku va un 9 % por
  delante a D = 384 y un 11 % por detrás del HNSW en float32 a D = 768, con una
  quinta parte de su RAM.
- **RAM**: a un millón, el grafo de kioku usa un 30 % menos que el HNSW con SQ8.
- **El grafo de kioku falla con e5**: con 100.000 vectores y el `ef` por defecto
  (128) da recall 0,85 en Wikipedia y 0,81 en código, y con 512 no pasa de 0,954
  y 0,935. Se ha medido forzándolo. Estas tablas son anteriores al arreglo
  (consulta centrada y entrada por los centroides): con 600.000 vectores e5 y
  `ef` 128, el recall pasa de 0,61 a 0,79, frente a 0,77 del HNSW en float32 de
  FAISS. Para esos modelos kioku usa ahora el IVF hasta un millón de vectores.
- **Construcción**: kioku tarda más que los IVF de FAISS (10 s frente a 2–4 con
  100.000 vectores a D = 768; 334 frente a 26 con un millón). Su grafo
  tarda lo mismo o menos que los HNSW de FAISS.

## Límites de la comparación

- **Python:** los rivales se llaman desde Python, lo que suma una sobrecarga
  fija por consulta, del orden de decenas a pocos cientos de µs. Pesa en el
  escenario de muchas bases (p50 de 368–789 µs) y poco en el de una base
  con sqlite-vec (56 ms).
- **Un hilo, caché caliente:** con el fichero frío en disco, las lecturas por
  consulta pesan más que aquí.
- **Lo que guarda cada motor:** kioku guarda además la procedencia por
  fragmento, con el texto vacío. Los rivales guardan solo id y vector.
