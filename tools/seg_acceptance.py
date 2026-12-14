# /// script
# requires-python = ">=3.11"
# dependencies = ["pyyaml==6.0.2"]
# ///
"""Aceptación del segmentador por HTTP (plan 5, SEG7).

Envía cada ZIP del corpus (tools/seg_corpus.sh) a `POST /v1/segmentations` de un
servicio en marcha y verifica cada entrega contra su bundle de entrada:

- recuentos del manifiesto, de cada unidad y de las líneas;
- cada `parent_id` de un hijo resuelve a un padre de la misma unidad;
- el 100 % de las citas de padres e hijos: intervalo UTF-8 válido del texto, localizador
  idéntico al del concepto en el bundle, `cell_range` dentro del rango de la región;
- la huella del ZIP y la del original incluido, y la copia exacta del informe;
- los pasajes conocidos de SEG3 a SEG5.

Mide por petición el tiempo de cliente y los tamaños; con `--container`, lee además del
registro del servicio los tiempos por etapa, la memoria máxima del hijo y el disco.

Uso: uv run tools/seg_acceptance.py URL CORPUS [--concurrency N] [--container NOMBRE]
     [--json SALIDA]
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import re
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.request
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import yaml


def post(url: str, body: bytes) -> tuple[int, bytes]:
    req = urllib.request.Request(
        url.rstrip("/") + "/v1/segmentations",
        data=body,
        method="POST",
        headers={"Content-Type": "application/zip"},
    )
    try:
        with urllib.request.urlopen(req, timeout=600) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()
    except (urllib.error.URLError, ConnectionError) as e:
        # Sin cupo, el servicio responde 503 y cierra sin leer el cuerpo; si el cliente
        # aún lo envía, ve la conexión rota en lugar de la respuesta.
        reason = getattr(e, "reason", e)
        if isinstance(reason, ConnectionError):
            return 503, str(reason).encode()
        raise


def frontmatter(text: str) -> dict:
    if not text.startswith("---\n"):
        return {}
    end = text.index("\n---\n", 4)
    return yaml.safe_load(text[4:end]) or {}


def col(letters: str) -> int:
    n = 0
    for c in letters:
        n = n * 26 + ord(c) - 64
    return n


def cell(a1: str) -> tuple[int, int]:
    m = re.fullmatch(r"\$?([A-Z]{1,3})\$?(\d+)", a1)
    if not m:
        raise ValueError(a1)
    return col(m.group(1)), int(m.group(2))


def within(inner: str, outer: str) -> bool:
    a, b = (outer.split(":") + [outer])[:2]
    (c0, r0), (c1, r1) = cell(a), cell(b)
    for part in inner.split(":"):
        c, r = cell(part)
        if not (c0 <= c <= c1 and r0 <= r <= r1):
            return False
    return True


class Bundle:
    """Bundle de entrada: localizadores por concepto, informe y original."""

    def __init__(self, data: bytes):
        self.data = data
        self.zip = zipfile.ZipFile(io.BytesIO(data))
        self.names = set(self.zip.namelist())
        self._spans: dict[str, dict[str, dict]] = {}

    def text(self, name: str) -> str:
        return self.zip.read(name).decode("utf-8")

    def spans(self, path: str) -> dict[str, dict]:
        if path not in self._spans:
            fm = frontmatter(self.text(path))
            spans = {s["id"]: s for s in fm.get("source_spans") or []}
            if fm.get("block_spans"):
                extra = json.loads(self.text(fm["block_spans"].lstrip("/")))
                spans.update({s["id"]: s for s in extra["source_spans"]})
            self._spans[path] = spans
        return self._spans[path]


def same(a, b) -> bool:
    """Igualdad de localizadores; los números se comparan por valor."""
    return json.dumps(a, sort_keys=True) == json.dumps(b, sort_keys=True)


def check(name: str, bundle: Bundle, delivery: bytes) -> dict:
    out = zipfile.ZipFile(io.BytesIO(delivery))
    files = out.namelist()
    assert files == ["manifest.json", "parents.jsonl", "chunks.jsonl", "conversion-report.md"], files
    manifest = json.loads(out.read("manifest.json"))
    parents = [json.loads(l) for l in out.read("parents.jsonl").decode().splitlines()]
    chunks = [json.loads(l) for l in out.read("chunks.jsonl").decode().splitlines()]
    assert out.read("conversion-report.md") == bundle.zip.read("conversion-report.md"), "informe"
    assert manifest["bundle_sha256"] == hashlib.sha256(bundle.data).hexdigest(), "bundle_sha256"
    source = manifest["source_file"]
    original = bundle.zip.read(source["path"].lstrip("/"))
    assert hashlib.sha256(original).hexdigest() == source["sha256"], "huella del original"
    units = manifest["units"]
    assert sum(u["parent_count"] for u in units) == manifest["parent_count"] == len(parents)
    assert sum(u["chunk_count"] for u in units) == manifest["chunk_count"] == len(chunks)
    by_parent = {p["parent_id"]: p for p in parents}
    citations = 0
    for record in parents + chunks:
        unit = record["unit_id"]
        path = unit.split("/", 1)[1]
        spans = bundle.spans(path)
        raw = record["text"].encode("utf-8")
        assert record["citations"], f"{unit}: registro sin citas"
        for c in record["citations"]:
            a, b = c["start_byte"], c["end_byte"]
            assert 0 <= a < b <= len(raw), f"{unit}: intervalo fuera del texto"
            raw[a:b].decode("utf-8")  # límites de carácter
            raw[:a].decode("utf-8")
            span = c["span"]
            assert span["id"] in spans, f"{unit}: localizador {span['id']} inexistente"
            assert same(span, spans[span["id"]]), f"{unit}: localizador {span['id']} distinto"
            if c["precision"] == "cell":
                assert within(c["cell_range"], span["range"]), f"{unit}: celda fuera del rango"
            citations += 1
    for c in chunks:
        p = by_parent.get(c["parent_id"])
        assert p is not None and p["unit_id"] == c["unit_id"], "hijo sin padre de su unidad"
        assert c["text"] in p["text"], "hijo fuera de su padre"
    known(name, chunks)
    return {
        "units": len(units),
        "parents": len(parents),
        "chunks": len(chunks),
        "citations": citations,
        "segmentation_status": manifest["segmentation_status"],
        "source_status": manifest["source_status"],
    }


def cited(chunk: dict, needle: str) -> list[dict]:
    raw = chunk["text"].encode("utf-8")
    n = needle.encode("utf-8")
    return [c for c in chunk["citations"] if n in raw[c["start_byte"] : c["end_byte"]]]


def known(name: str, chunks: list[dict]) -> None:
    """Pasajes conocidos de SEG3 a SEG5."""
    if name.endswith("pdf/muestras/informe_tecnico.pdf.zip"):
        assert any(
            c["span"]["id"] == "u-2" and "boxes" in c["span"] for ch in chunks for c in ch["citations"]
        ), "informe_tecnico: u-2"
    if name.endswith("docx/muestras/guia_tecnica.docx.zip"):
        hits = [c for ch in chunks for c in cited(ch, "F_1=(2PR)/(P+R)")]
        assert hits and hits[0]["span"]["id"] == "b-7", "guia_tecnica: F_1 en b-7"
    if name.endswith("pptx/rich.pptx.zip"):
        hits = [c for ch in chunks for c in cited(ch, "E=mc^2+a/b")]
        assert hits and hits[0]["span"]["shape_id"] == 4, "rich: forma 4"
    if name.endswith("xlsx/muestras/ventas_trimestrales.xlsx.zip"):
        row = next(ch for ch in chunks if ch["text"].startswith("A250 Fecha = "))
        raw = row["text"].encode("utf-8")
        assert raw[140:146] == b"777.75", "ventas: bytes de F250"
        c = cited(row, "777.75")[0]
        assert (c["start_byte"], c["end_byte"], c["cell_range"]) == (140, 146, "F250")
        assert c["cell_record"]["formula"] == "=D250*E250"


LOG = re.compile(r"segmentación (.*)$")
FIELD = re.compile(r'(\w+)=("[^"]*"|\S+)')


def service_metrics(container: str) -> list[dict]:
    logs = subprocess.run(
        ["docker", "logs", container], capture_output=True, text=True, check=True
    )
    rows = []
    for line in (logs.stdout + logs.stderr).splitlines():
        m = LOG.search(line)
        if m:
            rows.append({k: v.strip('"') for k, v in FIELD.findall(m.group(1))})
    return rows


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("url")
    ap.add_argument("corpus", type=Path)
    ap.add_argument("--concurrency", type=int, default=1)
    ap.add_argument("--container")
    ap.add_argument("--json", type=Path)
    args = ap.parse_args()
    corpus = json.loads((args.corpus / "manifest.json").read_text())
    items = corpus["bundles"]

    def run(item: dict) -> dict:
        data = (args.corpus / item["bundle"]).read_bytes()
        busy = 0
        while True:
            t = time.monotonic()
            status, body = post(args.url, data)
            ms = round((time.monotonic() - t) * 1000)
            if status != 503:
                break
            busy += 1
            time.sleep(0.2)
        row = {
            "bundle": item["bundle"],
            "format": item["bundle"].split("/")[0],
            "status": status,
            "busy_503": busy,
            "client_ms": ms,
            "bytes_in": len(data),
            "bytes_out": len(body),
        }
        if status != 200:
            row["error"] = body.decode("utf-8", "replace")
            return row
        try:
            row.update(check(item["bundle"], Bundle(data), body))
        except AssertionError as e:
            row["error"] = f"verificación: {e}"
        return row

    started = time.monotonic()
    with ThreadPoolExecutor(max_workers=args.concurrency) as pool:
        rows = list(pool.map(run, items))
    wall = round(time.monotonic() - started, 1)

    if args.container:
        by_size = {}
        for m in service_metrics(args.container):
            if m.get("status") == "200":
                by_size[int(m["bytes_in"])] = m
        for r in rows:
            m = by_size.get(r["bytes_in"])
            if m:
                for k in ("receive_ms", "child_ms", "ms", "max_rss_kib", "disk_bytes"):
                    r[k] = int(m[k])

    failed = [r for r in rows if r["status"] != 200 or "error" in r]
    print(f"{len(rows)} ZIP, concurrencia {args.concurrency}, {wall} s; fallos: {len(failed)}")
    print("| Formato | ZIP | Citas | Cliente ms (mediana / máx.) | Hijo ms máx. | Entrada KiB máx. | Salida KiB máx. | Memoria hijo MiB máx. | Disco KiB máx. | 503 |")
    print("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |")
    for fmt in ("pdf", "docx", "pptx", "xlsx"):
        rs = [r for r in rows if r["format"] == fmt]
        if not rs:
            continue
        mx = lambda k, d=1: max((r.get(k, 0) for r in rs), default=0) / d
        print(
            f"| {fmt.upper()} | {len(rs)} | {sum(r.get('citations', 0) for r in rs)} | "
            f"{statistics.median(r['client_ms'] for r in rs):.0f} / {mx('client_ms'):.0f} | "
            f"{mx('child_ms'):.0f} | {mx('bytes_in', 1024):.0f} | {mx('bytes_out', 1024):.0f} | "
            f"{mx('max_rss_kib', 1024):.0f} | {mx('disk_bytes', 1024):.0f} | "
            f"{sum(r['busy_503'] for r in rs)} |"
        )
    for r in failed:
        print(f"FALLO {r['bundle']}: {r['status']} {r.get('error', '')}", file=sys.stderr)
    if args.json:
        args.json.write_text(
            json.dumps({"corpus": corpus.get("image_id"), "concurrency": args.concurrency, "wall_s": wall, "rows": rows}, indent=2, ensure_ascii=False)
        )
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
