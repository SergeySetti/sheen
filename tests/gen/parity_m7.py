#!/usr/bin/env python3
"""Records what the Python drafts say about the M7 fixtures, for crates/sheen-cli/tests/m7.rs.

Runs `search.py list`, `search` and `to-parquet`, and `torrent_files_to_csv.py`. Writes
tests/fixtures/m7/parity.json. Run locally only; the result is committed. The drafts live
outside this repository:

    python tests/gen/parity_m7.py C:/stt/osint
"""

from __future__ import annotations

import csv
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

import pyarrow.parquet as pq

FIX = Path(__file__).resolve().parents[1] / "fixtures" / "m7"
ARCHIVES = ["plain.zip", "plain.tar", "plain.tar.gz"]
SEARCHES = [("gmail.com", []), ("Олена", []), ("Олена", ["--glob", "*"]), ("nothing here", []),
            ("ukr.net", ["--glob", "data/*"]), ("user1", ["-f", "10.txt"]),
            ("user1", ["-f", "notes.csv"])]


def main() -> None:
    root = Path(sys.argv[1] if len(sys.argv) > 1 else "C:/stt/osint")
    env = {**os.environ, "PYTHONPATH": str(root), "PYTHONUTF8": "1"}

    # On Windows click expands `*` in arguments: run in an empty folder, where it stays as is.
    def run(script: str, *args: str) -> str:
        r = subprocess.run([sys.executable, str(root / "scripts" / script), *args], cwd=empty,
                           env=env, capture_output=True, text=True, encoding="utf-8", check=True)
        return r.stdout

    out: dict = {"list": {}, "search": [], "lines": {}, "torrent": {}}
    with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as empty:
        n = 0
        for a in ARCHIVES:
            listed = run("search.py", "list", str(FIX / a), "--glob", "*").splitlines()
            known = {"data/1.txt", "data/2.txt", "data/10.txt", "other/1.txt", "empty.txt", "notes.csv"}
            out["list"][a] = [x for x in listed if x in known]
            for needle, opts in SEARCHES:
                n += 1
                res = Path(tmp) / f"r{n}.txt"
                run("search.py", "search", str(FIX / a), needle, *opts, "-o", str(res))
                lines = res.read_text(encoding="utf-8").splitlines() if res.exists() else []
                out["search"].append({"archive": a, "query": needle, "opts": opts, "lines": lines})
            p = Path(tmp) / f"{n}.parquet"
            run("search.py", "to-parquet", str(FIX / a), "data/2.txt", "-o", str(p))
            t = pq.read_table(p)
            out["lines"][a] = t.column(0).to_pylist()
        for t in sorted(FIX.glob("*.torrent")):
            if t.stem == "broken":
                continue
            o = Path(tmp) / f"{t.stem}.csv"
            run("torrent_files_to_csv.py", str(t), "-o", str(o))
            with o.open(encoding="utf-8", newline="") as f:
                out["torrent"][t.name] = list(csv.reader(f))
    (FIX / "parity.json").write_text(
        json.dumps(out, ensure_ascii=False, indent=1) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
