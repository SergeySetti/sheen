#!/usr/bin/env python3
"""Benchmark for M5 (docs/PLAN.md §5): `sheen search` against the DuckDB approach of
`linkedin.py` on the same data.

Generates LinkedIn-like part files (an `emails` column of `list<struct<email, type>>`, plus
the usual profile columns) with DuckDB, then times:

  1. linkedin.py's loop: one file at a time, `count(*)`, `INSERT ... WHERE
     len(list_filter(emails, x -> lower(x['email']) = lower(?))) > 0`, `count(*)`;
  2. the same predicate in one DuckDB query over all files (DuckDB at its best);
  3. `sheen search DIR EMAIL -c emails.email --exact -i`;

and the same three for a substring (`contains(lower(...), lower(?))` / `sheen search` without
`--exact`). Each is run `--runs` times; the best time is kept (warm file cache).

    python tests/gen/bench_m5.py --dir D:/bench --files 20 --rows 1000000
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import subprocess
import sys
import time
from pathlib import Path

import duckdb

TARGET = "Syhra.Target@tqtc.ca"


def generate(d: Path, files: int, rows: int) -> None:
    d.mkdir(parents=True, exist_ok=True)
    con = duckdb.connect()
    for f in range(files):
        out = d / f"part_{f}.parquet"
        if out.exists():
            continue
        base = f * rows
        # The target email sits in one row of the second-to-last file.
        target_row = base + rows // 2 + 1 if f == files - 2 else -1
        con.execute(
            f"""
            COPY (
              SELECT
                i AS id,
                'Person ' || md5(i::varchar)[1:10] AS full_name,
                ['Software Engineer','Sales Manager','Accountant','Teacher','Nurse'][1 + i % 5]
                  AS job_title,
                'Company ' || (i % 50000) AS job_company_name,
                ['kyiv, ukraine','london, united kingdom','toronto, canada',
                 'berlin, germany','new york, united states'][1 + (i * 7) % 5] AS location_name,
                'linkedin.com/in/' || md5(i::varchar || 'u')[1:16] AS linkedin_url,
                1950 + i % 55 AS birth_year,
                CASE WHEN i % 4 = 0 THEN [] ELSE [
                  {{'email': CASE WHEN i = {target_row} THEN '{TARGET}'
                                  ELSE md5(i::varchar)[1:12] || '@gmail.com' END,
                    'type': 'personal'}},
                  {{'email': md5(i::varchar || 'w')[1:10] || '@' ||
                             ['tqtc.ca','acme.com','ukr.net','mail.ru'][1 + i % 4],
                    'type': 'professional'}}
                ] END AS emails,
                ['python','sales','excel','sql','teaching'][1 + i % 5:1 + i % 5 + 2] AS skills
              FROM range({base}, {base + rows}) t(i)
            ) TO '{out.as_posix()}' (FORMAT parquet)
            """
        )
        print(f"wrote {out}", file=sys.stderr)


def linkedin_loop(files: list[Path], target: str, where: str) -> int:
    """linkedin.py's main loop, as written there."""
    con = duckdb.connect()
    con.execute("CREATE TABLE results AS SELECT * FROM read_parquet(?) LIMIT 0", [str(files[0])])
    for f in files:
        con.execute("SELECT count(*) FROM read_parquet(?)", [str(f)]).fetchone()
        con.execute("SELECT count(*) FROM results").fetchone()
        con.execute(f"INSERT INTO results SELECT * FROM read_parquet(?) WHERE {where}", [str(f), target])
        con.execute("SELECT count(*) FROM results").fetchone()
    return con.execute("SELECT count(*) FROM results").fetchone()[0]


def duckdb_one_query(d: Path, target: str, where: str) -> int:
    con = duckdb.connect()
    glob = (d / "part_*.parquet").as_posix()
    return con.execute(f"SELECT count(*) FROM (SELECT * FROM read_parquet('{glob}') WHERE {where})", [target]).fetchone()[0]


def sheen(binary: str, d: Path, target: str, extra: list[str], out: Path) -> int:
    if out.exists():
        out.unlink()
    r = subprocess.run(
        [binary, "search", str(d), target, "-c", "emails.email", "-i", "--silent", "-o", str(out), *extra],
        capture_output=True,
        text=True,
    )
    if r.returncode not in (0, 3):
        raise SystemExit(f"sheen failed: {r.stderr}")
    if r.returncode == 3:
        return 0
    return duckdb.connect().execute(f"SELECT count(*) FROM '{out.as_posix()}'").fetchone()[0]


def best(runs: int, f):
    times, result = [], None
    for _ in range(runs):
        t = time.perf_counter()
        result = f()
        times.append(time.perf_counter() - t)
    return min(times), result


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", type=Path, required=True)
    ap.add_argument("--files", type=int, default=20)
    ap.add_argument("--rows", type=int, default=1_000_000)
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--sheen", default=str(Path(__file__).resolve().parents[2] / "target/release/sheen"))
    a = ap.parse_args()

    generate(a.dir, a.files, a.rows)
    files = sorted(a.dir.glob("part_*.parquet"), key=lambda p: int(p.stem.split("_")[1]))
    size = sum(f.stat().st_size for f in files)
    out = a.dir.parent / "bench_hits.parquet"

    exact = "len(list_filter(emails, x -> lower(x['email']) = lower(?))) > 0"
    contains = "len(list_filter(emails, x -> contains(lower(x['email']), lower(?)))) > 0"
    sub = "target@tqtc"
    cases = [
        ("exact, -i", TARGET, exact, ["--exact"]),
        ("substring, -i", sub, contains, []),
    ]
    results = {
        "machine": {
            "os": platform.platform(),
            "cpu": platform.processor(),
            "cores": os.cpu_count(),
            "duckdb": duckdb.__version__,
        },
        "data": {"files": len(files), "rows": a.files * a.rows, "bytes": size},
        "cases": [],
    }
    for name, term, where, flags in cases:
        t1, n1 = best(a.runs, lambda: linkedin_loop(files, term, where))
        t2, n2 = best(a.runs, lambda: duckdb_one_query(a.dir, term, where))
        t3, n3 = best(a.runs, lambda: sheen(a.sheen, a.dir, term, flags, out))
        if not (n1 == n2 == n3):
            raise SystemExit(f"{name}: different results: linkedin.py {n1}, duckdb {n2}, sheen {n3}")
        row = {
            "case": name,
            "matches": n1,
            "linkedin_py_s": round(t1, 3),
            "duckdb_one_query_s": round(t2, 3),
            "sheen_s": round(t3, 3),
        }
        results["cases"].append(row)
        print(json.dumps(row), file=sys.stderr)
    print(json.dumps(results, indent=2))


if __name__ == "__main__":
    main()
