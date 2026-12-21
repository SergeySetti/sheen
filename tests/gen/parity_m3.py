#!/usr/bin/env python3
"""Records what the Python drafts make of the M3 fixtures, for the parity test
(crates/sheen-cli/tests/m3.rs).

  * pgcopy: `pgcopy_to_parquet.py`
  * jsonl:  `jsonl_to_parquet.py`
  * csv:    DuckDB `read_csv`, the reader `parquet_guru.py` prints its convert command for,
            given the header line and delimiter from manifest.json

Writes tests/fixtures/m3/parity.json: per fixture, the columns, the row count and every
value. Run locally only; the result is committed. The drafts live outside this repository:

    python tests/gen/parity_m3.py C:/stt/osint/scripts
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
from pathlib import Path

import duckdb
import pyarrow.parquet as pq

FIX = Path(__file__).resolve().parents[1] / "fixtures" / "m3"


def lit(s: str) -> str:
    return "'" + s.replace("'", "''") + "'"


def from_parquet(path: Path) -> dict:
    t = pq.read_table(path)
    return {"columns": t.column_names, "rows": t.num_rows,
            "values": [list(r.values()) for r in t.to_pylist()]}


def duck(path: Path, e: dict) -> dict:
    opts = [f"delim={lit(e['delimiter'])}", "quote='\"'", "escape='\"'",
            f"header={'true' if e['header'] else 'false'}", f"skip={e['header_line'] - 1}",
            "all_varchar=true", "ignore_errors=true", "null_padding=false"]
    if not e["header"]:
        names = ", ".join(lit(f"col_{i}") for i in range(1, 6))
        opts.append(f"names=[{names}]")
    rel = duckdb.sql(f"select * from read_csv({lit(str(path))}, {', '.join(opts)})")
    rows = rel.fetchall()
    return {"columns": rel.columns, "rows": len(rows), "values": [list(r) for r in rows]}


def main() -> None:
    scripts = Path(sys.argv[1] if len(sys.argv) > 1 else "C:/stt/osint/scripts")
    manifest = json.loads((FIX / "manifest.json").read_text(encoding="utf-8"))
    out: dict = {}
    with tempfile.TemporaryDirectory() as tmp:
        for name, e in manifest.items():
            kind = e.get("parity")
            if not kind:
                continue
            src = FIX / name
            dst = Path(tmp) / (name + ".parquet")
            if kind == "duckdb":
                out[name] = duck(src, e)
                continue
            if kind == "pgcopy":
                names = e["args"][e["args"].index("--names") + 1]
                cmd = [sys.executable, str(scripts / "pgcopy_to_parquet.py"), str(src), str(dst),
                       "--names", names]
            else:
                cmd = [sys.executable, str(scripts / "jsonl_to_parquet.py"), str(src), str(dst)]
            subprocess.run(cmd, check=True, capture_output=True)
            out[name] = from_parquet(dst)
            rejects = Path(str(dst) + ".rejects.txt")
            if rejects.exists():
                out[name]["rejects"] = len(rejects.read_text(encoding="utf-8").splitlines())
    (FIX / "parity.json").write_text(json.dumps(out, indent=1, ensure_ascii=False) + "\n",
                                     encoding="utf-8", newline="\n")
    for name, r in out.items():
        print(f"{name}: {r['rows']} rows, {len(r['columns'])} columns")


if __name__ == "__main__":
    main()
