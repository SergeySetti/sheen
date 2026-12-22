#!/usr/bin/env python3
"""Compares what `sheen convert` made of a file from gen_dirty.py with what is in it.

    python tests/gen/check_dirty.py data/dirty.txt data/dirty.parquet
"""

import json
import sys
from pathlib import Path

import pyarrow.compute as pc
import pyarrow.parquet as pq


def main() -> None:
    src, out = Path(sys.argv[1]), Path(sys.argv[2])
    m = json.loads(src.with_suffix(".json").read_text(encoding="utf-8"))
    bad = []

    def check(what: str, got, want) -> None:
        print("ok " if got == want else "BAD", what, got if got == want else f"{got!r}, expected {want!r}")
        if got != want:
            bad.append(what)

    good = [s for s in m["special"] if s["want"]]
    refused = [s for s in m["special"] if not s["want"] and s["kind"] != "blank"]
    f = pq.ParquetFile(out)
    check("columns", f.schema_arrow.names, ["Ім'я", "Телефон", "Примітка"])
    check("rows", f.metadata.num_rows, m["rows"] + len(good))
    gudz, found = 0, []
    for b in f.iter_batches(batch_size=1 << 20):
        gudz += pc.sum(pc.match_substring(b[0], "Ґудзь")).as_py() or 0
        special = pc.match_substring_regex(b[1], r"^\+000\d\d\d$")
        found += [list(r.values()) for r in b.filter(special).to_pylist()]
    check("rows with Ґудзь", gudz, m["gudz"])
    for got, s in zip(found, good):
        if got != s["want"]:
            check(f"line {s['line']} ({s['kind']})", got, s["want"])
    check("odd rows that are fine", len(found), len(good))
    rejects = Path(f"{out}.rejects").read_text(encoding="utf-8").splitlines()
    lines = [int(r.split("\t")[0]) for r in rejects]
    check("rejected lines", lines, [s["line"] for s in refused])
    check("rejected text", [r.split("\t", 2)[2] for r in rejects], [s["raw"] for s in refused])
    sys.exit(bool(bad))


if __name__ == "__main__":
    main()
