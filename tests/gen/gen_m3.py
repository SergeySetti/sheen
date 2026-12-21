#!/usr/bin/env python3
"""Writes the M3 fixtures (convert: quoting, types, preambles, escapes, bad rows) to
tests/fixtures/m3/, and manifest.json with what sheen must find in each.

All values are made up. The files are small and committed, so CI needs no Python:
run this only to change the fixtures, then run parity_m3.py.

    python tests/gen/gen_m3.py
"""

from __future__ import annotations

import json
import random
from pathlib import Path

OUT = Path(__file__).resolve().parents[1] / "fixtures" / "m3"

FIRST = ["Олександр", "Марія", "Іван", "Олена", "Дмитро", "Наталія", "Сергій", "Тетяна"]
LAST = ["Шевченко", "Коваленко", "Бондаренко", "Ткаченко", "Кравченко", "Олійник"]
CITY = ["Київ", "Львів", "Одеса", "Харків", "Дніпро", "Вінниця"]
HEADER = ["user_id", "full_name", "email", "phone", "city"]


def people(n: int, seed: int = 1) -> list[list[str]]:
    r = random.Random(seed)
    return [[str(1000 + i), f"{r.choice(LAST)} {r.choice(FIRST)}", f"user{i}@mail.test",
             f"+38050{r.randrange(10**7):07d}", r.choice(CITY)] for i in range(n)]


def table(rows: list[list[str]], delim: str = ",", header: bool = True) -> str:
    lines = ([delim.join(HEADER)] if header else []) + [delim.join(r) for r in rows]
    return "\n".join(lines) + "\n"


manifest: dict[str, dict] = {}


def fixture(name: str, data: str | bytes, **expect) -> None:
    (OUT / name).write_bytes(data.encode() if isinstance(data, str) else data)
    expect.setdefault("args", [])
    expect.setdefault("rejects", 0)
    expect.setdefault("repeated_headers", 0)
    manifest[name] = expect


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    for f in OUT.iterdir():
        if f.is_file():
            f.unlink()

    # Quoting: delimiters, doubled quotes and line breaks inside quotes, CRLF, empty fields,
    # one row with a field too many.
    r = random.Random(2)
    lines = ["id,name,note,score,active"]
    for i in range(80):
        note = r.choice(['plain', '"with, comma"', '"say ""hi"""', '"two\r\nlines"', ""])
        score = f"{r.randrange(1000) / 10}" if i % 7 else ""
        lines.append(f"{i},{r.choice(LAST)},{note},{score},{'true' if i % 3 else 'false'}")
    lines.insert(40, "999,extra,field,1.0,true,oops")
    fixture("quoted.csv", "\r\n".join(lines) + "\r\n", parity="duckdb", delimiter=",",
            header_line=1, header=True, rows=80, rejects=1,
            types={"id": "Int64", "name": "Utf8", "note": "Utf8", "score": "Float64",
                   "active": "Boolean"})

    # Types: phone numbers with +, codes with leading zeros stay text.
    rows = []
    for i in range(50):
        rows.append([str(i * 3), f"{i * 1.25:.2f}", f"{i % 10:05d}", f"+38050{i:07d}", str(-i)])
    fixture("typed.tsv", "id\tprice\tzip\tphone\tdelta\n" + "".join("\t".join(x) + "\n" for x in rows),
            parity="duckdb", delimiter="\t", header_line=1, header=True, rows=50,
            types={"id": "Int64", "price": "Float64", "zip": "Utf8", "phone": "Utf8",
                   "delta": "Int64"})

    # A value that doesn't fit the type taken from the first rows: the row goes to rejects.
    late = "n,v\n" + "".join(f"{i},{i}\n" for i in range(20)) + "20,twenty\n21,21\n"
    fixture("late_text.csv", late, args=["--infer-rows", "5"], delimiter=",", header_line=1,
            header=True, rows=21, rejects=1)

    # Preambles (docs/PLAN.md §6).
    pre = "".join(f"https://leaks{i}.example/dumps/2024\n" for i in range(5))
    pre += "\n╔══════════════════════╗\n║  FRESH DUMPS DAILY   ║\n╚══════════════════════╝\nt.me/example\n\n"
    fixture("pre_urls_banner.txt", pre + table(people(40), "\t"), parity="duckdb",
            delimiter="\t", header_line=12, header=True, rows=40)

    banner = ("=== Contacts, phones, emails ===\n"
              "Visit a.example, b.example, c.example for more\n"
              "-----, -----\n\n")
    fixture("pre_banner_delim.csv", banner + table(people(40, 3)), parity="duckdb",
            delimiter=",", header_line=5, header=True, rows=40)

    comments = "# exported 2024-01-01\n# source: made up\n"
    body = table(people(30, 4), ";").splitlines()
    body.insert(10, "# page 2")
    fixture("pre_hash_comments.csv", comments + "\n".join(body) + "\n",
            args=["--comment", "#"], delimiter=";", header_line=3, header=True, rows=30)

    noheader = "".join(f"https://mirror{i}.example/x\n" for i in range(4)) + "\n"
    fixture("pre_noheader_pipe.txt", noheader + table(people(30, 5), "|", header=False),
            parity="duckdb", delimiter="|", header_line=6, header=False, rows=30)

    half = table(people(30, 6)).splitlines()
    rep = half + half[:1] + [",".join(r) for r in people(60, 6)[30:]]
    fixture("pre_repeated_header.csv", "\n".join(rep) + "\n", delimiter=",", header_line=1,
            header=True, rows=60, repeated_headers=1)

    trail = table(people(30, 7)) + "\n-------------------------\nDownloaded from leaks.example\n"
    fixture("pre_trailing_banner.csv", trail, delimiter=",", header_line=1, header=True,
            rows=30, rejects=2)

    single = "*** emails ***\n\n" + "".join(f"user{i}@mail.test\n" for i in range(30))
    fixture("pre_single_column.txt", single, delimiter=None, header_line=3, header=False, rows=30)

    # PostgreSQL COPY text: escapes, \N, empty strings, a short row, the \. marker.
    rows = []
    for i, p in enumerate(people(40, 8)):
        name = p[1]
        if i % 5 == 1:
            name += "\\tjr"
        if i % 7 == 2:
            name = "line\\none\\\\two"
        email = "\\N" if i % 4 == 0 else ("" if i % 9 == 0 else p[2])
        rows.append("\t".join([p[0], name, email, p[4]]))
    rows.insert(20, "1999\tshort row")
    fixture("escapes.pgcopy", "\n".join(rows) + "\n\\.\n", parity="pgcopy",
            args=["-f", "pgcopy", "--names", "id,name,email,city"], rows=40, rejects=1)

    # JSON Lines: ints, floats, bools, nulls, nested values, MongoDB Extended JSON, bad lines.
    recs = []
    for i, p in enumerate(people(40, 9)):
        rec = {"id": i, "name": p[1], "score": i * 0.5, "vip": i % 2 == 0,
               "addr": {"city": p[4], "zip": f"{i:05d}"},
               "phone": None if i % 6 == 0 else p[3]}
        if i % 10 == 3:
            rec["_id"] = {"$oid": f"65a{i:021d}"}
            rec["n"] = {"$numberLong": str(i * 1000)}
        recs.append(json.dumps(rec, ensure_ascii=False))
    recs.insert(15, "{not json")
    recs.insert(30, "")
    data = ("\n".join(recs) + "\n").encode()
    fixture("mixed.jsonl", data, parity="jsonl", rows=40, rejects=1)

    (OUT / "manifest.json").write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n",
                                       encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
