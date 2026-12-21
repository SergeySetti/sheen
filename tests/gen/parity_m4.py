#!/usr/bin/env python3
"""Records what the Python drafts make of the M4 fixtures, for the parity test
(crates/sheen-cli/tests/m4.rs).

  * JSON arrays, concatenated JSON and JSON Lines: `jsonl_to_parquet.py` on the JSON Lines
    copy of the records (the line that is not an object left out: sheen rejects it)
  * --source-key _source --flatten: pandas `json_normalize(sep=".")` of the `_source` objects
  * SQLite: `sqlite_to_parquet.py`, every table

Writes tests/fixtures/m4/parity.json: per fixture (per table for SQLite), the columns, the
row count and every value. Blobs are written as {"hex": "..."}. Run locally only; the result
is committed. The drafts live outside this repository:

    python tests/gen/parity_m4.py C:/stt/osint/scripts
"""

from __future__ import annotations

import json
import math
import subprocess
import sys
import tempfile
from pathlib import Path

import pandas as pd
import pyarrow.parquet as pq

FIX = Path(__file__).resolve().parents[1] / "fixtures" / "m4"


def plain(v):
    if isinstance(v, bytes):
        return {"hex": v.hex()}
    if isinstance(v, float) and math.isnan(v):
        return None
    if isinstance(v, dict):
        return {k: plain(x) for k, x in v.items()}
    if isinstance(v, list):
        return [plain(x) for x in v]
    if hasattr(v, "isoformat"):
        return v.isoformat()
    return v


def from_parquet(path: Path) -> dict:
    t = pq.read_table(path)
    return {"columns": t.column_names, "rows": t.num_rows,
            "values": [[plain(x) for x in r.values()] for r in t.to_pylist()]}


def main() -> None:
    scripts = Path(sys.argv[1] if len(sys.argv) > 1 else "C:/stt/osint/scripts")
    manifest = json.loads((FIX / "manifest.json").read_text(encoding="utf-8"))
    out: dict = {}
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        # The JSON Lines draft on the object lines of records.jsonl.
        lines = (FIX / "records.jsonl").read_text(encoding="utf-8").splitlines()
        clean = tmp / "records.jsonl"
        clean.write_text("".join(l + "\n" for l in lines if l.startswith("{")), encoding="utf-8")
        dst = tmp / "records.parquet"
        subprocess.run([sys.executable, str(scripts / "jsonl_to_parquet.py"), str(clean), str(dst)],
                       check=True, capture_output=True)
        ref = from_parquet(dst)
        for name, e in manifest.items():
            if name == "records.jsonl" or e.get("same_as") == "records.jsonl":
                out[name] = ref

        for name, e in manifest.items():
            if e.get("parity") != "normalize":
                continue
            text = (FIX / name).read_text(encoding="utf-8")
            hits = (json.loads(text) if name.endswith(".json")
                    else [json.loads(l) for l in text.splitlines() if l.strip()])
            df = pd.json_normalize([h["_source"] for h in hits], sep=".")
            out[name] = {"columns": list(df.columns), "rows": len(df),
                         "values": [[plain(x) for x in r] for r in df.astype(object).values.tolist()]}

        db = FIX / "people.db"
        folder = tmp / "people_parquet"
        subprocess.run([sys.executable, str(scripts / "sqlite_to_parquet.py"), str(db),
                        "-o", str(folder)], check=True, capture_output=True)
        for p in sorted(folder.glob("*.parquet")):
            out[f"people.db/{p.stem}"] = from_parquet(p)

    (FIX / "parity.json").write_text(json.dumps(out, indent=1, ensure_ascii=False) + "\n",
                                     encoding="utf-8", newline="\n")
    for name, r in out.items():
        print(f"{name}: {r['rows']} rows, {len(r['columns'])} columns")


if __name__ == "__main__":
    main()
