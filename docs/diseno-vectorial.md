# Diseño de la capa vectorial de `kioku`

Estado: **fases 1 (cuantización, `src/quant/`), 2 (colección plana) y 3
(IVF, `src/collection/`) implementadas; el resto, propuesta.**

---

## 1. Para qué existe

kioku es el almacén de memoria de **griu**, una IA local. griu no usa una base
enorme: crea **una base por proyecto** y **varias bases añadidas por tema**
dentro de cada proyecto, y en cada pregunta busca solo en las bases que tocan.
El objetivo es que el modelo responda con contexto acotado y verificable en
vez de desvariar.

Eso da cuatro requisitos que mandan sobre todo lo demás:

1. **Muchas bases pequeñas abiertas a la vez.** Hasta ~100.000 vectores por
   base, y la mayoría (las de tema) con unos pocos miles. Pesa más la RAM por
   base abierta que el rendimiento de una sola base grande. Es exactamente
   para lo que inro se diseñó.
2. **Cualquier dimensión.** El modelo de embedding de griu no está fijado:
   384, 768, 1024, 1536 o 3072 tienen que funcionar sin tocar código.
3. **Procedencia.** Cada vector va con el texto del que salió y de dónde
   salió, para que griu pueda citar y comprobar.
4. **Decir «no hay nada».** Una búsqueda sin resultados relevantes tiene que
   devolver vacío, no los k menos malos.

Separar en bases acota el contexto, pero **por sí solo no evita la
alucinación**. Lo que la frena es el requisito 4 (umbral), el 3 (citas) y la
§6 (no mezclar modelos de embedding sin que nadie se entere). Las tres cosas
son responsabilidad de kioku. Que griu las use bien es responsabilidad de griu.

## 2. Qué se hereda y qué no

Se hereda entero: pager, B+tree copy-on-write, transacciones (un escritor,
lectores sin bloqueo), lista de libres, `delete_range` por desenganche de
subárbol, `reclaim_tail`, cifrado por página, `audit_pages`, `unsafe`
prohibido y cero dependencias de ejecución.

Dos piezas de inro se vuelven centrales aquí:

- **Anexado en el sitio y `WriteTxn::put_bounded`.** Las listas invertidas
  (§5.3) son regiones `[lista][id]` donde cada inserción es la mayor de su
  región. Es exactamente el caso para el que `put_bounded` declara una cota
  más fina que el espacio de claves, y con ella las hojas se llenan al ~100 %
  en vez de partirse por la mitad.
- **`delete_range`.** Borrar un documento entero, o vaciar una lista para
  reasignarla, es un rango contiguo de claves.

Sale la capa de agregación temporal (`rollup`), que no tiene uso aquí.

## 3. Modelo: una base = un fichero = una colección

kioku no sabe nada de proyectos ni de temas. Una base es un fichero con **una
sola colección** de vectores de un único modelo. La jerarquía proyecto → temas
la organiza griu en el sistema de ficheros, por ejemplo:

```
griu/
  proyectos/
    kioku/base.kioku
    kioku/temas/formato.kioku
    kioku/temas/cuantizacion.kioku
```

Se descarta «varias colecciones en un fichero» por tres razones:

- Borrar un tema es borrar un fichero, sin `reclaim_tail`.
- Cada base tiene su propio escritor, así que indexar un tema no bloquea al resto.
- La RAM por base abierta es pequeña. Medida en la fase 4 con
  `cache_pages: 4` y 64 bases abiertas a la vez: ~21 KiB recién abierta y
  ~32 KiB tras una búsqueda con páginas de 4 KB (D = 384 y 768), y ~50 KiB
  con las de 8 KB (D = 1024). Mil bases abiertas y ya consultadas son unos
  32 MB, igual en plano que en IVF.
- **Desde la fase 5, a eso se suma el índice en RAM** (§5.3): los códigos
  y centroides que han recorrido las búsquedas, hasta ~130 B por vector a
  D = 768: bits del código, id y factores precalculados (12,4 MiB con
  100.000 vectores; 7,3 MiB a D = 384 y 15,7 MiB a D = 1024). Una
  base de tema con 3.000 vectores retiene ~0,4 MB tras buscar en ella.
- **Y la caché de páginas** (§12): `Collection::create` y `open` usan
  `DEFAULT_CACHE_PAGES` = 1.024 páginas en vez de las 4 del motor, hasta
  4 MiB por base con páginas de 4 KB y 8 MiB con las de 8 KB. Solo se llena
  con lo que se lee, así que una base pequeña no pasa de su propio tamaño.
  Medido a D = 768 con 64 bases de 2.000 vectores: ~40 KiB recién abierta,
  como antes, y tras buscar 1,1 MiB en IVF y 2,1 MiB en plana, frente a los
  ~32 KiB con 4 páginas. Mil bases así ya consultadas son 1–2 GB. Quien no
  quiera pagar la caché pasa otra cifra con `create_with`/`open_with`.
- **Presupuesto de RAM entre bases** (`collection/budget.rs`). Índice en
  RAM y caché de páginas juntos chocan con el requisito 1 si se dejan
  abiertas muchas bases ya consultadas. `Budget::new(bytes)` crea un límite
  compartido y `Collection::with_budget` une una base a él. Al terminar cada
  búsqueda o escritura en una base del presupuesto, si entre todas retienen
  más que el límite, se suelta lo de **bases enteras** ociosas hasta el
  90 % del límite, en dos niveles: primero la caché de páginas, de la base
  menos reciente a la más reciente, y solo si no basta el índice en RAM, en
  el mismo orden. La base sigue abierta y su siguiente búsqueda vuelve a
  leer lo que se soltó. Las páginas van primero porque son sobre todo
  vectores int8 del re-rank y se recargan de pocas en pocas, mientras que
  rehacer el índice obliga a recorrer todos los códigos: con 1.000 bases de
  2.000 vectores a D = 384 (`examples/medidas.rs`, modo `muchas`, Zipf
  s = 1), cada base retiene ~887 KiB, el 84 % caché; con un límite del 25 %
  vaciar bases enteras daba 4.884 consultas/s y 22 % de consultas a bases
  vacías, y los dos niveles dan 5.933 y 1,6 %; con el 50 %, de 5.987 a
  7.191. Con límites del 5–10 % la ganancia baja al 3–4 % y la p50 sube
  (de 164 a 235 µs al 10 %), porque casi todas las bases ociosas quedan sin
  caché. Con el límite, `VmRSS` ≈ 94 KiB fijos por base abierta más el
  límite. Bases enteras y no entradas sueltas porque
  griu busca en pocas bases por pregunta y el resto queda ocioso. Nunca se
  vacía una base en medio de una operación ni las de la operación que
  provoca el desalojo, así que el límite es blando: si las bases en uso ya
  lo superan, se quedan. **No hay límite por defecto**: una base sin
  presupuesto se comporta como antes, y la cifra la elige griu.
  `Collection::ram_bytes` mide lo que cuenta un presupuesto (índice más
  caché, sin el coste fijo de apertura), `Collection::drop_caches` lo
  suelta a mano, y `hot_bytes`/`drop_hot` siguen para el índice solo.

- **RAM por base, revisada el 2026-12-14.** Las cifras de arriba son
  anteriores a tres cambios:
  - La caché de páginas crece con lo que se lee; antes reservaba al abrir los
    huecos de sus 1.024 páginas, ~82 KiB por base.
  - Lo que se carga en el índice en RAM (códigos, centroides e int8) ya no se
    queda además en la caché de páginas (`tx::Bulk`): era una segunda copia de
    los int8.
  - Los búferes del índice se ajustan a su contenido.

  Con 1.000 bases de 200 vectores a D = 384 y 5.000 consultas de Zipf s = 1
  (`examples/rivales.rs`, modo `muchas`), el aumento de `VmRSS` es:

  | | recién abiertas | tras las consultas | consultas/s |
  |---|---|---|---|
  | antes | 92,7 MiB | 242 MiB | ~16.700 |
  | ahora | 13,5 MiB | 89 MiB | ~17.900 |
  | ahora, `Budget` de 50 MiB | 12,1 MiB | 63 MiB | ~16.800 |
  | ahora, `Budget` de 25 MiB | 12,1 MiB | 37 MiB | ~14.800 |
  | ahora, `Budget` de 12 MiB | 12,1 MiB | 24 MiB | ~12.500 |

  Una base abierta cuesta ~14 KiB y una ya consultada de 200 vectores,
  ~103 KiB más, de los que ~78 son los int8. La primera búsqueda tras un
  commit vuelve a leer los int8 del fichero en vez de la caché: con 200
  vectores, de ~183 a ~211 µs; con 25.000 o más no se nota.

Lo que kioku sí ofrece es **buscar en varias a la vez** (§7).

## 4. Cuantización

Cada vector se guarda dos veces, en dos representaciones con usos distintos.

### 4.1 Búsqueda: RaBitQ de 1 bit

- Se rota el vector con una rotación aleatoria y se guarda el signo de cada
  coordenada (1 bit), más dos `f32` de corrección por vector.
- El producto escalar con la consulta se estima con popcount y el error de la
  estimación tiene cota conocida. Por eso el recall es mucho mejor que el del
  binario ingenuo (signo sin rotar) al mismo tamaño.
- La cota también dice cuántos candidatos hay que re-rankear para no perder
  el verdadero top-k.

**La rotación no puede ser una matriz densa.** Para D = 768 son 2,3 MB de
`f32` en RAM por base abierta, que rompe el requisito 1. Se usa una rotación
**estructurada**: signos aleatorios más transformada de Hadamard rápida (FWHT)
por bloques de potencia de dos, con una mezcla entre bloques. Se guarda solo
la **semilla** (8 bytes), cuesta O(D log D) por vector y no ocupa RAM
residente.

- D se rellena con ceros hasta un múltiplo de 64. Para 768, 1024, 1536 y 3072
  no hace falta relleno, y para 384 tampoco.
- Código: `ceil(D/64) × 8` bytes de bits más 8 de factores. Para D = 768 son
  **104 B**.

Mezcla de bloques (fase 1, `src/quant/rotation.rs`): con `m` la mayor
potencia de dos ≤ n, se aplican cuatro rondas de signos aleatorios, luego
Hadamard sobre los primeros `m` (rondas pares) o los últimos `m` (impares),
y luego, si `n ≠ m`, un paso de Kac que gira 45° cada par
`(x_i, x_{i+n/2})`. Con datos anisótropos el error medio de RaBitQ queda
**igual o por debajo** del de una rotación densa de Gram-Schmidt, por
debajo del límite de +10 % que se fijó como criterio.

**Cota de error.** La del artículo con ε₀ = 1,9 equivale a ~1,9
desviaciones típicas del error: se cumple en **~94 %** de los pares
vector-consulta, no en casi todos. Con ε₀ = 3 se cumple en > 99,5 %.
`Query::error_bound_eps` deja elegir ε₀ al escoger cuántos candidatos
re-rankear.

### 4.2 Re-rank: int8 escalar, en espacio rotado

- `[escala f32][n × i8]` del vector **ya rotado** (`n = padded_dim(D)`),
  con cuantización simétrica por vector.
- Para D = 768 son **772 B**.
- La escala de los vectores es `‖v‖ / ‖q‖`, para que el decuantizado tenga
  la norma del original (`int8::encode_keeping_norm`, §5.5). Los centroides y
  los vectores anteriores a ese cambio llevan el paso del redondeo; se leen
  igual.
- La rotación reparte las coordenadas extremas, así que la escala deja de
  depender de unas pocas. Medido en la fase 1 (`tests/quant.rs`, 2.000
  vectores anisótropos, 200 consultas): recall@10 frente a f32 de **0,966**
  sin rotar y **0,981** rotando. Lo que se pierde son casi empates: el peor
  resultado devuelto queda un 7,3 % del rango top-1..top-10 por debajo del
  verdadero décimo.
- **Todo vive en espacio rotado**: int8, centroides y consultas. Cada vector
  se rota una sola vez al insertar. El residuo del código RaBitQ es
  `R·o − R·c`, sin otra rotación, y la consulta se rota una vez por
  búsqueda, también para L2 en IVF. Como la rotación es ortogonal, los
  productos escalares y las distancias son los del espacio original.
- Con los candidatos de la fase RaBitQ se recalcula la distancia en int8.
  Esa es la puntuación que se devuelve y contra la que se aplica el umbral.

### 4.3 Sin re-rank

Con `rerank: false` en la creación no se guarda el int8:

- Unos **104 B por vector** en vez de ~880, pero con menos recall.
- La puntuación devuelta es la estimación RaBitQ.
- **Reentrenar el IVF (§5.4) exige entonces que griu vuelva a calcular los
  embeddings** desde el texto guardado, porque desde el código de 1 bit no
  se reconstruye el vector.

La opción queda para bases muy grandes o dispositivos con poco disco, no como
valor por defecto.

### 4.4 RaBitQ extendido: más bits a D baja

El error del código de 1 bit crece como 1/√D. A D = 128 la cota con ε₀ = 3
es tan ancha que casi no poda: con 100.000 vectores reales, IVF y el
`nprobe` por defecto, de ~16.800 códigos recorridos quedan ~3.700
candidatos y se re-rankean ~720 por consulta (a D = 384, ~170). Lo que
falta son bytes por vector, no otro cuantizador: medido con
`examples/pq.rs`, con los mismos bytes RaBitQ empata o gana a PQ, y con
unos 48 B por vector cualquiera de los dos llega al techo de recall con
20–40 re-ranks.

**Código** (`src/quant/exrabitq.rs`, Gao et al., 2025). Con `b` bits por
coordenada, cada coordenada del residuo rotado se guarda como
`u_i ∈ [0, 2^b)`, con `y_i = u_i − (2^b − 1)/2`. Los `u_i` salen de
redondear el residuo escalado, con la escala (entre 64) que maximiza el
coseno entre `y` y el residuo. El bit alto de `u_i` es el signo, así que el
código de 1 bit de §4.1 va entero delante y se escanea igual. Detrás van
los `b − 1` planos de bits bajos y `cos f32`:
`code_len = ceil(D/64)·8·b + 12`. A D = 128 con 3 bits, 60 B.

**Estimación y cota.** `⟨r, q⟩ ≈ ‖r‖ · ⟨y, q'⟩ / ⟨y, o⟩`, con la misma forma
de cota que la de 1 bit, cambiando `ipo` por `cos`. `Σ u_i q'_i` se calcula
con la consulta cuantizada a 8 bits y popcount: `b · 8` por palabra de 64
coordenadas. Medido (`the_bound_covers_like_one_bit`): con ε₀ = 3 la
cobertura sigue por encima del 99,5 % con 2, 3 y 4 bits, y el error medio
cae al menos un 25 % por cada bit más.

**Dónde se usa.** No en el escaneo: FastScan sigue sobre el bit alto, con
su cota. Los candidatos se afinan bajo demanda, con dos montículos por
cota superior: la de 1 bit sin afinar y la afinada. Se toma siempre el de
cota más alta: del primero se afina y pasa al segundo; del segundo se
re-rankea en int8. Se para en cuanto los dos quedan por debajo de la
k-ésima puntuación exacta. Sin re-rank, se afinan todos los candidatos que
deja la poda de 1 bit y la puntuación es la estimación afinada. En RAM,
cada código guarda sus `b` planos y 16 B de factores en un registro
(64 B a D = 128 con 3 bits: una línea de caché), y se pide a la caché con
ocho de adelanto.

**Por defecto**, `code_bits = ⌈384 / padded_dim(D)⌉` entre 1 y 4: 3 a
D = 128, 2 a 192 y 256, 1 desde 384. Con 1 bit nada cambia, ni el formato
ni la búsqueda. Con más, los bits van en META (§9).

Medido con 100.000 vectores reales a D = 128 (IVF, nlist 316, `nprobe`
53, un hilo fijo, recall@10 0,9696 en todos los casos):

| | 1 bit | 3 bits |
|---|---|---|
| re-ranks por consulta | 719 | 31 |
| int8 en RAM | ~5.250 consultas/s | ~5.350 |
| int8 leído del almacenamiento | ~810 | ~3.900 |
| disco | 26,3 MB | 33,6 MB |

Con el int8 en RAM apenas se gana: afinar un candidato cuesta casi lo mismo
que re-rankearlo cuando el int8 mide 132 B, y siguen siendo ~720 los que
hay que tocar. Afinar en el propio escaneo los códigos que entran en el
top-k de cotas inferiores, para que `τ` suba antes, bajaba los candidatos
de 3.700 a 2.400 pero encarecía el escaneo más de lo que ahorraba, y se
descartó. Donde el código extendido rinde es cuando cada re-rank es una
lectura del árbol (bases cuyos int8 no caben en `RERANK_RAM_MAX`) y sin
re-rank: en `tests/code_bits.rs`, el recall sin re-rank pasa de ~0,26 con
1 bit a ~0,70 con 3. A D = 384 con 1 bit no hay regresión medible: ~7.260
frente a ~7.290 consultas/s, en medianas de seis ejecuciones alternas.

**Subida al entrenar si el int8 no cabe en RAM.** Por eso `train`, al
construir IVF, sube los códigos a `TrainOpts::disk_bits` (2 por defecto)
cuando `count × int8` pasa de `rerank_ram_max`: ahí el re-rank lee cada
candidato del árbol. Es el único sitio donde se reescriben todos los
códigos, así que es donde pueden cambiar los bits. Nunca se bajan, solo se
hace en bases con región plana (una del esquema 4 pasa al 5 en la misma
transacción; una del 6 sigue en el 6), y con `disk_bits: 1` no se hace. Como los bits pueden cambiar
con la base abierta, búsqueda, escritura y `check` los leen de META en su
propia instantánea, no de `Info`; los vigentes los da
`Collection::code_bits`.

Medido con 100.000 vectores reales a D = 768 (arxiv, IVF, nlist 316,
`nprobe` 68, recall@10 0,95, un hilo fijo, medianas de tres):

| | 1 bit | 2 bits (subidos en `train`) |
|---|---|---|
| int8 leído del almacenamiento | ~1.130 consultas/s, p50 754 µs | ~2.500, p50 379 µs |
| int8 en RAM | ~4.070 | ~4.000 |
| entrenamiento (inserción + `train`) | 11,8 s | 29,7 s |
| disco | 107,7 MB | 118,0 MB |

El entrenamiento es más lento porque buscar la escala de cada código
extendido cuesta más que el signo. Con 2 bits desde la creación, en vez de
subidos en `train`, la base ocupa 128,7 MB y tarda 47,6 s: cada inserción
codifica también en 2 bits.

### 4.5 Lo que se descarta y por qué

| Alternativa | Motivo |
|---|---|
| f32 sin comprimir | 3.072 B por vector a D = 768: 4× el int8 y sin ganancia de recall que lo justifique |
| PQ | Necesita entrenar codebooks antes del primer vector. Medido en `examples/pq.rs` (IVF-ADC como el de arkeion): con los mismos bytes, RaBitQ empata o gana a PQ en recall frente a re-ranks, a D = 128 y 384, sin entrenamiento |
| RaBitQ extendido sin re-rank como modo por defecto | D/2 bytes a 4 bits y recall alto sin segunda lectura, pero con el int8 en RAM el re-rank es barato. Se usa como filtro fino entre el escaneo y el re-rank (§4.4) |

## 5. Índice

### 5.1 Plano por defecto

Mientras la base tiene menos de `ivf_threshold` vectores (20.000 por defecto,
*a ajustar con la fase 5*) no hay índice. Todos los códigos viven en la lista
0 y la búsqueda los escanea enteros. Para 5.000 vectores a D = 768 son ~520 KB
de códigos, unos 130 páginas de 4 KB leídas en secuencia.

La mayoría de bases de tema nunca saldrán de aquí. Este modo no necesita
entrenamiento y la fase RaBitQ es exhaustiva.

### 5.2 Por qué IVF y no grafo

Un grafo (HNSW, Vamana) da algo más de recall a igual latencia, pero cada
inserción reescribe las páginas de varios vecinos. Con copy-on-write eso es
amplificación de escritura y desgaste de flash, y la alternativa (el grafo en
RAM) rompe el requisito 1. IVF escribe **una** clave de código por inserción,
al final de su lista, que es el camino de anexado en el sitio de inro.

Revisado en §16: para bases grandes (≥ 200.000 vectores) hay un grafo HNSW
opcional que no se toca al insertar. Se construye en `train`, como el IVF,
y lo insertado después se busca en plano hasta el siguiente `train`.

### 5.3 IVF

- `nlist ≈ √N` centroides, con k-means sobre los vectores int8.
- Cada código vive bajo la clave `[lista u16 BE][id u64 BE]`, así que una
  lista es un rango contiguo del árbol.
- Los códigos RaBitQ se calculan sobre el **residuo** respecto al centroide
  de su lista, que es lo que les da precisión.
- Búsqueda: (1) distancia de la consulta a todos los centroides, (2) se leen
  las `nprobe` listas más prometedoras (§5.5), (3) estimación RaBitQ, (4) re-rank int8 de
  los candidatos.

Los centroides se guardan en int8 (para 100.000 vectores a D = 768, 316 ×
772 B ≈ 240 KB). Hasta la fase 4 se leían por consulta, igual que las listas,
para que una base abierta y ociosa no retuviera nada.

**Índice en RAM (fase 5, `collection/hot.rs`).** Leer del árbol las ~300
hojas de CODES y los centroides de cada consulta costaba ~2,3 ms de los ~4
que tardaba la búsqueda a D = 768 con 100.000 vectores: cada hoja es un
`pread`, un CRC y la validación de la página. Ahora cada base abierta guarda
los centroides decodificados y los códigos de cada lista recorrida, en
memoria contigua, la primera vez que una búsqueda los lee. Lo guardado
pertenece a una sola transacción confirmada y solo lo usan lecturas de esa
misma transacción: un commit lo invalida entero, se escriba por
`Collection` o por `Db`, y cada lista se vuelve a leer del árbol una vez.
Coste en RAM: ver §3.

### 5.4 Entrenamiento: explícito, nunca automático

Mismo criterio que `reclaim_tail` en inro: no hay trabajo de fondo ni
mantenimiento escondido dentro de un `insert`.

- `Collection::train(opts)` calcula los centroides y **recodifica todos los
  códigos** desde el int8, en una sola transacción. Si falla a medias, la
  base queda exactamente como estaba: lo comprueba un barrido de fallos
  inyectados en cada escritura (`tests/ivf.rs`).
  - Muestra reservoir de `64 × nlist` vectores, k-means de Lloyd (10
    iteraciones) con distancia int8·f32 para no decodificar la muestra; una
    lista vacía se resiembra con el punto peor servido.
  - `nlist = round(√count)` por defecto, como mucho 4.096.
  - Los centroides se guardan en int8 y **se usan decuantizados**, así que
    el invariante 5 se cumple bit a bit.
  - El residuo de cada código sale del int8 guardado (el f32 original ya no
    existe): añade ~3·10⁻⁴ de error en un coseno, muy por debajo del de
    RaBitQ.
  - Los códigos se reescriben ordenados por `[lista][id]`. Las inserciones
    posteriores usan `WriteTxn::put_within` acotado a su lista, para que el
    anexado llene las hojas de cada lista.
- Los vectores insertados después se asignan al centroide más cercano. Con
  el tiempo las listas se desequilibran, pero la búsqueda sigue siendo
  correcta: solo pierde algo de recall o de velocidad.
- `Collection::stats()` expone `count`, `nlist` y `n_at_last_train`, y
  `list_sizes()` el tamaño de cada lista. `train_advised()` dice sí cuando el
  índice es plano y `count ≥ ivf_threshold`, o cuando `count` se ha
  duplicado desde el último entrenamiento. griu decide; kioku no entrena por
  su cuenta.
- `nprobe` por defecto (`ivf::default_nprobe(nlist, dim)`): `⌈nlist / 6⌉`
  por debajo de D = 768 y, desde ahí (`ivf::WIDE_DIM`), el mayor de
  `⌈nlist / 5⌉ + 16` y `⌈2·nlist / 9⌉`, nunca menos de 8 ni más que
  `nlist`. Con 316 listas son 53 y 80; con 158, 27 y 48. Quien decide es el
  modelo de embeddings, no D, pero D es lo único que kioku sabe del modelo.
  Las medidas están en §5.5.

### 5.5 Modelos que concentran los vectores (e5)

Los vectores de `multilingual-e5-base` ocupan un cono estrecho: el coseno de
uno cualquiera con la media es ~0,85–0,9, y el de una consulta con su décimo
vecino, ~0,80–0,86, con huecos de ~5·10⁻⁴ entre vecinos seguidos. El valor
por defecto daba ahí un recall@10 de 0,84–0,95. Tres cambios, ninguno del
formato:

- **Elección de listas** (`Centroids::probe`). Con coseno se ordenan por
  `2⟨c, q⟩ − ‖c‖²/2`, no por distancia L2 (`− ‖c‖²`). La consulta está lejos
  de todos los centroides, y la L2 favorecía las listas dispersas. Vecinos
  contenidos en 71 de 316 listas: en código, 86 % → 97 %; en Wikipedia en
  español, 94 % → 97 %; con instructor-xl, 96,0 % → 96,8 %.
- **Escala del int8** (`int8::encode_keeping_norm`). Se guarda
  `‖v‖ / ‖q‖` en vez del paso del redondeo. El error queda perpendicular al
  vector, y casi a sus consultas cercanas: la desviación baja de 2,6·10⁻⁴ a
  1,3–1,6·10⁻⁴, y el recall del int8 recorriendo todo, de ~0,978 a ~0,988.
  Lo tienen los vectores escritos desde este cambio; los anteriores se leen
  igual, con la precisión que tenían.
- **Consulta centrada por lista** (`Segment::cosine`). La cota de RaBitQ es
  proporcional a la norma de la consulta. Se estima `⟨r, q − α·c⟩`, con
  `α = ⟨q, c⟩ / ‖c‖²`, y se suma `α·⟨r, c⟩ = α·(1 − ‖c‖² − ‖r‖²) / 2`, que sale de
  lo ya guardado. La parte de la consulta que queda mide ~0,55. Cuesta unas
  tablas por lista (`Query::from_rotated`, ahora con SIMD), así que solo se
  hace si esa parte, al cuadrado y de media, no pasa de 0,37
  (`CENTER_MAX_PERP`).

Medido el 2026-12-14: coseno, `k` = 10, 1.000 consultas, un hilo fijo y la
mejor de cuatro pasadas, en un equipo con otra carga (los tiempos varían un
10–20 %). 316 listas con 100.000 vectores y 158 con 25.000. Las consultas de
e5 son los primeros 120 caracteres de fragmentos que no están en la base.

| Datos | recall antes | recall ahora | µs antes | µs ahora |
|---|---|---|---|---|
| e5, Wikipedia en inglés, 100.000 | 0,940 | 0,961 | 737 | 348 |
| e5, Wikipedia en español, 100.000 | 0,925 | 0,970 | 801 | 369 |
| e5, Wikipedia en japonés, 100.000 | 0,953 | 0,981 | 627 | 356 |
| e5, títulos de arXiv, 100.000 | 0,913 | 0,955 | 624 | 371 |
| e5, Rust, 100.000 | 0,894 | 0,953 | 742 | 386 |
| e5, Python/C/JS, 100.000 | 0,845 | 0,962 | 753 | 375 |
| e5, Wikipedia en español, 25.000 | 0,898 | 0,960 | 290 | 161 |
| e5, Python/C/JS, 25.000 | 0,772 | 0,955 | 264 | 177 |
| instructor-xl, arXiv, 100.000 | 0,952 | 0,967 | 289 | 325 |
| instructor-xl, arXiv, 25.000 | 0,929 | 0,964 | 123 | 122 |
| MiniLM, DBpedia (D = 384), 100.000 | 0,947 | 0,955 | 125 | 119 |
| D = 1536, 25.000 | 0,976 | 0,989 | 138 | 234 |

A D = 1536 el valor por defecto recorre más listas de las que necesita; con
36, como antes, da 0,984 en ~130–185 µs.

**Pregunta abierta para griu**: si preferís que el paso de plano a IVF sea
automático al cruzar `ivf_threshold` dentro del `commit`, es poco código.
Va en contra del criterio heredado y por eso no es el valor por defecto.

## 6. El modelo de embedding queda fijado

Al crear una base se fija y ya no cambia:

| Campo | Ejemplo |
|---|---|
| `model` | `"nomic-embed-text-v1.5"`, texto libre que pone griu |
| `dim` | `768` |
| `metric` | `Cosine` \| `Dot` \| `L2` |
| `rerank` | `true` |
| `seed` | `u64` de la rotación; por defecto una constante fija (`DEFAULT_SEED`), para que una búsqueda sobre varias bases rote la consulta una sola vez. La rotación no es un secreto |
| `probe` | opcional: el embedding int8 de un texto canónico |

- Insertar o consultar con otra dimensión es `Error::DimensionMismatch`.
- Buscar en varias bases con modelos distintos es `Error::ModelMismatch`
  (§7). Sus puntuaciones no son comparables.
- `probe` detecta lo que el nombre no detecta: el mismo nombre con otros
  pesos, u otra cuantización GGUF del modelo. griu calcula el embedding del
  texto canónico al abrir y `Collection::probe_similarity(&v)` devuelve el
  coseno con el guardado (`set_probe`). Qué umbral aceptar lo decide griu.

Con `Cosine` el vector se normaliza al insertar, así que el producto escalar
ya es el coseno.

## 7. Búsqueda

```rust
let hits = kioku::search(
    &[&proyecto, &tema_formato, &tema_cuantizacion],
    &query,              // &[f32], dimensión del modelo
    SearchOpts {
        k: 8,
        min_score: Some(0.55), // por debajo, no se devuelve
        nprobe: None,          // None = ivf::default_nprobe(nlist, dim); sin efecto en plano
    },
)?;
// hits: Vec<Hit { base, id, score, uri, chunk, span, text, content_hash, indexed_at }>
```

- `score` es siempre «mayor es mejor»: producto escalar (coseno con
  `Cosine`) y `−‖v − q‖²` con `L2`.
- Escaneo RaBitQ con cota ε₀ = 3, podando lo que no puede entrar en el
  top-k, y re-rank int8 por orden de cota superior hasta que ningún
  candidato restante puede mejorar el k-ésimo. Cuántos vectores se leen lo
  decide la cota, no una constante.

- Cada base devuelve su top-k ya re-rankeado. Se mezclan por puntuación y se
  cortan a k.
- `min_score` se aplica **después** del re-rank, sobre la puntuación final.
  Si nada lo supera el resultado es un `Vec` vacío. Es la señal para que griu
  responda «no lo sé».
- El umbral depende del modelo, así que kioku no lo adivina. Cada base guarda
  un `min_score` por defecto que griu fija tras calibrar
  (`Collection::set_default_min_score`). `SearchOpts::min_score` lo
  sobrescribe para una consulta.
- Cada base se lee con su propia `ReadTxn`, sin bloqueo y con su propia
  instantánea. Una búsqueda multi-base **no** es una instantánea atómica del
  conjunto. Para RAG no importa, y se documenta para que nadie lo suponga.

## 8. Procedencia

Cada vector lleva un registro de payload:

| Campo | Para qué |
|---|---|
| `source` | id de la fuente (§9): ruta o URI del documento |
| `chunk` | número de fragmento dentro de la fuente |
| `span` | rango de bytes del fragmento en la fuente original |
| `text` | el texto embebido, tal cual |

Cada fuente guarda además su `content_hash` y su `indexed_at`. Así griu puede
detectar que un documento cambió desde que se indexó y que la cita está
obsoleta.

Reindexar una fuente es `Collection::replace_source(uri, hash, chunks)`:
borra todos sus fragmentos e inserta los nuevos en **una** transacción. Una
búsqueda concurrente ve o la versión vieja entera o la nueva entera, nunca una
mezcla.

## 9. Formato: espacios de claves

Todo vive en espacios de usuario del motor (`0x01`..`0x7F`). `0x00` y
`0x80|id` siguen reservados para el catálogo y los índices de inro.

| ns | Clave | Valor |
|---|---|---|
| `0x01` META | nombre del campo (ASCII) | campos de §6, `next_id`, `count`, `nlist`, `n_at_last_train`, `min_score`, `schema`; `code_bits` (un byte, 2 a 4) en el esquema 5 y, si son más de 1, en el 6 |
| `0x02` CENTROIDS | `[lista u16]` | `[escala f32][n × i8]`, rotado |
| `0x03` CODES | `[lista u16][id u64]` | `[bits][f32][f32]` (§4.1); con `code_bits = b > 1`, además `[b − 1 planos][cos f32]` (§4.4, esquema 5) |
| `0x04` VECS | `[id u64]` | `[escala f32][n × i8]`, rotado; solo con re-rank, esquemas 2 y 3 |
| `0x05` PAYLOAD | `[id u64]` | `[source u32][chunk u32][span 2×u64][text]`; en el esquema 6, `[inicio varint][fin varint][text]`, y ningún registro si el span es `(0, 0)` y el texto está vacío |
| `0x06` SOURCES | `[source u32]` | `[content_hash 32 B][indexed_at u64][uri]` |
| `0x07` SOURCE_URI | `uri` | `[source u32]`; en el esquema 6, si la fuente tiene fragmentos, `[source u32][último id u64]` |
| `0x08` SOURCE_IDS | `[source u32][chunk u32]` | `[id u64]`; esquemas 2 a 5 |
| `0x09` LISTS | `[id u64]` | `[lista u16]` |
| `0x0A` TERMS | término (UTF-8) | `[df u32][último id u64]`; solo con índice léxico (§13) |
| `0x0B` POSTINGS | `término ++ 0x00 ++ [último id del bloque u64]` | bloque de hasta 128 apariciones, varints (§13) |
| `0x0C` GRAPH | `[trozo u32]` | 256 KiB del grafo serializado; solo con grafo (§16) |
| `0x0D` REGION | `[página u32]` | exactamente `region_cap` bytes de la región plana de int8; solo con re-rank, esquemas 4 a 6 |
| `0x0E` SOURCE_RANGE | `[último id u64]` | `[source u32][primer id u64]`; un registro por fuente con fragmentos, esquema 6 |

Los enteros de las claves van en big-endian para que el orden de bytes sea el
numérico; los de los valores, en little-endian. LISTS existe porque borrar un vector
necesita reconstruir su clave de CODES. Va aparte de VECS desde el esquema 2:
así `train` reescribe CODES y LISTS, ~130 B por vector a D = 768, y no los
int8, que no cambian. Sus claves son el conjunto de ids vivos, también sin
re-rank, cuando VECS está vacío.

**Región plana (esquema 4).** Desde el esquema 4 los int8 no van en VECS,
uno por id, sino en un único array de bytes virtual: el del id `i` ocupa
`[i·len, (i+1)·len)`, con `len = n + 4`. El array se parte en páginas de
región de `region_cap` bytes (en META), y cada una se guarda en REGION como
un valor de exactamente ese tamaño. `region_cap` es la capacidad de una
página de overflow del motor con la página lógica de la base, así que cada
página de región ocupa justo una página de overflow, sin desperdicio, y
hereda el CRC, el cifrado y las transacciones. Un int8 puede cruzar el borde
entre páginas, y por eso la dimensión ya no la limita la página: con el
esquema 2 el int8 tenía que caber en línea, D ≤ ~8.100.

- **Insertar** reescribe solo la última página a medias, porque los ids
  crecen y no se reutilizan. Una página nueva se rellena con `0xFF`.
- **Borrar** pone `0xFF × 4` en la escala (una lápida: `int8::encode` solo
  acepta vectores finitos y nunca escribe ese NaN) y borra la página que se
  queda sin vivos. Una página que falta también se lee como «sin vector»: el
  grafo guarda ids borrados y los salta así. Los huecos de una página con
  algún vivo no se recuperan.
- **Re-rank:** si los int8 de la base caben en `RERANK_RAM_MAX` (256 MiB,
  ajustable con `Collection::set_rerank_ram_max`), se cargan enteros en RAM
  como antes; si no, cada candidato se lee de la región.
- Las bases de los esquemas 2 y 3 con re-rank siguen con VECS, y se leen y
  escriben igual que antes. Una base sin re-rank no tiene int8 y sigue
  escribiéndose con el esquema 2 o 3.

**Códigos de más de 1 bit (esquema 5).** Una base con `code_bits > 1`
(§4.4) se escribe con el esquema 5: el 4, con o sin re-rank, más
`code_bits` en META, y cada código de CODES alargado con los planos bajos y
`cos`. Un binario anterior dice `SchemaTooNew`. Con 1 bit la base sigue
siendo del 2, 3 o 4, y la marca `code_bits` en cualquiera de ellos es
corrupción, como su ausencia en el 5. `train` puede pasar una base del 4 al
5 al subir sus bits (§4.4); las del 2 y 3 con re-rank no, porque el esquema
5 implica la región plana.

**Registros compactos (esquema 6).** Toda base nueva se escribe con el
esquema 6, sean cuales sean sus opciones; un binario anterior dice
`SchemaTooNew`. Las bases de los esquemas 2 a 5 se siguen leyendo y
escribiendo en su formato. Los fragmentos de una fuente reciben ids
seguidos (`insert` los asigna en orden y no se reutilizan), así que la
fuente de un id no necesita un registro por fragmento:

- SOURCE_RANGE guarda un rango `[primer id, último id]` por fuente, bajo el
  último id. La fuente de `id` es la del primer rango cuyo último id es
  `≥ id`: una búsqueda en el árbol. El número de fragmento es
  `id − primer id`.
- SOURCE_URI cita el último id del rango, para borrar la fuente: sus ids
  vivos son las claves de LISTS dentro del rango.
- PAYLOAD guarda solo el span en varints y el texto, y no existe si los dos
  están vacíos.
- Borrar un fragmento suelto no toca el rango: el id sale de LISTS y los
  demás conservan su número de fragmento.
- Los bits del código van en META solo si son más de 1, y `train` puede
  subirlos sin cambiar de esquema.

Ahorra los ~24 B de cabecera de PAYLOAD y el registro de SOURCE_IDS por
fragmento, con sus celdas: medido sin texto a 100.000 vectores, de 588 a
541 B por vector a D = 384 (1 bit) y de 1.077 a 1.031 B a D = 768, con el
mismo recall y las mismas consultas por segundo.

**Tamaño de página por dimensión.** Antes del esquema 4 era un requisito; ahora
es una recomendación (`required_page_size`). El motor saca a overflow todo
valor de más de `page_size / 4`, y en VECS un vector int8 en overflow ocupaba
una página entera para él solo (4× de desperdicio a D = 1024 con páginas de
4 KB). Por eso `Collection::create` elige la página como la potencia de dos
más pequeña **≥ 4 KB** con `n + 4 ≤ page_size / 4` (`n` = D rellenada a
múltiplo de 64), hasta el máximo del motor:

| D | página |
|---|---|
| 384, 768 | 4 KB |
| 1024, 1536 | 8 KB |
| 3072 | 16 KB |

Con VECS, el máximo del motor (32 KB) admitía D hasta ~8.100. Con la región,
D llega a `MAX_DIM` (65.536) con páginas de 32 KB. El texto del payload sí
puede ir a overflow: es una lectura por resultado devuelto, no por candidato.

**Medido por vector, sin texto** (100.000 vectores, tamaño de fichero entre
número de vectores). La última columna es la del esquema 1, que guardaba la
lista dentro de VECS:

| D | con re-rank | sin re-rank | tras `train` | tras `train`, esquema 1 |
|---|---|---|---|---|
| 384 | 533 B | 131 B | 604 B | 1.000 B |
| 768 | 995 B | 181 B | 1.118 B | 1.923 B |
| 1024 | 1.380 B | 224 B | 1.532 B | 2.691 B |

A D = 768 se había estimado ~950 B y ~160 B sin re-rank. Una base de
100.000 vectores a D = 768 ocupa unos 100 MB, y unos 112 MB tras entrenar.
LISTS añade ~10 B por vector antes de entrenar.

**`train` reescribe CODES y LISTS**, ~120 B por vector a D = 768. Con
copy-on-write las páginas viejas quedan libres en medio del fichero, no en
la cola, así que `reclaim_tail` no las recupera. Las escrituras posteriores
las reutilizan. En el esquema 1 la lista iba en VECS, y entrenar reescribía
también todos los int8: el fichero casi se duplicaba.

**`Collection::compact_into(storage, engine)`** recupera esas páginas: copia
una instantánea de la base, espacio de claves a espacio de claves y en orden
de clave, a un almacenamiento vacío, y la devuelve abierta. Cada espacio
queda en hojas llenas y la única página libre es la raíz vacía de
`Db::create`. `engine` puede cambiar la página o el cifrado: la región
plana se reparte con la capacidad nueva. Lo demás pasa tal cual, también
VECS y los registros completos de los esquemas 2 a 5; el registro del grafo
se sella con la transacción de la copia, que numera las suyas desde el
principio. Copia también los espacios
`0x40..=0x7F` de quien integra, y falla con `CatalogInUse` si la base tiene
catálogo (índices de inro, espacios reclamados), que no sabe rehacer.
No es compactación en línea: mientras dura, ocupan las dos bases.

**`Collection::compact_file(path, engine)`** lo hace en su sitio sobre un
fichero, que es el uso normal tras `train`. La base tiene que estar cerrada
(`AlreadyOpen` si sigue abierta en este proceso; otro proceso que la tenga
abierta perdería sus escrituras). Copia a `path` + `COMPACT_SUFFIX`
(`.compacting`) junto a ella, conservando su página y su cifrado; hace
`fsync` del temporal; lo renombra sobre `path`; hace `fsync` del directorio
(en Unix) y la devuelve abierta. Tras un corte en cualquier punto, en `path`
queda la base vieja o la copia, enteras. Si la copia falla, el temporal se
borra y `path` no cambia. Un temporal que haya quedado de una llamada
cortada se borra al empezar. Medido tras
`train` a 100.000 vectores sin texto, en ~1 s:

| D | antes | copia |
|---|---|---|
| 384 (1 bit) | 541 B | 467 B |
| 768 (1 bit) | 1.031 B | 907 B |

Con el mismo recall y las mismas consultas por segundo. A D = 768 se van
también ~50 B por vector de hojas medio llenas.

El magic del fichero ya distingue kioku de inro (`"KIOKUDB\x01"`). La
versión de esquema de la colección va en META (`schema = 2`), aparte de la
versión de formato del motor. El esquema 1 guardaba la lista en el valor de
VECS; no hay migración porque no llegó a haber bases en uso, y `open` lo
rechaza con `SchemaTooOld`. El esquema 3 es el 2 más el índice léxico
(§13): una base sin índice léxico se sigue escribiendo como 2, para que la
abran binarios anteriores, y una con índice léxico como 3, que esos binarios
rechazan con `SchemaTooNew` en vez de escribir fragmentos sin indexar.

## 10. Invariantes nuevos

`Collection::check()` comprueba 1, 2, 3 (longitudes de código e int8) y 6,
más `next_id`/`next_source` por encima de todo id usado; el 4 lo cubre la
prueba de fallos inyectados de `tests/collection.rs` y `tests/ivf.rs`. Del 5
se comprueba la parte estructural (centroides `0..nlist`, listas en rango,
todo en la lista 0 con índice plano): que cada código esté calculado sobre
su centroide no se puede verificar sin el f32 original.
`check()` los recorre todos, igual que `audit_pages` recorre las
páginas.

1. Cada `id` en LISTS tiene exactamente un código en CODES, bajo la lista
   que dice LISTS, exactamente un PAYLOAD (en el esquema 6, como mucho uno
   y nunca vacío) y, con re-rank, exactamente un
   int8: en VECS (esquemas 2 y 3) o legible entero y sin lápida en la región
   (esquema 4). En la región no hay páginas sin ningún vivo, y el espacio del
   otro formato está vacío. Con `rerank: false`, los dos están vacíos.
2. `count` en META es igual al número de entradas de LISTS.
3. `model`, `dim`, `metric`, `rerank` y `seed` no cambian tras la creación.
4. Cada inserción, borrado, `replace_source` y `train` es **una** transacción.
5. Todo código de la lista `l` está calculado sobre el residuo del centroide
   `l` vigente. `train` reescribe centroides y códigos en la misma transacción.
6. SOURCE_URI y SOURCES son inversos exactos. SOURCE_IDS enumera exactamente
   los ids cuyo PAYLOAD apunta a esa fuente. En el esquema 6, SOURCE_IDS
   está vacío y SOURCE_RANGE tiene un rango por fuente con fragmentos,
   ordenados y sin solaparse, citados por su SOURCE_URI y con todo id vivo
   dentro de alguno.
7. Con índice léxico, TERMS, POSTINGS, `lex_docs` y `lex_tokens` son
   exactamente los que salen de tokenizar los textos de PAYLOAD; sin él,
   TERMS y POSTINGS están vacíos. `check()` lo comprueba reconstruyendo el
   índice desde los textos.
8. Con grafo (`graph` en META), GRAPH se lee entero, valida, tiene tantos
   nodos como dice META, sus ids están por debajo de la marca y la marca no
   pasa de `next_id`. Sin grafo, GRAPH está vacío.

## 11. API

```rust
pub struct CollectionOpts {
    pub model: String,
    pub dim: u32,
    pub metric: Metric,
    pub rerank: bool,          // true por defecto
    pub ivf_threshold: u32,    // 20_000 por defecto
    pub seed: u64,             // DEFAULT_SEED por defecto
}
// CollectionOpts::new(model, dim, metric) rellena el resto.

impl Collection {
    pub fn create(storage: Box<dyn Storage>, opts: CollectionOpts) -> Result<Self>;
    pub fn create_with(storage: Box<dyn Storage>, opts: CollectionOpts, engine: Options) -> Result<Self>;
    pub fn open(storage: Box<dyn Storage>) -> Result<Self>;
    pub fn open_with(storage: Box<dyn Storage>, engine: Options) -> Result<Self>;

    // `insert` falla con `SourceExists` si la URI ya está.
    pub fn insert(&self, source: &SourceRef, chunks: &[Chunk]) -> Result<Vec<u64>>;
    pub fn replace_source(&self, source: &SourceRef, chunks: &[Chunk]) -> Result<Vec<u64>>;
    pub fn delete_source(&self, uri: &str) -> Result<bool>;
    pub fn delete(&self, id: u64) -> Result<bool>;

    pub fn search(&self, query: &[f32], opts: &SearchOpts) -> Result<Vec<Hit>>;
    pub fn train(&self, opts: &TrainOpts) -> Result<TrainReport>;  // TrainNeedsVectors sin int8
    pub fn train_advised(&self) -> Result<bool>;
    pub fn compact_into(&self, storage: Box<dyn Storage>, engine: Options) -> Result<Collection>;  // CatalogInUse
    pub fn compact_file(path: &Path, engine: Options) -> Result<Collection>;  // AlreadyOpen, CatalogInUse; std
    pub fn list_sizes(&self) -> Result<Vec<u64>>;
    pub fn stats(&self) -> Result<Stats>;
    pub fn check(&self) -> Result<bool>;
    pub fn set_probe(&self, v: &[f32]) -> Result<()>;
    pub fn probe_similarity(&self, v: &[f32]) -> Result<Option<f32>>;
    pub fn set_default_min_score(&self, s: Option<f32>) -> Result<()>;
    pub fn default_min_score(&self) -> Result<Option<f32>>;
    pub fn info(&self) -> &Info;
    pub fn code_bits(&self) -> Result<u8>;  // train puede subirlos (§4.4)
    pub fn db(&self) -> &Db;
}

pub fn search(bases: &[&Collection], query: &[f32], opts: &SearchOpts) -> Result<Vec<Hit>>;
```

Se sigue exponiendo `Db`. `Collection::db()` devuelve el motor para que griu
guarde metadatos propios en los espacios `0x40`..`0x7F`, que kioku no toca.

Errores nuevos (todos `Copy`, sin cadenas, como el resto de `Error`):
`InvalidDimension`, `DimensionMismatch { expected, found }`,
`NonFiniteVector`, `CodeLength`, `ZeroVector` (coseno con vector nulo),
`ModelMismatch { a, b }` (posiciones de las dos bases), `NotACollection`
(base kioku válida sin META de colección), `SchemaTooNew`, `SchemaTooOld`,
`PageTooSmall { need, have }`, `SourceExists` y `CorruptRecord { ns }`.

`no_std`: los cuantizadores (rotación, RaBitQ, int8, distancias) son `alloc`
a secas y compilan sin `std`, igual que el formato de página. `Collection`
necesita `Db` y por tanto `std`.

## 12. Fases

| Fase | Entrega | Criterio de salida |
|---|---|---|
| 1 ✅ | `quant/`: rotación estructurada, RaBitQ 1 bit, int8, distancias | Cumplido: error medio de la estructurada 0,0094 frente a 0,0099 de la densa a D = 768 (0,0172 / 0,0177 a 384; 0,023 / 0,026 a 256), y 7× mayor sin rotar; proptest sobre D de 1 a 4096; bytes dorados fijados |
| 2 ✅ | `Collection` plana: META, VECS, CODES, PAYLOAD, fuentes, `search` multi-base, umbral | Cumplido: recall@10 = 1,0 frente a fuerza bruta **sobre el int8** (la poda por cota no pierde nada). Frente a f32 se pedía ≥ 0,975 y se midió **0,964** (D = 384, 5.000 vectores anisótropos): son casi empates del int8, con peor pérdida de 0,0013 de coseno. Se decidió aceptar el int8 en vez de pasar a f16 (el doble de disco), y el criterio frente a f32 pasó a ser una pérdida ≤ 0,002; invariantes 1–6 en `check()`; inyección de fallos a mitad de `replace_source` sin estado intermedio visible |
| 3 ✅ | IVF: `train`, asignación al insertar, `nprobe` | Cumplido: recall@10 **0,999** frente a la plana con 100.000 vectores (D = 128, nlist 316, nprobe 40); 0,955 con nprobe 8 y 0,986 con 16. Datos de dimensión intrínseca baja (racimos en 16 dimensiones proyectados a 128), con los parámetros fijados antes de medir. Con datos casi isótropos (5.000 racimos solapados) el recall cae a 0,18–0,67: ahí no hay vecinos significativamente más cercanos y ningún índice aproximado lo arregla. En release: entrenar 7,2 s, 4,4 ms por consulta IVF frente a 22 ms plana |
| 4 ✅ | Medidas | Hecho con `cargo run --release --example medidas`, sobre datos sintéticos con la estructura de los de la fase 3. El recall con embeddings reales queda pendiente de que griu elija modelo. Disco y RAM en §9 y §3. Latencia con el fichero en la caché del sistema operativo y lecturas por consulta en la tabla de abajo |
| 5 | Ajuste | `ivf_threshold` y `nprobe` por defecto fijados con las medidas de la fase 4; decisión sobre RaBitQ extendido (§4.4). Objetivo de rendimiento: **≥ 1.000 consultas/s en un solo hilo** (p50 ≤ 1 ms) con 100.000 vectores, IVF con el `nprobe` por defecto y recall@10 ≥ 0,99, a D = 384, 768 y 1024. En la fase 4 se midieron 170–240. **Con embeddings reales** (MiniLM, D = 384, `bench/rivales/`) las dos cosas a la vez no se alcanzan con este IVF: recorriendo todas las listas el recall es 0,994, así que lo que se pierde es la partición, no la cuantización; y llegar a 0,99 pide `nprobe` ≈ 250 de 316. Un k-means más largo (25 iteraciones, muestra ×4) da +0,004; 1.000 listas, +0,01 a igual velocidad con un entrenamiento 6 veces más largo. Se fija `nprobe` = ⌈nlist / 6⌉: 0,948 a ~1.020 consultas/s. A `nprobe` 40, de ~870 µs por consulta, 467 µs son las ~170 lecturas de VECS del re-rank y 269 µs el escaneo; abaratar el re-rank (opción pendiente) dejaría llegar a ~0,96 sin bajar de 1.000, y asignar cada vector a dos listas (SOAR), más |
| 6 | Búsqueda léxica (BM25) en la misma base, híbrida con la vectorial | BM25 hecho (§13), con `search_text` sobre una base o varias. Falta la búsqueda híbrida |

**Fase 4, consultas** (k = 10, 200 consultas; la caché del sistema
operativo está caliente, así que las lecturas son las que irían a disco
con ella fría):

| D | N | plana p50 / p99 | lecturas plana | IVF nprobe 8 | IVF por defecto | recall IVF por defecto |
|---|---|---|---|---|---|---|
| 384 | 20.000 | 5,0 / 5,8 ms | 419 (1,6 MiB) | 0,70 ms, 125 lect., 0,936 | 1,20 ms (nprobe 18), 180 lect. | 0,991 |
| 384 | 100.000 | 24,7 / 31,7 ms | 1.809 (7,1 MiB) | 1,41 ms, 250 lect., 0,970 | 4,21 ms (nprobe 40), 519 lect. | 0,998 |
| 768 | 20.000 | 5,8 / 6,5 ms | 628 (2,5 MiB) | 0,76 ms, 141 lect., 0,930 | 1,27 ms, 212 lect. | 0,990 |
| 768 | 100.000 | 28,0 / 29,4 ms | 2.938 (11,5 MiB) | 1,61 ms, 279 lect., 0,962 | 4,90 ms, 674 lect. | 0,999 |
| 1024 | 20.000 | 6,4 / 7,2 ms | 419 (3,3 MiB) | 1,01 ms, 113 lect., 0,933 | 1,61 ms, 165 lect. | 0,984 |
| 1024 | 100.000 | 31,1 / 35,7 ms | 1.926 (15,0 MiB) | 2,05 ms, 223 lect., 0,964 | 5,79 ms, 506 lect. | 1,000 |

Entrenar 100.000 vectores lleva 9,0 s a D = 384, 15,8 s a 768 y 21,6 s a
1024; 20.000 vectores, de 1,6 a 4 s (esquema 2; con el 1 eran 11,5, 18,6 y
25,5 s). Llenar 100.000 vectores lleva de 8 a 17 s.

**Coste del motor al sobrescribir.** Sobrescribir claves existentes una a
una en un árbol denso es caro: ~150 µs por `put` con valores de 2 B y hojas
de 8 KB, frente a ~15 µs al anexar en un espacio vacío. Crece con las
entradas por hoja. Por eso `train` vacía LISTS con `delete_range` y la
vuelve a llenar en orden, en vez de sobrescribirla: sobrescribiendo, el
esquema 2 entrenaba un 55 % más lento que el 1. No afecta a la búsqueda,
pero sí a cualquier actualización masiva. Es candidato a mirar en la fase 5.

**Fase 5, búsqueda** (D = 768, N = 100.000, nprobe 40, 1.000 consultas,
`cargo run --release --features profile --example medidas -- search`):

| Paso | p50 | consultas/s por hilo | Lo que cambió |
|---|---|---|---|
| Punto de partida | 5,15 ms | 191 | — |
| `Cursor::for_each` | 3,96 ms | 250 | una lectura de página por hoja y no por entrada, sin asignar por entrada |
| Índice en RAM | 1,62 ms | 614 | centroides y listas en memoria; 122 lecturas por consulta en vez de 675 |
| Estimación por tabla | 1,05 ms | 937 | factores por código precalculados al cargar la lista; tabla de 256 entradas por byte en vez de popcount |

Recall@10 frente al top-k exacto en f32: 0,992 en todos los pasos. Con los
cuatro pasos, a las tres dimensiones:

| D | p50 | consultas/s por hilo | recall@10 exacto | índice en RAM |
|---|---|---|---|---|
| 384 | 0,93 ms | 1.057 | 0,991 | 7,3 MiB |
| 768 | 1,06 ms | 925 | 0,992 | 12,4 MiB |
| 1024 | 1,48 ms | 667 | 0,994 | 15,7 MiB |

**Estimación.** Costaba ~86 ns por código a D = 768: 54 de popcount, que
sin la instrucción POPCNT (el x86-64 base para el que compila Rust por
defecto) se hace por software, y 22 de la cota, por las dos raíces de
`fmath::sqrt`, que son Newton con seis divisiones. Ahora `Code::factors`
precalcula al cargar la lista lo que no depende de la consulta, y
`Query::estimate_scan` suma `Σ u_i` con una tabla por consulta de 256
entradas por byte del código: 34 ns por código, la mitad, con el mismo
valor que `estimate`. Bajar más pide SIMD (búsqueda en tabla de 16 entradas
por registro, como FastScan), y en Rust estable eso es `unsafe`. Hecho más
tarde con el crate `wide`, sin `unsafe` propio: ver §15.

**Lo que queda, D = 768:** estimación 540 µs, lectura del int8 para re-rank
306 µs (43 `get` por consulta), PAYLOAD y SOURCES 139 µs (20 `get`). Cada
`get` cuesta ~6,5 µs con 4 páginas de caché: dos fallos de ~3,3 µs, de los
que ~2,2 son el CRC de la página de 4 KB y 0,7 el `pread`. Con la caché
lineal de entonces, una caché mayor no ayudaba: `Cache::lookup` recorría
todas las entradas y `fill` desalojaba con otro recorrido, así que con
1.024 páginas el `get` bajaba a 0,96 fallos pero subía a 8,8 µs.

**Caché O(1).** `Cache` es ahora un mapa de página a hueco más una lista
doblemente enlazada en orden de uso, con la víctima LRU exacta en la cola.
Con 4 páginas no cambia nada (no hay recorrido que ahorrar). Con más, la
caché por fin rinde (D = 768, con `profile`; las lecturas al almacenamiento
son las mismas que con la lineal, lo que baja es el coste de cada acierto):

| `cache_pages` | lecturas por consulta | rerank_read, lineal → O(1) | hits, lineal → O(1) |
|---|---|---|---|
| 4 | 122 | 303 → 321 µs | 140 → 150 µs |
| 64 | 98 | 325 → 289 µs | 83 → 75 µs |
| 256 | 72 | 337 → 244 µs | 69 → 54 µs |
| 1.024 | 50 | 411 → 174 µs | 104 → 47 µs |
| 4.096 | 39 | — → 161 µs | — → 28 µs |

Sin `profile`, con la caché O(1):

| D | `cache_pages` | p50 | consultas/s por hilo |
|---|---|---|---|
| 384 | 4 / 256 / 1.024 | 0,94 / 0,67 / 0,64 ms | 1.034 / 1.471 / 1.538 |
| 768 | 4 / 256 / 1.024 | 1,06 / 0,91 / 0,82 ms | 929 / 1.050 / 1.199 |
| 1024 | 4 / 256 / 1.024 / 4.096 | 1,52 / 1,14 / 1,10 / 1,02 ms | 649 / 869 / 895 / 951 |

El recall no cambia. La caché cuesta `cache_pages` páginas por base
abierta: 1.024 páginas son 4 MiB con páginas de 4 KB (D ≤ 768) y 8 MiB con
las de 8 KB (D = 1024). `Options::default()` sigue en `cache_pages: 4`;
las colecciones usan `DEFAULT_CACHE_PAGES` = 1.024 (ver la RAM en §3). Con
ese valor por defecto:

| D | p50 | consultas/s por hilo | lecturas por consulta | recall@10 exacto |
|---|---|---|---|---|
| 384 | 0,65 ms | 1.515 | 66 | 0,991 |
| 768 | 0,84 ms | 1.169 | 50 | 0,992 |
| 1024 | 1,10 ms | 896 | 41 | 0,994 |

D = 1024 sigue por debajo del objetivo de 1.000 consultas/s.

**Varios hilos.** `KIOKU_THREADS=1,2,4,8,16` en el modo `search` de
`examples/medidas.rs` mide el escalado de dos maneras: todos los hilos sobre
una misma `Collection` («compartida») y cada uno sobre su propia base, una
copia del mismo fichero («una por hilo»), que es el caso de griu. Con una
sola `Mutex<Cache>` por base, a 8 hilos la compartida se atascaba a D = 384:
5.961 consultas/s, menos que con 4 hilos. Perfilada, ~15 % del tiempo de
los hilos era esperar ese cerrojo, que toma toda lectura de página, también
un acierto (mueve la página en la LRU).

La caché va ahora partida en shards por número de página (`pager::Shards`):
hasta 16, de al menos 64 páginas, cada uno con su cerrojo, su LRU y su parte
del presupuesto. Las dos invariantes de la caché valen por shard (ver
`docs/invariantes.md` §16), y una caché de menos de 128 páginas se queda en
un shard, con la LRU exacta. De paso, una lectura ya no toma el `Mutex` de
las páginas aparcadas si no hay ninguna (`Pager::staged`), ni el `RwLock`
de la geometría (el tamaño de página se copia al abrir), y el contador de
lecturas va por shard. Ryzen 7 3700X (8 núcleos, 16 hilos), 100.000
vectores, nprobe 40, caché de 1.024 páginas, consultas/s totales con 8 hilos:

| D | compartida, antes → shards | una por hilo | 1 hilo |
|---|---|---|---|
| 384 | 5.961 → 10.748 | 11.122 | 1.826 |
| 768 | 6.707 → 8.824 | 8.735 | 1.397 |
| 1024 | 5.336 → 6.896 | 6.299 | 1.032 |

Hasta 4 hilos el escalado es casi lineal (3,4–3,7×), y con 8 queda en
5,9–7,6×, igual en los dos modos: el límite ya es la máquina, no la base.
Con 16 (SMT) la compartida aún gana algo y la latencia se dobla. Con un
solo hilo no cambia nada fuera del ruido. Las cifras a varios hilos varían
±10 % entre corridas.

Lo que esto dice para la fase 5:

- Con 20.000 vectores el IVF ya es 4–5 veces más rápido que la plana, con
  recall ≥ 0,984. `ivf_threshold` puede bajar; el límite lo marca el coste
  de entrenar, no la búsqueda (el fichero ya no se duplica: esquema 2).
- La búsqueda plana con 100.000 vectores lee 7–15 MiB por consulta. En flash
  con la caché fría eso pesa más que los 25–31 ms medidos aquí.

**Objetivo de QPS** (decidido tras la fase 4): griu es de propósito
general, pero local, y una IA local hace pocas búsquedas por pregunta frente
a los segundos que tarda en generar. El caso exigente es la ingesta, si
cada inserción busca duplicados. Por eso el objetivo es 1.000 consultas/s
por hilo, no cifras de servidor. Se descartó perseguir ~500.000 QPS: a
100.000 vectores no lo da ningún índice en una máquina de 8 núcleos, y
exigiría un grafo en RAM, contrario a §1 y a §5.2. Las búsquedas escalan con
los núcleos, también sobre una misma base (ver «Varios hilos», arriba). Si hiciera falta más, la vía es una
búsqueda por lotes, no cambiar el índice.

**Pregunta de la fase 4, resuelta con el esquema 2**: la lista salió de VECS
a su propio espacio, LISTS (§9), y `train` ya solo reescribe CODES y LISTS.
Ver la tabla de tamaños de §9.

Datos de prueba: la fase 2 usa vectores sintéticos con semilla fija. Las fases
3 y 4 usan además un volcado real de embeddings (GloVe o un corpus propio
embebido con el modelo de griu), porque los vectores aleatorios uniformes no
tienen la estructura de cluster que hace funcionar a IVF, y medir con ellos
daría un recall engañosamente malo.

## 13. Búsqueda léxica (BM25)

Los embeddings fallan con nombres exactos, identificadores, códigos y
cifras. Para eso la colección puede llevar un índice invertido BM25 sobre
`Chunk::text`, en el mismo fichero. Se activa al crear, con
`CollectionOpts::lexical`, y no cambia después.

**Mismas transacciones.** `insert`, `replace_source`, `delete_source` y
`delete` actualizan el índice léxico dentro de su transacción (invariante
4), así que un lector nunca ve un fragmento con vector y sin términos, ni al
revés. Al borrar, los términos se recalculan desde el texto de PAYLOAD: no
se guarda una lista de términos por fragmento.

**Tokenizador** (`collection/lexical/tokenize.rs`), pensado para inglés,
que es el idioma inicial de griu:

- palabras: tramos de letras, dígitos y `_`;
- minúsculas Unicode y acentos latinos plegados a ASCII;
- identificadores (`snake_case`, `parseKeyValue`, `HTTPServer`): el entero,
  sin raíz, más cada parte como palabra suelta;
- las 33 stopwords de Lucene para inglés, solo en palabras sueltas;
- raíz de Porter (el algoritmo original) en palabras ASCII de solo letras;
- términos de más de 64 bytes, fuera.

El tokenizador es parte del formato: cambiarlo cambia los términos ya
indexados, así que exige otro esquema.

**Disposición.** TERMS guarda por término su `df` y el último id. POSTINGS
guarda las apariciones en bloques de hasta 128, bajo la clave
`término ++ 0x00 ++ último id del bloque`. Cada aparición lleva id (como
diferencia con la anterior), `tf` y la longitud del fragmento, en varints:
BM25 puntúa con un solo recorrido de cada bloque, sin una lectura por
candidato. Los ids solo crecen, así que insertar anexa al último bloque de
cada término. Borrar deja bloques a medio llenar, que no se fusionan. META
lleva `lex_docs` y `lex_tokens` para la longitud media.

**Búsqueda.** `search_text(bases, query, k)` y `Collection::search_text`.
BM25 con `k1 = 1,2` y `b = 0,75`. Las estadísticas del corpus (fragmentos,
longitud media y `df`) se suman entre las bases de la consulta, así que las
puntuaciones son las de una sola base con todo y se pueden mezclar. Solo
se devuelven fragmentos con algún término de la consulta. No hay umbral:
BM25 no tiene escala absoluta. Una base sin índice léxico da
`LexicalDisabled`.

**Recorrido con poda MaxScore** (`collection/lexical/rank.rs`; Turtle y
Flood, 1995). Los fragmentos se recorren documento a documento, en orden de
base e id, con un cursor por término. Cada término aporta como mucho
`w·(k1 + 1)`. Ordenados por esa cota, los términos cuya suma no supera la
puntuación del k-ésimo resultado dejan de recorrerse: solo se consultan
para los candidatos que traen los demás, y se llega a cada candidato
saltando bloques por su clave (el último id), sin decodificarlos. El
resultado es idéntico al de puntuar todas las apariciones: la puntuación
final se suma en el mismo orden y solo se descarta lo que no puede entrar.
Una prueba lo compara con la versión exhaustiva.

**Medido** con 100.000 textos de DBpedia (~50 palabras, ~315 bytes) y
`Sync::Commit`, Ryzen 7 3700X:

| | sin índice léxico | con índice léxico |
|---|---|---|
| fichero | 83,3 MiB | 128,5 MiB (+470 B por fragmento) |
| páginas vivas | 21.302 | 28.018 (+275 B por fragmento) |
| construir, fuentes de 1.000 | 6,3 s | 100 s |
| `search_text`, consultas de 4 palabras, 1 hilo, sin poda | — | 1.081 consultas/s, 0,92 ms |
| `delete_source` de 1.000 fragmentos | — | 1,6 s |
| `check()` | — | 3,3 s |

- **Con poda MaxScore**, sobre la base de §14 (los mismos textos) y otras
  consultas de 4 palabras (~18.900 apariciones por consulta entre todos sus
  términos): 0,17 ms y ~6.000 consultas/s con `k` = 8, frente a 1,1 ms y
  ~900 consultas/s puntuando todas las apariciones.
- **La construcción es el punto débil:** ~1 ms por fragmento, porque cada
  término nuevo es una escritura aleatoria en el árbol (TERMS y su bloque).
  Al ritmo de griu, que indexa unos pocos documentos cada vez, pesa mucho
  menos que calcular el embedding del fragmento.
- **Con `Sync::Never` el fichero crece a 375 MiB:** las páginas que libera
  cada transacción no se reutilizan hasta el siguiente punto durable (hasta
  16 transacciones), y cada carga de 1.000 fragmentos reescribe miles de
  hojas. Las páginas vivas son las mismas.

La búsqueda híbrida, que combina esta lista con la vectorial, está en §14.

## 14. Búsqueda híbrida (vectorial + BM25)

`search_hybrid(bases, embedding, text, opts)` y
`Collection::search_hybrid` (`collection/hybrid.rs`). Calcula las dos listas
del conjunto de bases, la vectorial (como `search`) y la BM25 (como
`search_text`), y las funde por posición con *Reciprocal Rank Fusion*:

    rrf(d) = Σ_listas peso / (rrf_k + posición de d en la lista)

con la posición empezando en 1. No se suman las puntuaciones porque no son
comparables: un coseno frente a una suma de pesos BM25 sin escala.

- **Opciones** (`HybridOpts`): `k`; `depth`, candidatos por lista (20 por
  defecto; se usa `max(depth, k)`); `rrf_k` = 60, el del artículo original
  (Cormack, Clarke y Büttcher, 2009); `vector_weight` y `text_weight`, 1
  por defecto, y con 0 la lista ni se calcula; `min_score` y `nprobe`, que
  solo afectan a la lista vectorial; y `max_rerank`.
- **`max_rerank`, 80 por defecto.** Corta el re-rank int8 de la lista
  vectorial tras ese número de candidatos (como poco, `depth`). Es lo que
  pone a la híbrida por encima de 1.000 consultas/s: cada candidato
  re-rankeado es una lectura de VECS, que cuesta ~3 µs cuando la página no
  está en la caché de la base (0,44 µs si está), y sin tope el re-rank
  hace ~150 lecturas con `k` = 8 y ~310 con `k` = 20. `search` no tiene
  tope.
- **`Hit::score` es la puntuación RRF.** Solo sirve para ordenar. A igual
  puntuación gana la mejor posición en alguna lista; luego la base que va
  antes y el id menor.
- **Una instantánea por base:** las dos listas se leen con la misma
  `ReadTxn` de cada base. PAYLOAD y SOURCES se leen solo para los `k`
  finales, no para los `2·depth` candidatos.
- **Requisitos:** las de las dos búsquedas. Mismo modelo, dimensión y
  métrica (`ModelMismatch`) e índice léxico en todas (`LexicalDisabled`),
  aunque un peso sea 0. Un texto sin términos útiles deja solo la lista
  vectorial.

**Medido** con 100.000 textos de DBpedia y sus embeddings reales de
all-MiniLM-L6-v2 (D = 384), IVF entrenado (316 listas, `nprobe` por
defecto), `Sync::Commit`, 1 hilo, `k` = 8, 500 consultas vectoriales
emparejadas con consultas de texto de 4 palabras, Ryzen 7 3700X. Rangos de
varias pasadas:

| búsqueda | consultas/s |
|---|---|
| `search`, `k` = 8 | 1.050–1.130 |
| `search_text`, `k` = 8 | 5.850–6.240 |
| híbrida sin poda MaxScore ni tope, `depth` = 20 | 409–477 |
| `search_hybrid`, `depth` = 10 | 1.100–1.150 |
| `search_hybrid`, `depth` = 20 (por defecto) | 1.010–1.083 |

El tope cuesta poco recall a la lista vectorial (recall@8 contra el top-10
exacto, `k` = 8, 1.000 consultas):

| tope de re-rank | recall@8 | ms de `search` |
|---|---|---|
| sin tope | 0,950 | 0,92 |
| 120 | 0,948 | 0,77 |
| 100 | 0,947 | 0,74 |
| 80 | 0,944 | 0,75 |
| 60 | 0,938 | 0,65 |
| 40 | 0,923 | 0,61 |

- **La híbrida cuesta las dos búsquedas sumadas**; la fusión no se nota.
  Con la poda, BM25 es ~0,17 ms y el resto es la lista vectorial.
- **`depth` = 20 por defecto.** Con 10 hay más margen sobre las 1.000
  consultas/s. No se ha medido la calidad de la fusión según `depth`:
  haría falta un conjunto con relevancia anotada.
- **El mismo tope en `search`** la subiría de ~1.100 a ~1.350
  consultas/s a cambio de 0,006 de recall. No se ha hecho: `SearchOpts` no
  lo tiene.
- Construir esta base costó 97 s, igual que en §13: los embeddings no
  cambian el coste del índice léxico.
- La base de §13 llevaba embeddings sintéticos, sin estructura (coseno
  top-1 medio 0,106 frente a 0,563 con los reales): vale para BM25, pero
  no para medir la búsqueda vectorial.

## 15. SIMD, FastScan y re-rank en RAM

Tres cambios tomados de FAISS. Ninguno cambia el formato del fichero ni los
resultados: las estimaciones y las puntuaciones son las mismas, bit a bit.
(La segunda ronda, §15.1, cambia el orden de sumas del producto int8 del
re-rank: la puntuación puede diferir en los últimos bits.)

- **SIMD con `wide`.** Es la segunda dependencia de runtime, justificada en
  `Cargo.toml`. Da tipos de registro (`u8x32`, `f32x8`…) con una API segura.
  El `unsafe` queda dentro de `wide` y `safe_arch`, y `unsafe_code =
  "forbid"` sigue en pie. `wide` elige las instrucciones al compilar, así
  que `.cargo/config.toml` fija `target-cpu=x86-64-v3` (AVX2) para este
  repositorio. Quien use kioku como dependencia elige su propia CPU; sin
  AVX2 ni SSSE3, `wide` usa su respaldo escalar y todo sigue funcionando,
  más lento.
- **Escaneo FastScan** (`rabitq::pack_block`, `Query::estimate_block`). La
  lista en RAM guarda los bits en bloques de 32 códigos traspuestos: por
  cada byte del código, 32 bytes seguidos, uno por código. La consulta
  prepara dos tablas de 16 entradas por byte, una por nibble, con la suma de
  `u_i` de sus cuatro coordenadas. Una búsqueda en registro (`pshufb`)
  resuelve un nibble para los 32 códigos a la vez. Las sumas se acumulan en
  `u16`, pares e impares por separado, y se vuelcan a `u32` cada 512 bytes,
  antes de que puedan desbordar. Son las mismas sumas enteras que con la
  tabla de 256 entradas de antes. El test
  `the_block_scan_matches_single_scans` lo comprueba bit a bit, con bloques
  incompletos y a D = 8.192, por encima del volcado.
- **Poda por bloque.** Tras estimar un bloque, una máscara marca los códigos
  que podrían entrar en `lower` o ser candidatos con el `τ` de ese momento.
  Solo esos se recorren, en orden. Como `τ` solo sube, un código descartado
  no habría hecho nada en el recorrido de uno en uno.
- **Re-rank en RAM** (`hot::Vecs`), lo que FAISS llama *refine*. La primera
  búsqueda con re-rank lee VECS entero, en un recorrido secuencial, al
  índice en RAM. Desde entonces, cada candidato re-rankeado es una búsqueda
  binaria por id en vez de un `get` del árbol: ~0,2 µs frente a ~3 µs. El
  precio es `dim + 12` bytes de RAM por vector, unos 39 MiB con 100.000
  vectores a D = 384. Cuenta para el `Budget` como el resto del índice en
  RAM, y se suelta con él. Se vuelve a cargar tras cada commit, como las
  listas.
- **Producto int8 con `f32x8`.** Mismos ocho carriles y sin FMA, así que el
  resultado es el mismo que el del bucle escalar.

**Medido** con la base de §14: 100.000 vectores reales, D = 384, IVF de 316
listas, 1 hilo, Ryzen 7 3700X, `k` = 8, 500 consultas:

| paso | `estimate` | lectura del re-rank | `search`, consultas/s |
|---|---|---|---|
| antes | 356 µs | 429 µs | ~1.090 |
| + FastScan | 136 µs | 419 µs | ~1.480 |
| + re-rank en RAM | 143 µs | 36 µs | ~3.400 |
| + poda por bloque e int8 SIMD | 92 µs | 32 µs | 3.900–4.150 |

Compilar para x86-64-v3 sin cambiar código no daba nada: las tablas de 256
entradas ya no dependían de POPCNT.

Con el margen ganado, el recall se puede subir con `nprobe` (recall@8 contra
el top-10 exacto):

| `nprobe` | recall@8 | `search`, consultas/s |
|---|---|---|
| 53 (por defecto, `nlist/6`) | 0,950 | ~4.000 |
| 80 | 0,964 | ~3.450 |
| 120 | 0,974 | ~2.800 |
| 160 | 0,981 | ~2.400 |
| 316 (todas) | 0,994 | ~1.380 |

El objetivo de la fase 5 (recall ≥ 0,99 y ≥ 1.000 consultas/s a la vez),
que con datos reales no se alcanzaba (§12), queda cumplido recorriendo
todas las listas. `nprobe` por defecto no se ha cambiado.

`search_hybrid` sube de ~1.080 a 2.200–2.600 consultas/s con `depth` = 20.
Su tope de re-rank (`max_rerank`, §14) ya pesa poco, porque cada re-rank
cuesta ahora ~0,3 µs, pero se mantiene.

### 15.1 Segunda ronda, hacia 10.000 consultas/s

- **Estimación, cota y máscara en registros.** Los factores de cada bloque
  se guardan por columnas (`BlockFactors`), y `estimate_block`, `l2_block`
  y `bound_block` trabajan con `f32x8`, con las mismas operaciones carril a
  carril: mismos valores que el camino de uno en uno. Las máscaras salen de
  comparaciones en registro. Si ningún código del bloque entra en `lower`,
  `τ` no cambia y los candidatos son directamente los bits de la máscara.
- **`weighted_block`** suma dos bytes del código en `u8` antes de ensanchar
  a `u16`. Acumula además el `u16` entero y corrige la parte baja al final
  (el truco de FAISS), con una operación menos por vuelta. Ya no se
  construye la tabla de 256 entradas por consulta: el camino de uno en uno
  usa los planos con POPCNT.
- **Re-rank.** Cada lista guarda la posición en `Vecs` del vector de cada
  código, así que el re-rank no busca el id. `Vecs` indexa por id directo
  si los ids son casi seguidos. Los candidatos salen de un montículo de
  claves `u64` en vez de ordenarse todos. Los vectores de los 8 siguientes
  se piden a la caché (`prefetch`, de `safe_arch`). El producto int8 usa
  cuatro registros (`Int8::dot_fast`): otro orden de sumas, así que la
  puntuación puede diferir de antes en los últimos bits.
- **`probe`** usa un producto `f32` con cuatro registros (`quant::dot_fast`,
  solo para ordenar, nunca para algo que se guarde). Selecciona las
  `nprobe` listas sin ordenar todas.
- **CRC de página con `pclmulqdq`** (`crc32::fold`), el plegado de Intel
  con las constantes de zlib-ng. Es el mismo CRC; el test contra la versión
  byte a byte lo cubre. Necesita `+pclmulqdq` en `.cargo/config.toml`.

Misma base, 1 hilo fijado a un núcleo, sin `profile`, `k` = 8:

| | µs por consulta | consultas/s |
|---|---|---|
| tras §15 | ~152 | ~6.600 |
| + estimación, cota y máscara en registros | ~148 | ~6.750 |
| + montículo, `probe` rápido, filas por pares | ~136 | ~7.350 |
| + precarga del re-rank | ~126 | ~7.900 |
| + CRC con `pclmulqdq` | ~121 | ~8.200 |
| + int8 con cuatro registros, selección final | 112–115 | 8.700–8.900 |

Recall sin cambios: 0,950 con `k` = 8. `search_text` pasa a ~7.000
consultas/s y `search_hybrid` (`depth` = 20) a ~3.700, sobre todo por el
CRC.

**Lo que queda, aproximadamente:** el escaneo ~30 µs (el bucle ya está
cerca de su límite: ~17 instrucciones por par de bytes de código), el resto
de `top_ids` ~28 µs, las lecturas de PAYLOAD y SOURCES de los aciertos
~15 µs (con 64 MiB de caché de páginas bajaría a ~104 µs por consulta, pero
no compensa la RAM), el re-rank ~10 µs, `probe` ~6 µs y preparar la
consulta ~5 µs. Probado sin ganancia: dos bloques por pasada por las tablas
(la versión genérica salía más lenta), y leer un byte del vector siguiente
en vez de `prefetch`.

## 16. Grafo HNSW para bases grandes

Con ~1M de vectores, el IVF se queda en ~2.500 consultas/s por hilo con
recall@10 0,95 (§15.1 y `bench/rivales`, MiniLM de DBpedia, D = 384, Zen 3).
Las palancas del IVF (más listas, k-means más largo, `nprobe` adaptativo,
precarga) no movían esa cifra. Un grafo sí.

**Qué es.** `train` con `IndexKind::Graph`, o con `Auto` desde
`GRAPH_THRESHOLD` (200.000) vectores (un millón con modelos como e5, ver
«Datos en un cono»), construye un HNSW (`hnsw.rs`) sobre los
int8 de VECS, con M = 16 y `ef_construction` = 256, en paralelo, con un
cerrojo por nodo. La construcción navega con distancias int8 × i16
(`Int8::dot_i16`, `vpmaddwd`). Al congelarlo, una pasada hace alcanzable desde la entrada a todo nodo. La
poda heurística dejaba sin aristas de entrada al 0,5 % de los nodos con
puntos casi duplicados, y a veces grupos de dos o tres que solo se apuntan
entre sí: inalcanzables para siempre.

**Cómo se recorre.** No con los int8, sino con códigos RaBitQ de 1 bit
propios del grafo, respecto al más cercano de 256 centroides de k-means.
Cada nodo es un registro alineado de `D/8 + 16` bytes:
`[bits][unos][escala][centroide][‖v‖²]`. A D = 384 es una línea de caché,
frente a las siete del int8. Con un único centro (la media), los datos
agrupados de `tests/graph.rs` daban recall 0,6 con `ef` = 128: el error de
la estimación crece con la norma del residuo.

Con producto escalar y coseno el último campo no es `‖v‖²`, que no usan,
sino `⟨r, u⟩`, con `u` la media de los centroides normalizada. La consulta se
parte en `α·u`, con `α = ⟨q, u⟩`, y el resto, y solo el resto se estima con
los bits: `⟨r, q⟩ = ⟨r, q − α·u⟩ + α·⟨r, u⟩`. Es lo mismo que hace el IVF por
lista (§5.5), aquí con una sola dirección. El grafo empieza entonces por
`KHG2`. Los anteriores, `KHG1`, se siguen leyendo sin centrar, y en L2 se
siguen escribiendo. Un binario anterior da `CorruptRecord` con `KHG2`.

**Por dónde se entra.** Por el nodo al que llevan los niveles altos y por los
representantes de los 32 centroides más cercanos a la consulta (`ENTRIES`).
El representante es el nodo de menor escala de la lista, que es el de menor
residuo. Se calculan al cargar; no se guardan.

**Cómo se puntúa.** Los `ef` mejores por estimación (por defecto 128,
`SearchOpts::ef`) pasan por dos filtros:
1. Un vector de 4 bits por nodo, en RAM con el grafo (`quant::int4`:
   `[escala][‖v‖²][D/2 bytes]`, 200 B a D = 384), sacado del int8 con una
   escala por vector. Da una estimación y una cota:
   `estimación + Z · escala · ‖q‖ / √12`, con `Z` = 3 (`REFINE_Z`).
2. De mayor a menor cota, se lee del árbol el int8 de VECS y se puntúa,
   hasta que la cota del siguiente no llega al `k`-ésimo exacto. Con
   `k` = 10 son ~17 lecturas por consulta.

El int8 no se puede sustituir por algo más pequeño: las puntuaciones de los
diez mejores están a ~0,005 unas de otras, y con 4 bits por coordenada solo
coinciden 9,1 de los 10 del int8; con 7 bits, 9,85. Recortar la escala lo
empeora, porque las coordenadas grandes llevan la señal. Como filtro sí
sirve: los 24 mejores con 4 bits contienen a los 10 del int8 el 99,98 % de
las veces, frente a 96 con los códigos de 1 bit.

**Escrituras.** El grafo no se toca al insertar ni al borrar.
- Un nodo borrado sigue sirviendo de paso: el grafo lleva sus propios
  códigos. Se descarta al puntuar, porque su int8 ya no está en VECS.
- Lo insertado después (id ≥ la marca, el `next_id` al construirlo) se
  puntúa entero, recorriendo VECS desde la marca.
- `train_advised` pide reconstruir cuando eso pasa de `ivf_threshold`, el
  mismo tamaño hasta el que se busca en plano sin índice.
- Entrenar IVF borra el grafo.

**RAM entre commits.** El grafo se guarda en GRAPH, en trozos de 256 KiB, y
en META `graph` = `[generación][marca][nodos][bytes]`. La generación es la
transacción que lo escribió. En RAM se guarda por generación, no por
transacción: sobrevive a los commits, porque su contenido no cambia hasta
el siguiente `train`. Con grafo, la búsqueda no carga el int8 de VECS en
RAM (`hot::Vecs`), que sí se tira en cada commit: antes eran 385 MiB que
volver a leer tras cada escritura.

**Aristas.** Las del nivel 0 van empaquetadas en un hueco fijo por nodo:
`m0` vecinos de los bits justos para numerar los nodos más el relleno
(todo unos). A 1M son 20 bits: 80 B por nodo en vez de 128. Probado sin
hueco fijo (desplazamiento por nodo y solo los ~23 vecinos reales, ~62 B):
cada expansión eran dos fallos de caché encadenados y la búsqueda perdía un
13 %.

**Medido a 1M** (980.300 vectores, 1 hilo fijado, `k` = 10, `rivales` de
punta a punta):

| `ef` | recall@10 | consultas/s | p50 |
|---|---|---|---|
| 96 | 0,944 | ~4.580 | 216 µs |
| 128 (defecto) | 0,959 | ~4.050–4.130 | 242 µs |
| 160 | 0,967 | ~3.660 | 272 µs |

Frente a ~2.500 del IVF con recall 0,95 (`nprobe` 70). Por consulta, con
`ef` 128: recorrido ~128 µs, estimación con 4 bits ~9 µs, ~17 lecturas del
int8 ~62 µs (~3,6 µs cada una: descenso del árbol, `pread` de la hoja y su
validación) y lectura de los aciertos ~35 µs.

| | RSS de consulta | disco | construcción |
|---|---|---|---|
| IVF | 516 MiB | 563 MiB | 112 s |
| grafo, con el int8 en RAM | 629 MiB | 690 MiB | 131 s |
| grafo, aristas compactas | 586 MiB | 644 MiB | 123 s |
| grafo, 4 bits en RAM e int8 leído (el actual) | 395 MiB | 834 MiB | 123 s |

La RSS actual: ~187 MiB de 4 bits, ~75 de aristas, ~61 de códigos, ~8 de
ids y ~48 del proceso. Con el int8 en RAM se llegaba a ~5.200–5.500
consultas/s: los 4 bits cambian un 25 % de velocidad por un 37 % de RAM.

**Datos en un cono.** Con e5 las consultas no se parecen a los vectores, y
el recorrido acaba a menudo en la zona equivocada: con 600.000 vectores
`multilingual-e5-base` (D = 768, seis tipos de texto y código mezclados) y
`ef` 64, 255 de 1.000 consultas no acertaban ninguno de sus diez vecinos. No
es por los códigos: navegar con el int8 exacto da casi lo mismo, y el HNSW de
FAISS en float32 también falla. Recall@10 con `ef` 128 / 512:

| | 128 | 512 |
|---|---|---|
| antes | 0,608 | 0,865 |
| consulta centrada | 0,713 | 0,902 |
| y 32 entradas (el actual) | 0,788 | 0,923 |
| FAISS HNSW en float32, M = 16 | 0,766 | 0,913 |

Lo que falta se paga con `ef`. `Codes::concentration` mide
`‖media‖² / media de ‖v‖²`: 0,04 con MiniLM, 0,56 con instructor-xl y
0,71–0,85 con e5. Desde 0,65:
- El `ef` por defecto es 1.024 (`CONCENTRATED_EF`): recall 0,958 a 410–530
  consultas/s con esos 600.000 vectores.
- `IndexKind::Auto` sigue con el IVF hasta un millón de vectores
  (`CONCENTRATED_GRAPH_THRESHOLD`): con los mismos datos da 0,968 a ~670
  (`nprobe` 80) y, con el `nprobe` por defecto, 0,984 a ~370. Desde ahí, grafo, porque el coste del IVF crece con el número de vectores. Ese
  millón es una extrapolación: no hay medidas de e5 por encima de 600.000.

Sin cono el recall y la velocidad no cambian de forma apreciable: a 1M, con
`ef` 128, 0,959 → 0,957 a D = 384 y 0,955 → 0,955 a D = 768.

**Lo que más rindió**, medido con el prototipo (`examples/hnsw.rs`):
- Distancias en enteros, con la consulta cuantizada a `i16`: +35 %.
- Precargar solo unos pocos vecinos por delante (`Scorer::AHEAD`: 4 con
  int8, 8 con los registros de una línea) en vez de todos de golpe: +21–32 %.
  Pedirlos todos desborda los búferes de fallos de la caché.

M = 32 da ~10 % más a igual recall con el doble de aristas. 1.024
centroides en vez de 256 no mejora el recall con MiniLM (con e5, de 0,77 a
0,80 con `ef` 128) y tarda 10× más en codificar.

**Pendiente.** Cada lectura del árbol cuesta ~3,6 µs y hay ~27 por
consulta (int8 y aciertos): abaratar `get` es lo que más subiría las
consultas/s. Un filtro más fino (4 bits sobre el residuo respecto al
centroide del nodo) bajaría las ~17 lecturas del int8.

