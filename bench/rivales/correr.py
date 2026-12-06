"""Orquesta el benchmark de kioku contra sqlite-vec y LanceDB.

Construye cada motor en cada escenario, lanza cada consulta en un proceso
propio, guarda todas las líneas en `resultados.json` y escribe las tablas en
Markdown por la salida estándar.

    uv run python correr.py <datos> <trabajo>

`<datos>` es el directorio que escribe `preparar.py`. En `<trabajo>` quedan
las bases y `resultados.json`. Necesita `cargo` para compilar
`examples/rivales.rs`.
"""

import json
import os
import subprocess
import sys
from pathlib import Path

RAIZ = Path(__file__).resolve().parents[2]
AQUI = Path(__file__).resolve().parent
KIOKU = RAIZ / "target" / "release" / "examples" / "rivales"
NPROBES = [10, 20, 40, 80, 160]
MOTORES_UNA = ["kioku", "sqlite-vec", "lancedb-pq", "lancedb-rq"]
CON_NPROBE = {"kioku", "lancedb-pq", "lancedb-rq"}
MOTORES_MUCHAS = ["kioku", "sqlite-vec", "lancedb-pq"]

Linea = dict[str, float | int | str]


def lanzar(motor: str, args: list[str]) -> Linea:
    if motor == "kioku":
        cmd = [str(KIOKU), *args]
    else:
        cmd = ["uv", "run", "--project", str(AQUI), "python", "-I", str(AQUI / "motores.py"), motor, *args]
    r = subprocess.run(cmd, capture_output=True, text=True, check=False, env={**os.environ, "RUST_LOG": "error"})
    if r.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} falló ({r.returncode}):\n{r.stderr}")
    salida = r.stdout.strip().splitlines()
    if not salida:
        raise RuntimeError(f"{' '.join(cmd)} no escribió resultado:\n{r.stderr}")
    linea: Linea = json.loads(salida[-1])
    linea["motor"] = motor
    print(f"  {motor} {' '.join(args[:2])} {args[4:] if len(args) > 4 else ''}: {linea}", file=sys.stderr)
    return linea


def mib(b: float | int | str) -> str:
    return f"{float(b) / 2**20:.1f}"


def tabla_una(builds: dict[str, Linea], consultas: list[Linea]) -> str:
    out = [
        "| motor | nprobe | recall@10 | consultas/s | p50 (µs) | RAM al abrir (MiB) | RAM tras buscar (MiB) |",
        "|---|---|---|---|---|---|---|",
    ]
    for c in consultas:
        abrir = float(c["rss_open"]) - float(c["rss_base"])
        fin = float(c["rss_end"]) - float(c["rss_base"])
        out.append(
            f"| {c['motor']} | {c.get('nprobe', '—')} | {float(c['recall']):.3f} | {float(c['qps']):.0f} | "
            f"{float(c['p50_us']):.0f} | {mib(abrir)} | {mib(fin)} |"
        )
    out += ["", "| motor | construcción (s) | disco (MiB) | bytes por vector |", "|---|---|---|---|"]
    for m, b in builds.items():
        out.append(f"| {m} | {float(b['build_s']):.1f} | {mib(b['disk_bytes'])} | {float(b['disk_bytes']) / float(b['vectors']):.0f} |")
    return "\n".join(out)


def tabla_muchas(builds: dict[str, Linea], consultas: list[Linea]) -> str:
    out = [
        "| motor | consultas/s | p50 (µs) | RAM al abrir (MiB) | RAM tras buscar (MiB) | disco (MiB) | construcción (s) |",
        "|---|---|---|---|---|---|---|",
    ]
    for c in consultas:
        b = builds[str(c["motor"])]
        abrir = float(c["rss_open"]) - float(c["rss_base"])
        fin = float(c["rss_end"]) - float(c["rss_base"])
        out.append(
            f"| {c['motor']} | {float(c['qps']):.0f} | {float(c['p50_us']):.0f} | {mib(abrir)} | {mib(fin)} | "
            f"{mib(b['disk_bytes'])} | {float(b['build_s']):.1f} |"
        )
    return "\n".join(out)


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    datos, trabajo = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    subprocess.run(["cargo", "build", "--release", "--example", "rivales"], cwd=RAIZ, check=True)

    resultados: dict[str, list[Linea]] = {"una_build": [], "una_query": [], "muchas_build": [], "muchas_query": []}
    for m in MOTORES_UNA:
        dir_m = str(trabajo / m)
        resultados["una_build"].append(lanzar(m, ["build", "una", str(datos), dir_m]))
        barrido: list[int | None] = [*NPROBES] if m in CON_NPROBE else [None]
        for np_ in barrido:
            extra = [str(np_)] if np_ is not None else []
            linea = lanzar(m, ["query", "una", str(datos), dir_m, *extra])
            if np_ is not None:
                linea["nprobe"] = np_
            resultados["una_query"].append(linea)
    for m in MOTORES_MUCHAS:
        dir_m = str(trabajo / m)
        resultados["muchas_build"].append(lanzar(m, ["build", "muchas", str(datos), dir_m]))
        resultados["muchas_query"].append(lanzar(m, ["query", "muchas", str(datos), dir_m]))

    (trabajo / "resultados.json").write_text(json.dumps(resultados, indent=1))
    builds_una = {str(b["motor"]): b for b in resultados["una_build"]}
    builds_muchas = {str(b["motor"]): b for b in resultados["muchas_build"]}
    print("## Una base: 100.000 vectores\n")
    print(tabla_una(builds_una, resultados["una_query"]))
    print("\n## Muchas bases: 1.000 × 200 vectores, Zipf s = 1, 5.000 consultas\n")
    print(tabla_muchas(builds_muchas, resultados["muchas_query"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
