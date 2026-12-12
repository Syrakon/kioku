# paskiz: tamaño en disco por vector

El objetivo es reducir lo que ocupa cada vector en disco. Lo que se mide es
el fichero real (`src/disco.rs`), con la cabecera y el modelo incluidos. Un
tamaño solo cuenta si el recall@10 sobre lo que se lee de vuelta no baja de
**0,93** frente al top-10 exacto por coseno en float32.

Los multiplicadores son los tramos de reducción frente a float32 por los que
hay que pasar:

| Tramo | Papel | B/vector a 768D | GB a 1.000M |
|---|---|---|---|
| x2 | tramo | 1.536 | 1.536 |
| x4 | tramo | 768 | 768 |
| x6 | tramo | 512 | 512 |
| x8 | tramo | 384 | 384 |
| x10 | objetivo mínimo | 307,2 | 307 |
| x16 | objetivo máximo | 192 | 192 |

Sin pérdida y en un solo fichero, el techo es ~x1,30: los bits bajos de la
mantisa son ruido. Para x10 sin perder bits, ver «Dos capas» más abajo.

Para medir:

```sh
D=../target/kioku-fixtures/rivales/datos-768-1m
cargo run --release --example tramos -- $D/una_base.fvecs $D/consultas.fvecs [n_base] [n_entreno]
```

## Estado (2026-12-12)

Datos: arxiv-titles-instructorxl a 768D, con 100k vectores de base, 1.000
consultas y entrenamiento con 20k vectores. La columna "B/vec en disco"
reparte el modelo entre 100k vectores; la de "1.000M", entre 1.000M.

| Códec | B/vec en disco | B/vec a 1.000M | Recall@10 |
|---|---|---|---|
| bf16 | 1.536,00 | 1.536 | 0,9986 |
| lloyd-8b | 775,86 | 768 | 0,9900 |
| lloyd-5b | 480,98 | 480 | 0,9640 |
| lloyd-4b | 384,49 | 384 | 0,9452 |
| lloyd-3b | 288,25 | 288 | 0,9124 |
| lloyd-2b | 192,12 | 192 | 0,8420 |
| pca-4.00b | 406,34 | 384 | 0,9646 |
| pca-3.50b | 357,09 | 336 | 0,9562 |
| pca-3.20b | 328,28 | 308 | 0,9518 |
| **pca-3.00b** | **307,77** | **288** | **0,9460** |
| pca-2.50b | 258,61 | 240 | 0,9293 |
| pca-2.00b | 209,33 | 192 | 0,9075 |
| pca-1.50b | 159,16 | 144 | 0,8725 |
| pca-1.00b | 107,91 | 96 | 0,8083 |

**El vector válido más pequeño es pca-3.00b, con 307,77 B en disco a 100k.**
- x2 a x8 están superados.
- **A x10 le faltan 0,6 B**, y son el modelo: la rotación PCA en f32 pesa
  ~2 MB, unos 20 B por vector a 100k.
- A 1.000M el modelo se diluye: pca-3.00b ocupa 288 B, que es x10,7, y el
  objetivo mínimo queda superado. Falta comprobar el recall a esa escala.

El recall cae por debajo de 0,93 entre pca-3.00b y pca-2.50b. Interpolando,
el corte está en ~2,52 bits por dimensión: unos 242 B, alrededor de x12,7.

A x16, que son 192 B, pca-2.00b da 0,9075. Faltan 0,022 de recall, o 50 B.

Está pendiente medir a 1M para ver cuánto baja el recall con más vectores.
Ahora es configurable: `PASKIZ_HILOS`, `PASKIZ_SOLO` y `PASKIZ_BPD`.

## Línea sin pérdida

Lo leído del fichero tiene que ser idéntico al original bit a bit. La medida
lo comprueba y falla si no lo es. Mismos datos que arriba: 100k vectores de
768D, entrenamiento con 20k.

| Códec | B/vec en disco | B/vec a 1.000M | Bits/dim | Ratio |
|---|---|---|---|---|
| float32 | 3.072 | 3.072 | 32,0 | x1,00 |
| lzma -9, byte a byte | | | 29,2 | x1,10 |
| lzma -9, por planos de byte | | | 26,9 | x1,19 |
| S1: sp-pred, residuo entero frente a la predicción | 2.506,01 | 2.493 | 26,0 | x1,23 |
| S2: sp-ctx, sin predicción | 2.486,91 | 2.486 | 25,9 | x1,24 |
| **S2: sp-pred** | **2.372,68** | **2.366** | **24,6** | **x1,30** |

Qué cambió de S1 a S2:
- **El signo se codifica aparte, con modelo.** La mantisa pasa a ser uno de
  los 2^23 valores del binade, con un residuo plegado frente a la mantisa
  predicha. Así ya no se paga el bit implícito ni la parte del residuo que
  cae fuera del binade.
- **Los contextos usan `|p|/σ`.** El exponente se codifica relativo al de σ,
  con escape. La longitud y los bits altos usan la octava y el cuarto de
  octava del error frente al ULP.
- **El cierre del codificador de rango es mínimo**, y el primer byte, que
  siempre vale 0, no se escribe. El sobrecoste fijo baja a ~2 B por vector,
  contando la longitud en LEB128.
- **Los pesos de la regresión van en bf16** (el modelo pesa la mitad), y el
  entrenamiento descarta los vectores con valores no finitos.

Desglose de sp-pred, medido sobre 20k vectores que no se usaron para
entrenar:

| Parte | Bits/dim |
|---|---|
| Exponente | 1,668 |
| Signo | 0,279 |
| Longitud | 2,360 |
| Bits altos | 2,973 |
| Directos | 17,345 |
| **Total** | **24,625** |

**El suelo de los datos está en ~24,5 bits/dim, alrededor de x1,306.**
- Es lo que costaría codificar exactamente con el modelo lineal y gaussiano.
  La curtosis de las innovaciones es 3,24, así que son casi gaussianas.
- Una mezcla de 128 grupos (k-means con covarianza común) solo lo baja a
  24,51. No hay estructura no lineal que aprovechar.
- sp-pred está a 0,12 bits/dim de ese suelo.

Lo que se probó y no dio nada:
- Una escala adaptativa dentro del vector. Los vectores están normalizados y
  el error tiene escala homogénea.
- 4 o 5 bits altos con modelo en lugar de 3. Por debajo del bit más alto, la
  mantisa del residuo es uniforme.
- Entrenar con 100k vectores en lugar de 20k (24,667 frente a 24,678 en S1).

## Dos capas: x10 sin perder la precisión (2026-12-12)

La línea sin pérdida de un solo fichero no pasa de x1,30. Para llegar a x10
sin perder bits, `src/capas.rs` separa lo que se busca de lo que solo hace
falta para recuperar el original:

- **Fichero principal:** la huella del codificador y, por cada vector, el
  código PCA y 16 B del SHA-256 de sus float32.
- **Regeneración:** el texto, que kioku ya guarda, pasado por el mismo
  codificador da el vector idéntico, y el hash lo confirma. No ocupa disco.
- **Fichero de restos:** solo los vectores que no se regeneran exactos,
  codificados sin pérdida sobre el error de la capa principal.

Fichero principal, recall@10 contra float32 exacto:

| Base | Bits/dim | B/vector con hash y modelo | Ratio | Recall@10 |
|---|---|---|---|---|
| 100k | 2,85 | 299,94 | x10,24 | 0,9415 |
| 100k | 2,75 | 289,80 | x10,60 | 0,9387 |
| 1M | 3,00 | 305,01 | x10,07 | 0,9522 |
| **1M** | **2,75** | **280,98** | **x10,93** | **0,9441** |

A 10M, con Cohere `wikipedia-2023-11-embed-multilingual-v3` (en, 1024D): base
de los 100 primeros parquet, 1.000 consultas de `en/0400.parquet` y
entrenamiento con 20k (`examples/escala.rs`, que lee la base por bloques). Es
otro dataset y otra dimensión que la fila de 1M, así que la diferencia de
recall no es solo por el tamaño.

| Base | Bits/dim | B/vector con hash y modelo | Ratio | Recall@10 |
|---|---|---|---|---|
| 10M | 3,00 | 400,20 | x10,23 | 0,9423 |
| 10M | 2,75 | 368,18 | x11,12 | 0,9373 |

Los restos de todos los vectores ocupan ~2.170 B por vector: con ellos el
total vuelve a x1,25. Solo compensa guardarlos para los que no se regeneran.

Regeneración con un codificador real, `jina-embeddings-v2-base-code` (768D) en
ollama 0.32.13, sobre 1.000 fragmentos de ~1 KB (`examples/regenera.rs`):

| Recalculado con | Idénticos | Restos B/vector | Total |
|---|---|---|---|
| GPU (RTX 3060, controlador 620.73.04), recargando el modelo y en otro orden | 100 % | 0 | **x10,97** |
| CPU | 0 % | 2.053,57 | x1,32 |

Con 200 fragmentos, la CPU con 2, 4 o 7 hilos y lotes de 1 u 8 también dio el
100 % contra sí misma. **CPU y GPU no coinciden en ningún vector**, así que la
huella (pesos, dispositivo, controlador y programa) es parte del formato. Un
cambio de cualquiera se trata como un cambio de codificador: o se guardan los
restos antes de migrar, o se recalcula todo y los vectores nuevos pasan a ser
los originales.

Con 10 bases de 100M, recalcular una base a ~23 ms por fragmento tarda unos
27 días en la RTX 3060. Falta medir el recall por encima de 10M y repetir la
prueba con el codificador de griu, que es un LLM nuevo.

## Líneas

| # | Línea | Estado | Bytes que mueve |
|---|---|---|---|
| L0 | bf16 | hecha | x2 |
| L1 | Escalar por dimensión con niveles de Lloyd-Max | hecha | 384,49 B a 0,9452 |
| L2 | Rotación PCA y reparto voraz de bits por varianza, con Lloyd-Max por componente (bits fraccionarios, sin bajar D) | hecha | x10 a 1.000M; 288 B con 0,946 |
| L3 | Rotación aleatoria con RaBitQ extendido | pendiente | |
| L4 | PQ/OPQ, libros de códigos por subespacio | pendiente | |
| L5 | Residuo respecto al centroide de la lista IVF | pendiente | |
| L6 | Codificación entrópica sin pérdida sobre los códigos (rANS); necesita índice de posiciones, que también cuenta | pendiente | |
| L7 | Pérdida anisótropa, como ScaNN | pendiente | |
| S1 | Sin pérdida: predicción lineal, exponente con contexto y residuo entero en ULP con codificador de rango propio | hecha | x1,23 bit a bit |
| S2 | Sin pérdida: signo con modelo, mantisa plegada dentro del binade, contextos por `|p|/σ`, cierre mínimo, pesos en bf16 | hecha | x1,30 bit a bit; a 0,12 bits/dim del suelo |
| L8 | Modelo más pequeño: rotación y niveles en f16 (las filas de componentes con 0 bits ya no se guardan) | pendiente | ~10 B por vector a 100k; cierra x10 en bases pequeñas |
