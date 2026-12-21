#!/usr/bin/env python3
"""Expected results of `sheen search` on tests/fixtures/m5, computed with DuckDB (the engine
of linkedin.py), written to tests/fixtures/m5/parity.json.

Each case is the arguments after the folder, and the matching rows as (file, row, id), with
`row` DuckDB's `file_row_number`. A row matches if any searched value matches any term:

  substring  contains(v, t)          -i: contains(lower(v), lower(t))
  exact      v = t                   -i: lower(v) = lower(t)
  prefix     starts_with(v, t)       -i: starts_with(lower(v), lower(t))
  regex      regexp_matches(v, p)    -i: regexp_matches(v, p, 'i')

Values inside lists and maps match one by one (`list_filter`, `map_keys`, `map_values`).

    python tests/gen/parity_m5.py
"""

from __future__ import annotations

import json
from pathlib import Path

import duckdb

DIR = Path(__file__).resolve().parents[1] / "fixtures" / "m5"
FILES = ["people_1.parquet", "people_2.parquet", "people_10.parquet"]

# The searchable leaves of each file: (-c name, kind, column).
PEOPLE = [
    ("name", "s", "name"),
    ("city", "s", "city"),
    ("note", "s", "note"),
    ("emails.email", "ls", ("emails", "email")),
    ("emails.type", "ls", ("emails", "type")),
    ("phones", "l", "phones"),
    ("attrs.key", "mk", "attrs"),
    ("attrs.value", "mv", "attrs"),
]
LEAVES = {
    "people_1.parquet": PEOPLE,
    "people_2.parquet": PEOPLE,
    "people_10.parquet": [("name", "s", "name"), ("source", "s", "source")],
}
CAST = {"id": "id::varchar"}

CASES = [
    ["gmail"],
    ["ivan|olena", "-i"],
    ["олена", "-i"],
    ["Олена"],
    ["JÜRGEN", "-i", "-c", "name"],
    ["@ukr.net", "-c", "emails.email"],
    ["professional", "-c", "emails"],
    ["personal", "--exact", "-c", "emails.type"],
    ["Kyiv", "--exact", "-c", "city"],
    ["KYIV|odesa", "--exact", "-i", "-c", "city"],
    ["Ky", "--prefix", "-c", "city"],
    ["^(Ivan|anna) [0-9]{2}$", "--regex", "-c", "name"],
    ["^u10[0-9]{2}\\.1@", "--regex", "-i", "-c", "emails.email"],
    ["v12", "-c", "attrs.value"],
    ["leak", "-c", "attrs"],
    ["42", "-c", "id"],
    ["+38050", "-c", "phones"],
    ["call", "-c", "note"],
    ["dump|forum"],
]


def sql_str(s: str) -> str:
    return "'" + s.replace("'", "''") + "'"


def predicate(v: str, mode: str, terms: list[str], ic: bool) -> str:
    parts = []
    for t in terms:
        q = sql_str(t)
        if mode == "regex":
            parts.append(f"regexp_matches({v}, {q}{', ' + sql_str('i') if ic else ''})")
            continue
        a, b = (f"lower({v})", f"lower({q})") if ic else (v, q)
        parts.append(
            {"substring": f"contains({a}, {b})", "exact": f"{a} = {b}", "prefix": f"starts_with({a}, {b})"}[mode]
        )
    return "(" + " OR ".join(parts) + ")"


def leaf_expr(kind: str, col, p) -> str:
    if kind == "s":
        return f"coalesce({p(col)}, false)"
    if kind == "ls":
        c, f = col
        return f"coalesce(len(list_filter({c}, x -> {p(f'x.{f}')})) > 0, false)"
    if kind == "l":
        return f"coalesce(len(list_filter({col}, x -> {p('x')})) > 0, false)"
    if kind in ("mk", "mv"):
        fn = "map_keys" if kind == "mk" else "map_values"
        return f"coalesce(len(list_filter({fn}({col}), x -> {p('x')})) > 0, false)"
    raise ValueError(kind)


def parse(args: list[str]):
    query, rest = args[0], args[1:]
    mode, ic, cols = "substring", False, []
    i = 0
    while i < len(rest):
        a = rest[i]
        if a == "-i":
            ic = True
        elif a in ("--exact", "--prefix", "--regex"):
            mode = a[2:]
        elif a == "-c":
            i += 1
            cols.append(rest[i])
        i += 1
    terms = [query] if mode == "regex" else [t for t in query.split("|") if t]
    return terms, mode, ic, cols


def main() -> None:
    con = duckdb.connect()
    out = []
    for args in CASES:
        terms, mode, ic, cols = parse(args)
        hits = []
        for f in FILES:
            leaves = LEAVES[f]
            exprs = []
            if not cols:
                chosen = leaves
            else:
                chosen = [lf for lf in leaves if any(lf[0] == c or lf[0].startswith(c + ".") for c in cols)]
            p = lambda v: predicate(v, mode, terms, ic)  # noqa: E731
            exprs = [leaf_expr(k, c, p) for _, k, c in chosen]
            exprs += [f"coalesce({p(CAST[c])}, false)" for c in cols if c in CAST]
            if not exprs:
                continue  # sheen skips a file without the columns named with -c
            rows = con.execute(
                f"SELECT file_row_number, id FROM read_parquet(?, file_row_number = true) "
                f"WHERE {' OR '.join(exprs)} ORDER BY file_row_number",
                [str(DIR / f)],
            ).fetchall()
            hits += [[f, r, i] for r, i in rows]
        out.append({"args": args, "hits": hits})
        print(f"{len(hits):5} {args}")
    # One case per line, compact: the file is committed.
    lines = ",\n".join(json.dumps(c, ensure_ascii=False, separators=(",", ":")) for c in out)
    (DIR / "parity.json").write_text(f"[\n{lines}\n]\n", encoding="utf-8")


if __name__ == "__main__":
    main()
