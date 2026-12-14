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

## Límites de la comparación

- **Python:** los rivales se llaman desde Python, lo que suma una sobrecarga
  fija por consulta, del orden de decenas a pocos cientos de µs. Pesa en el
  escenario de muchas bases (p50 de 368–789 µs) y poco en el de una base
  con sqlite-vec (56 ms).
- **Un hilo, caché caliente:** con el fichero frío en disco, las lecturas por
  consulta pesan más que aquí.
- **Lo que guarda cada motor:** kioku guarda además la procedencia por
  fragmento, con el texto vacío. Los rivales guardan solo id y vector.
