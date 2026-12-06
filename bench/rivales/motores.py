"""Lado sqlite-vec y LanceDB del benchmark; el de kioku es `examples/rivales.rs`.

Misma interfaz y misma salida que el ejemplo de Rust: una línea JSON por fase,
cada fase en su propio proceso.

    uv run python motores.py <motor> build|query una|muchas <datos> <trabajo> [nprobe]

Motores:

- `sqlite-vec`: tabla `vec0` con `float[384]` y coseno. Búsqueda exacta por
  fuerza bruta, que es lo que ofrece sqlite-vec 0.1.
- `lancedb-pq`: LanceDB con índice IVF_PQ (el de por defecto), 48
  subvectores y `refine_factor` 10, que re-rankea con los vectores completos.
- `lancedb-rq`: LanceDB con índice IVF_RQ, RaBitQ de 1 bit: el diseño más
  cercano al de kioku.

En el escenario `muchas` las tablas tienen 200 filas, por debajo de lo que
LanceDB necesita para entrenar un índice, así que `lancedb-pq` y `lancedb-rq`
buscan igual: fuerza bruta sobre cada tabla.
"""

import json
import sqlite3
import sys
import time
from datetime import timedelta
from pathlib import Path

import lancedb
import numpy as np
import numpy.typing as npt
import pyarrow as pa
import sqlite_vec
from lancedb.query import LanceVectorQueryBuilder

K = 10
PASSES = 3
MUCHAS_BASES = 1_000
MUCHAS_N = 200
NLIST = 316  # round(√100.000), el mismo número de listas que entrena kioku.
NPROBE_POR_DEFECTO = 20
REFINE = 10

F32 = npt.NDArray[np.float32]
I32 = npt.NDArray[np.int32]


def filas_vecs(ruta: Path) -> I32:
    """Filas de un fichero fvecs o ivecs, sin la columna de la dimensión."""
    crudo = np.fromfile(ruta, dtype=np.int32)
    dim = int(crudo[0])
    return crudo.reshape(-1, dim + 1)[:, 1:].copy()


def fvecs(ruta: Path) -> F32:
    return filas_vecs(ruta).view(np.float32).astype(np.float32, copy=False)


def ivecs(ruta: Path) -> I32:
    return filas_vecs(ruta)


def rss() -> int:
    for linea in Path("/proc/self/status").read_text().splitlines():
        if linea.startswith("VmRSS:"):
            return int(linea.split()[1]) * 1024
    return 0


def bytes_en(ruta: Path) -> int:
    if ruta.is_file():
        return ruta.stat().st_size
    return sum(p.stat().st_size for p in ruta.rglob("*") if p.is_file())


def p50(lat: list[float]) -> float:
    lat.sort()
    return lat[len(lat) // 2] * 1e6


def salida(d: dict[str, float | int]) -> None:
    print(json.dumps(d))


# --- sqlite-vec ---------------------------------------------------------------


def sqlite_abrir(ruta: Path) -> sqlite3.Connection:
    con = sqlite3.connect(ruta)
    con.enable_load_extension(True)
    sqlite_vec.load(con)
    con.enable_load_extension(False)
    return con


def sqlite_llenar(ruta: Path, filas: F32) -> None:
    ruta.unlink(missing_ok=True)
    con = sqlite_abrir(ruta)
    con.execute(f"create virtual table v using vec0(embedding float[{filas.shape[1]}] distance_metric=cosine)")
    with con:
        con.executemany("insert into v(rowid, embedding) values (?, ?)", ((i, f.tobytes()) for i, f in enumerate(filas)))
    con.close()


def sqlite_buscar(con: sqlite3.Connection, q: F32) -> list[int]:
    filas = con.execute("select rowid from v where embedding match ? and k = ?", (q.tobytes(), K)).fetchall()
    return [int(r[0]) for r in filas]


# --- LanceDB ------------------------------------------------------------------


def lance_tabla(filas: F32) -> pa.Table:
    vectores = pa.FixedSizeListArray.from_arrays(pa.array(filas.reshape(-1)), filas.shape[1])
    return pa.table({"id": pa.array(np.arange(filas.shape[0], dtype=np.int32)), "vector": vectores})


def lance_buscar(tabla: lancedb.table.Table, q: F32, nprobe: int | None, refine: bool) -> list[int]:
    b = tabla.search(q)
    if not isinstance(b, LanceVectorQueryBuilder):
        raise TypeError(f"LanceDB devolvió {type(b).__name__} para una búsqueda vectorial")
    b = b.distance_type("cosine").limit(K).select(["id", "_distance"])
    if nprobe is not None:
        b = b.nprobes(nprobe)
    if refine:
        b = b.refine_factor(REFINE)
    return [int(i) for i in b.to_arrow().column("id").to_pylist()]


# --- Escenario «una»: 100.000 vectores en una base ---------------------------------


def build_una(motor: str, datos: Path, trabajo: Path) -> None:
    filas = fvecs(datos / "una_base.fvecs")
    t = time.perf_counter()
    if motor == "sqlite-vec":
        ruta = trabajo / "una.sqlite"
        sqlite_llenar(ruta, filas)
    else:
        ruta = trabajo / "una.lance"
        db = lancedb.connect(ruta)
        tabla = db.create_table("v", lance_tabla(filas), mode="overwrite")
        if motor == "lancedb-pq":
            tabla.create_index(metric="cosine", num_partitions=NLIST, num_sub_vectors=filas.shape[1] // 8, index_type="IVF_PQ")
        else:
            tabla.create_index(metric="cosine", num_partitions=NLIST, index_type="IVF_RQ")
        # Sin versiones viejas en disco: solo cuenta lo que se consulta.
        tabla.optimize(cleanup_older_than=timedelta(0))
    salida({"build_s": round(time.perf_counter() - t, 3), "disk_bytes": bytes_en(ruta), "vectors": filas.shape[0]})


def query_una(motor: str, datos: Path, trabajo: Path, nprobe: int | None) -> None:
    consultas = fvecs(datos / "consultas.fvecs")
    verdad = ivecs(datos / "verdad.ivecs")
    rss0 = rss()
    if motor == "sqlite-vec":
        con = sqlite_abrir(trabajo / "una.sqlite")

        def buscar(q: F32) -> list[int]:
            return sqlite_buscar(con, q)
    else:
        tabla = lancedb.connect(trabajo / "una.lance").open_table("v")
        np_ = nprobe if nprobe is not None else NPROBE_POR_DEFECTO
        refine = motor == "lancedb-pq"

        def buscar(q: F32) -> list[int]:
            return lance_buscar(tabla, q, np_, refine)

    rss_open = rss()
    aciertos = sum(len(set(buscar(q)) & set(t.tolist())) for q, t in zip(consultas, verdad, strict=True))
    lat: list[float] = []
    t0 = time.perf_counter()
    for _ in range(PASSES):
        for q in consultas:
            s = time.perf_counter()
            buscar(q)
            lat.append(time.perf_counter() - s)
    qps = len(lat) / (time.perf_counter() - t0)
    salida(
        {
            "recall": round(aciertos / (len(consultas) * K), 4),
            "qps": round(qps, 1),
            "p50_us": round(p50(lat), 1),
            "rss_base": rss0,
            "rss_open": rss_open,
            "rss_end": rss(),
        }
    )


# --- Escenario «muchas»: 1.000 bases de 200 vectores ------------------------------


def build_muchas(motor: str, datos: Path, trabajo: Path) -> None:
    filas = fvecs(datos / "muchas_base.fvecs")
    t = time.perf_counter()
    if motor == "sqlite-vec":
        ruta = trabajo / "muchas"
        ruta.mkdir(parents=True, exist_ok=True)
        for i in range(MUCHAS_BASES):
            sqlite_llenar(ruta / f"{i}.sqlite", filas[i * MUCHAS_N : (i + 1) * MUCHAS_N])
    else:
        ruta = trabajo / "muchas.lance"
        db = lancedb.connect(ruta)
        for i in range(MUCHAS_BASES):
            db.create_table(f"b{i}", lance_tabla(filas[i * MUCHAS_N : (i + 1) * MUCHAS_N]), mode="overwrite")
    salida({"build_s": round(time.perf_counter() - t, 3), "disk_bytes": bytes_en(ruta), "vectors": filas.shape[0]})


def query_muchas(motor: str, datos: Path, trabajo: Path) -> None:
    consultas = fvecs(datos / "consultas.fvecs")
    orden = ivecs(datos / "muchas_orden.ivecs")
    rss0 = rss()
    if motor == "sqlite-vec":
        cons = [sqlite_abrir(trabajo / "muchas" / f"{i}.sqlite") for i in range(MUCHAS_BASES)]

        def buscar(b: int, q: F32) -> list[int]:
            return sqlite_buscar(cons[b], q)
    else:
        db = lancedb.connect(trabajo / "muchas.lance")
        tablas = [db.open_table(f"b{i}") for i in range(MUCHAS_BASES)]

        def buscar(b: int, q: F32) -> list[int]:
            return lance_buscar(tablas[b], q, None, False)

    rss_open = rss()
    lat: list[float] = []
    t0 = time.perf_counter()
    for b, qi in orden:
        s = time.perf_counter()
        buscar(int(b), consultas[int(qi)])
        lat.append(time.perf_counter() - s)
    qps = len(lat) / (time.perf_counter() - t0)
    salida({"qps": round(qps, 1), "p50_us": round(p50(lat), 1), "rss_base": rss0, "rss_open": rss_open, "rss_end": rss()})


def main() -> int:
    args = sys.argv[1:]
    if len(args) < 5 or args[0] not in ("sqlite-vec", "lancedb-pq", "lancedb-rq"):
        print(__doc__, file=sys.stderr)
        return 2
    motor, fase, escenario = args[0], args[1], args[2]
    datos, trabajo = Path(args[3]), Path(args[4])
    trabajo.mkdir(parents=True, exist_ok=True)
    nprobe = int(args[5]) if len(args) > 5 else None
    match (fase, escenario):
        case ("build", "una"):
            build_una(motor, datos, trabajo)
        case ("query", "una"):
            query_una(motor, datos, trabajo, nprobe)
        case ("build", "muchas"):
            build_muchas(motor, datos, trabajo)
        case ("query", "muchas"):
            query_muchas(motor, datos, trabajo)
        case _:
            print(f"fase o escenario desconocidos: {fase} {escenario}", file=sys.stderr)
            return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
