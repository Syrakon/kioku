"""Prepara los datos comunes del benchmark de kioku contra sqlite-vec y LanceDB.

Lee el primer shard de `tazarov/dbpedia-entities-all-MiniLM-L6-v2-1M`
(embeddings reales de all-MiniLM-L6-v2, D = 384, ya normalizados) y escribe en
el directorio de datos, en formato fvecs/ivecs (cada fila: dimensión en i32
seguida de la fila):

- `una_base.fvecs`: los 100.000 primeros vectores, la base del escenario «una».
- `consultas.fvecs`: 1.000 vectores del final del shard, fuera de toda base.
- `verdad.ivecs`: top-10 exacto por coseno de cada consulta en `una_base`.
- `muchas_base.fvecs`: 200.000 vectores, repartidos en 1.000 bases de 200 en
  orden (la base `i` son las filas `200·i .. 200·(i+1)`).
- `muchas_orden.ivecs`: secuencia de 5.000 pares (base, consulta) con acceso
  de Zipf s = 1 a las bases; la misma para los tres motores.

    uv run python preparar.py <shard.parquet> <directorio de datos>
"""

import sys
from pathlib import Path

import numpy as np
import numpy.typing as npt
import pyarrow.parquet as pq

UNA_N = 100_000
MUCHAS_BASES = 1_000
MUCHAS_N = 200
CONSULTAS = 1_000
K = 10
MUCHAS_CONSULTAS = 5_000
ZIPF_S = 1.0
SEMILLA = 0x21FF


def escribir_fvecs(ruta: Path, m: npt.NDArray[np.float32]) -> None:
    filas = np.empty((m.shape[0], m.shape[1] + 1), dtype=np.float32)
    filas[:, 0] = np.array([m.shape[1]], dtype=np.int32).view(np.float32)[0]
    filas[:, 1:] = m
    filas.tofile(ruta)


def escribir_ivecs(ruta: Path, m: npt.NDArray[np.int32]) -> None:
    filas = np.empty((m.shape[0], m.shape[1] + 1), dtype=np.int32)
    filas[:, 0] = m.shape[1]
    filas[:, 1:] = m
    filas.tofile(ruta)


def cargar(shard: Path) -> npt.NDArray[np.float32]:
    tabla = pq.read_table(shard, columns=["embedding"])
    col = tabla.column("embedding").combine_chunks()
    dim = len(col[0].as_py())
    v = np.asarray(col.values.to_numpy(zero_copy_only=False), dtype=np.float32).reshape(-1, dim)
    # Ya vienen normalizados; se normaliza otra vez para que el coseno exacto
    # sea el producto escalar sin error de redondeo del origen.
    return (v / np.linalg.norm(v, axis=1, keepdims=True)).astype(np.float32)


def verdad(base: npt.NDArray[np.float32], consultas: npt.NDArray[np.float32]) -> npt.NDArray[np.int32]:
    out = np.empty((consultas.shape[0], K), dtype=np.int32)
    for i in range(0, consultas.shape[0], 100):
        s = consultas[i : i + 100] @ base.T
        top = np.argpartition(-s, K, axis=1)[:, :K]
        orden = np.take_along_axis(s, top, axis=1).argsort(axis=1)[:, ::-1]
        out[i : i + 100] = np.take_along_axis(top, orden, axis=1)
    return out


def orden_zipf() -> npt.NDArray[np.int32]:
    g = np.random.default_rng(SEMILLA)
    pesos = 1.0 / np.arange(1, MUCHAS_BASES + 1, dtype=np.float64) ** ZIPF_S
    rangos = g.choice(MUCHAS_BASES, size=MUCHAS_CONSULTAS, p=pesos / pesos.sum())
    # Los rangos se reparten al azar entre las bases, para que las más
    # consultadas no sean las primeras del directorio.
    perm = g.permutation(MUCHAS_BASES)
    bases = perm[rangos]
    consultas = np.arange(MUCHAS_CONSULTAS) % CONSULTAS
    return np.stack([bases, consultas], axis=1).astype(np.int32)


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    shard, datos = Path(sys.argv[1]), Path(sys.argv[2])
    datos.mkdir(parents=True, exist_ok=True)
    v = cargar(shard)
    necesarios = max(UNA_N, MUCHAS_BASES * MUCHAS_N) + CONSULTAS
    if v.shape[0] < necesarios:
        print(f"el shard tiene {v.shape[0]} vectores y hacen falta {necesarios}", file=sys.stderr)
        return 1
    consultas = v[-CONSULTAS:]
    una = v[:UNA_N]
    escribir_fvecs(datos / "una_base.fvecs", una)
    escribir_fvecs(datos / "consultas.fvecs", consultas)
    escribir_ivecs(datos / "verdad.ivecs", verdad(una, consultas))
    escribir_fvecs(datos / "muchas_base.fvecs", v[: MUCHAS_BASES * MUCHAS_N])
    escribir_ivecs(datos / "muchas_orden.ivecs", orden_zipf())
    print(f"D = {v.shape[1]}, {v.shape[0]} vectores en el shard; datos en {datos}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
