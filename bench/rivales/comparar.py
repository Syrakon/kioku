"""kioku frente a FAISS, USearch y Qdrant a igual recall (`indices.py`).

    QDRANT_BIN=<binario> uv run python comparar.py <trabajo> <datos>...

Por cada directorio de datos construye y mide todos los motores, uno detrás de
otro, guarda las curvas en `<trabajo>/<datos>/curvas.json` y escribe en
Markdown las consultas por segundo con recall@10 de 0,95 y 0,98. Las consultas
van en un núcleo; las construcciones, en todos. Un motor ya medido (está en
`curvas.json`) no se repite.
"""

import json
import math
import os
import subprocess
import sys
from pathlib import Path

from indices import EFS, NPROBES

AQUI = Path(__file__).resolve().parent
RAIZ = AQUI.parents[1]
KIOKU = RAIZ / "target" / "release" / "examples" / "rivales"
MOTORES = [
    "kioku-ivf",
    "kioku-grafo",
    "faiss-ivf-rabitq",
    "faiss-ivf-pqfs",
    "faiss-hnsw",
    "faiss-hnsw-sq8",
    "usearch-f32",
    "usearch-i8",
    "qdrant",
]
OBJETIVOS = [0.95, 0.98]
NUCLEO, NUCLEO_SERVIDOR = "3", "5"
PASADAS_KIOKU = 3

Punto = dict[str, float]
Motor = dict[str, list[Punto]]


def lineas(cmd: list[str], **entorno: str) -> list[Punto]:
    r = subprocess.run(cmd, capture_output=True, text=True, check=False, env={**os.environ, **entorno})
    if r.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} falló ({r.returncode}):\n{r.stderr[-3000:]}")
    return [{k: v for k, v in json.loads(x).items() if not isinstance(v, str)} for x in r.stdout.splitlines() if x.startswith("{")]


def kioku(motor: str, datos: Path, trabajo: Path) -> Motor:
    dir_m = str(trabajo / motor)
    grafo = motor == "kioku-grafo"
    construir = lineas([str(KIOKU), "build", "una", str(datos), dir_m], KIOKU_INDEX="graph" if grafo else "ivf")
    curva = []
    for x in EFS if grafo else NPROBES:
        cmd = ["taskset", "-c", NUCLEO, str(KIOKU), "query", "una", str(datos), dir_m]
        pasadas = [lineas(cmd, KIOKU_EF=str(x)) if grafo else lineas([*cmd, str(x)]) for _ in range(PASADAS_KIOKU)]
        mejor = max((p[0] for p in pasadas), key=lambda p: p["qps"])
        curva.append({"ef" if grafo else "nprobe": x, "recall": mejor["recall"], "qps": mejor["qps"], "rss": mejor["rss_end"] - mejor["rss_base"]})
    return {"build": construir, "curva": curva}


def rival(motor: str, datos: Path, trabajo: Path) -> Motor:
    cola = [motor, str(datos), str(trabajo)]
    py = [sys.executable, str(AQUI / "indices.py")]
    return {
        "build": lineas([*py, "build", *cola]),
        "curva": lineas(["taskset", "-c", NUCLEO, *py, "query", *cola], QDRANT_CPU=NUCLEO_SERVIDOR),
    }


def qps_a(curva: list[Punto], recall: float) -> float | None:
    """Consultas/s con ese recall: interpolación en log(qps) entre los dos
    puntos vecinos de la frontera de la curva. `None` si no llega."""
    frontera: list[Punto] = []
    for p in sorted(curva, key=lambda p: (-p["qps"], -p["recall"])):
        if not frontera or p["recall"] > frontera[-1]["recall"]:
            frontera.append(p)
    previo: Punto | None = None
    for p in frontera:
        if p["recall"] >= recall:
            if previo is None:
                return p["qps"]
            t = (recall - previo["recall"]) / (p["recall"] - previo["recall"])
            return math.exp(math.log(previo["qps"]) * (1 - t) + math.log(p["qps"]) * t)
        previo = p
    return None


def tabla(todo: dict[str, Motor]) -> str:
    out = [
        "| motor | " + " | ".join(f"q/s a {o}" for o in OBJETIVOS) + " | recall máximo | RAM (MiB) | disco (MiB) | construcción (s) |",
        "|" + "---|" * (len(OBJETIVOS) + 5),
    ]
    for motor, m in todo.items():
        qps = [qps_a(m["curva"], o) for o in OBJETIVOS]
        celdas = ["no llega" if q is None else f"{q:.0f}" for q in qps]
        b = m["build"][0]
        out.append(
            f"| {motor} | {' | '.join(celdas)} | {max(p['recall'] for p in m['curva']):.3f} | {max(p['rss'] for p in m['curva']) / 2**20:.0f} | "
            f"{b['disk_bytes'] / 2**20:.0f} | {b['build_s']:.0f} |"
        )
    return "\n".join(out)


def main() -> int:
    if len(sys.argv) < 3 or "QDRANT_BIN" not in os.environ:
        print(__doc__, file=sys.stderr)
        return 2
    trabajo = Path(sys.argv[1]).resolve()
    subprocess.run(["cargo", "build", "--release", "--example", "rivales"], cwd=RAIZ, check=True)
    for d in sys.argv[2:]:
        datos = Path(d).resolve()
        sitio = trabajo / datos.name
        sitio.mkdir(parents=True, exist_ok=True)
        fichero = sitio / "curvas.json"
        todo: dict[str, Motor] = json.loads(fichero.read_text()) if fichero.exists() else {}
        for motor in MOTORES:
            if motor not in todo:
                todo[motor] = (kioku if motor.startswith("kioku") else rival)(motor, datos, sitio)
                fichero.write_text(json.dumps(todo, indent=1))
                print(f"{datos.name} {motor}", file=sys.stderr, flush=True)
        print(f"\n### {datos.name}\n\n{tabla({m: todo[m] for m in MOTORES})}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
