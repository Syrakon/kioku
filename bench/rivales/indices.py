"""FAISS, USearch y Qdrant frente a kioku, a igual recall y con un hilo.

    uv run python -I indices.py build|query <motor> <datos> <trabajo>

`<datos>` es un directorio como los de `preparar.py`: `una_base.fvecs`,
`consultas.fvecs` y `verdad.ivecs`. `build` usa todos los núcleos y deja el
índice en `<trabajo>`; `query` lo carga en un proceso nuevo, barre el parámetro
que cambia recall por velocidad y escribe una línea JSON por valor.

Motores:

- `faiss-hnsw`: HNSW con M = 16 sobre float32.
- `faiss-hnsw-sq8`: el mismo grafo sobre int8 (SQ8).
- `faiss-ivf-pqfs`: IVF con PQ de 4 bits FastScan, D/2 subvectores, y
  re-rank con SQ8.
- `faiss-ivf-rabitq`: IVF con RaBitQ de 1 bit FastScan y re-rank con SQ8: el
  diseño más cercano al IVF de kioku.
- `usearch-f32` y `usearch-i8`: HNSW con M = 16.
- `qdrant`: servidor local con HNSW (M = 16) y vectores int8 en RAM con
  re-rank en float32. Necesita `QDRANT_BIN`, la ruta del binario.

**Cómo se mide.** A FAISS y USearch se les pasan las 1.000 consultas en una
sola llamada, con un hilo: así no pagan Python por consulta, y lo que ganen por
trabajar en lote queda a su favor. `qps` es la mejor de cinco pasadas. Qdrant
es un servidor: sus consultas van de una en una por gRPC, y ese viaje es parte
de lo que cuesta usarlo. `QDRANT_CPU` fija el servidor a un núcleo, distinto del
del cliente.
"""

import os
import subprocess
import sys
import time
from collections.abc import Callable
from pathlib import Path

import faiss
import numpy as np
from motores import F32, I32, bytes_en, fvecs, ivecs, rss, salida
from qdrant_client import QdrantClient, models
from usearch.index import Index

K = 10
M = 16
EF_BUILD = 256
PASADAS = 5
NPROBES = [5, 10, 20, 30, 40, 53, 71, 90, 120, 160, 220, 316]
EFS = [10, 16, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512]
REFINES = [4, 10, 30]

Buscar = Callable[[F32], I32]


def unitarios(x: F32) -> F32:
    """Norma 1: con ella, el producto escalar es el coseno."""
    return x / np.linalg.norm(x, axis=1, keepdims=True)


def faiss_crear(motor: str, dim: int, n: int) -> faiss.Index:
    ip = faiss.METRIC_INNER_PRODUCT
    nlist = round(n**0.5)
    match motor:
        case "faiss-hnsw":
            indice = faiss.index_factory(dim, f"HNSW{M}", ip)
        case "faiss-hnsw-sq8":
            indice = faiss.index_factory(dim, f"HNSW{M}_SQ8", ip)
        case "faiss-ivf-pqfs":
            return faiss.index_factory(dim, f"IVF{nlist},PQ{dim // 2}x4fs,Refine(SQ8)", ip)
        case "faiss-ivf-rabitq":
            return faiss.index_factory(dim, f"IVF{nlist},RaBitQfs,Refine(SQ8)", ip)
        case _:
            raise ValueError(motor)
    indice.hnsw.efConstruction = EF_BUILD
    return indice


def build(motor: str, datos: Path, trabajo: Path) -> None:
    filas = unitarios(fvecs(datos / "una_base.fvecs"))
    n, dim = filas.shape
    ruta = trabajo / motor
    t = time.perf_counter()
    if motor.startswith("faiss"):
        indice = faiss_crear(motor, dim, n)
        indice.train(filas)
        indice.add(filas)
        faiss.write_index(indice, str(ruta))
    elif motor.startswith("usearch"):
        u = Index(ndim=dim, metric="ip", dtype=motor.removeprefix("usearch-"), connectivity=M, expansion_add=EF_BUILD)
        u.add(np.arange(n), filas)
        u.save(str(ruta))
    else:
        with Servidor(ruta) as s:
            s.llenar(filas)
    salida({"build_s": round(time.perf_counter() - t, 1), "disk_bytes": bytes_en(ruta), "vectors": n})


class Servidor:
    """Un Qdrant propio sobre `ruta`, que se para al salir."""

    def __init__(self, ruta: Path, nucleo: str | None = None) -> None:
        fijado = [] if nucleo is None else ["taskset", "-c", nucleo]
        ruta.mkdir(parents=True, exist_ok=True)
        entorno = {
            **os.environ,
            "QDRANT__STORAGE__STORAGE_PATH": str(ruta / "storage"),
            "QDRANT__STORAGE__SNAPSHOTS_PATH": str(ruta / "snapshots"),
            "QDRANT__SERVICE__HOST": "127.0.0.1",
            "QDRANT__SERVICE__HTTP_PORT": "16333",
            "QDRANT__SERVICE__GRPC_PORT": "16334",
            "QDRANT__TELEMETRY_DISABLED": "true",
        }
        with (ruta / "servidor.log").open("wb") as registro:
            self.proceso = subprocess.Popen([*fijado, os.environ["QDRANT_BIN"]], env=entorno, cwd=ruta, stdout=registro, stderr=registro)
        self.cliente = QdrantClient(host="127.0.0.1", port=16333, grpc_port=16334, prefer_grpc=True, timeout=600, check_compatibility=False)

    def __enter__(self) -> "Servidor":
        limite = time.monotonic() + 120
        while True:
            try:
                self.cliente.get_collections()
                return self
            except Exception as e:
                if time.monotonic() > limite or self.proceso.poll() is not None:
                    self.proceso.kill()
                    raise RuntimeError("Qdrant no arranca; ver servidor.log") from e
                time.sleep(0.2)

    def __exit__(self, *_: object) -> None:
        self.cliente.close()
        self.proceso.terminate()
        self.proceso.wait()

    def llenar(self, filas: F32) -> None:
        self.cliente.delete_collection("v")
        self.cliente.create_collection(
            "v",
            vectors_config=models.VectorParams(size=filas.shape[1], distance=models.Distance.COSINE, on_disk=True),
            hnsw_config=models.HnswConfigDiff(m=M, ef_construct=EF_BUILD),
            quantization_config=models.ScalarQuantization(scalar=models.ScalarQuantizationConfig(type=models.ScalarType.INT8, always_ram=True)),
            # Un segmento: con un hilo, varios solo suman trabajo.
            optimizers_config=models.OptimizersConfigDiff(default_segment_number=1, max_segment_size=10_000_000),
        )
        self.cliente.upload_collection("v", vectors=filas, ids=range(len(filas)), batch_size=512, parallel=1)
        # Verde y con todo indexado, dos veces seguidas: entre la carga y el
        # optimizador hay un hueco en el que ya dice que está verde.
        seguidas = 0
        while seguidas < 2:
            time.sleep(2)
            c = self.cliente.get_collection("v")
            listo = c.status == models.CollectionStatus.GREEN and (c.indexed_vectors_count or 0) >= len(filas)
            seguidas = seguidas + 1 if listo else 0

    def rss(self) -> int:
        for linea in Path(f"/proc/{self.proceso.pid}/status").read_text().splitlines():
            if linea.startswith("VmRSS:"):
                return int(linea.split()[1]) * 1024
        return 0


def medir(nombre: dict[str, int], buscar: Buscar, consultas: F32, verdad: I32, memoria: Callable[[], int], base: int, pasadas: int = PASADAS) -> None:
    ids = buscar(consultas)
    aciertos = sum(len(set(a.tolist()) & set(v.tolist())) for a, v in zip(ids, verdad[:, :K], strict=True))
    mejor = float("inf")
    for _ in range(pasadas):
        t = time.perf_counter()
        buscar(consultas)
        mejor = min(mejor, time.perf_counter() - t)
    salida({**nombre, "recall": round(aciertos / verdad[:, :K].size, 4), "qps": round(len(consultas) / mejor, 1), "rss": memoria() - base})
    sys.stdout.flush()


def query(motor: str, datos: Path, trabajo: Path) -> None:
    consultas = unitarios(fvecs(datos / "consultas.fvecs"))
    verdad = ivecs(datos / "verdad.ivecs")
    ruta = trabajo / motor
    if motor.startswith("faiss"):
        faiss.omp_set_num_threads(1)
        base = rss()
        indice = faiss.read_index(str(ruta))
        if motor.startswith("faiss-hnsw"):
            for ef in EFS:
                indice.hnsw.efSearch = ef
                medir({"ef": ef}, lambda q: indice.search(q, K)[1], consultas, verdad, rss, base)
            return
        ivf = faiss.extract_index_ivf(indice.base_index)
        for nprobe in [p for p in NPROBES if p <= ivf.nlist]:
            ivf.nprobe = nprobe
            for refine in REFINES:
                indice.k_factor = refine
                medir({"nprobe": nprobe, "refine": refine}, lambda q: indice.search(q, K)[1], consultas, verdad, rss, base)
    elif motor.startswith("usearch"):
        base = rss()
        u = Index.restore(str(ruta))
        if u is None:
            raise RuntimeError(f"USearch no abre {ruta}")
        for ef in EFS:
            u.expansion_search = ef
            medir({"ef": ef}, lambda q: u.search(q, K, threads=1).keys, consultas, verdad, rss, base)
    else:
        # El servidor, en su propio núcleo; este proceso va en otro.
        with Servidor(ruta, os.environ.get("QDRANT_CPU")) as s:
            listas = consultas.tolist()
            for ef in EFS:
                params = models.SearchParams(hnsw_ef=ef, quantization=models.QuantizationSearchParams(rescore=True, oversampling=2.0))

                def buscar(_: F32, p: models.SearchParams = params) -> I32:
                    return np.array([[r.id for r in s.cliente.query_points("v", query=q, limit=K, search_params=p, with_payload=False).points] for q in listas])

                medir({"ef": ef}, buscar, consultas, verdad, s.rss, 0, pasadas=2)


def main() -> int:
    if len(sys.argv) != 5 or sys.argv[1] not in ("build", "query"):
        print(__doc__, file=sys.stderr)
        return 2
    fase, motor, datos, trabajo = sys.argv[1], sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]).resolve()
    trabajo.mkdir(parents=True, exist_ok=True)
    (build if fase == "build" else query)(motor, datos, trabajo)
    return 0


if __name__ == "__main__":
    sys.exit(main())
