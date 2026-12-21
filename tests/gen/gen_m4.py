#!/usr/bin/env python3
"""Writes the M4 fixtures (convert: JSON arrays and concatenated JSON, --source-key,
--flatten, SQLite) to tests/fixtures/m4/, and manifest.json with what sheen must find.

All values are made up. The files are small and committed, so CI needs no Python:
run this only to change the fixtures, then run parity_m4.py.

    python tests/gen/gen_m4.py
"""

from __future__ import annotations

import json
import random
import sqlite3
from pathlib import Path

OUT = Path(__file__).resolve().parents[1] / "fixtures" / "m4"

FIRST = ["Олександр", "Марія", "Іван", "Олена", "Дмитро", "Наталія"]
CITY = ["Київ", "Львів", "Одеса", "Харків"]

manifest: dict[str, dict] = {}


def fixture(name: str, data: str | bytes, **expect) -> None:
    (OUT / name).write_bytes(data.encode() if isinstance(data, str) else data)
    manifest[name] = expect


def records(n: int, seed: int = 4) -> list[dict]:
    r = random.Random(seed)
    out = []
    for i in range(n):
        rec = {
            "id": 500 + i,
            "name": f"{r.choice(FIRST)} {i}",
            "score": round(r.random() * 100, 3) if i % 5 else i,
            "active": i % 3 == 0,
            "tags": [r.choice(CITY) for _ in range(i % 3)],
            "user": {"login": f"u{i}", "geo": {"city": r.choice(CITY), "zip": f"0{i:04d}"}},
            "_id": {"$oid": f"{i:024x}"},
            "seen": {"$date": {"$numberLong": str(1_600_000_000_000 + i * 86_400_000)}},
            "note": None if i % 4 == 0 else f'say "hi" {i}\nnext line',
        }
        out.append(rec)
    return out


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    recs = records(40)

    # The same records three ways; the JSON Lines draft is the reference for all of them.
    bad = ["just text", 17]
    jsonl = "".join(json.dumps(x, ensure_ascii=False) + "\n" for x in recs[:20])
    jsonl += json.dumps(bad[0]) + "\n"
    jsonl += "".join(json.dumps(x, ensure_ascii=False) + "\n" for x in recs[20:])
    fixture("records.jsonl", jsonl, rows=40, rejects=1, args=[])
    array = recs[:20] + [bad[0]] + recs[20:]
    text = json.dumps(array, ensure_ascii=False, indent=2) + "\n"
    line = text.split("\n").index('  "just text",') + 1
    fixture("records.json", text, rows=40, rejects=1, args=[], same_as="records.jsonl",
            reject_line=line)
    concat = "".join(json.dumps(x, ensure_ascii=False, indent=1) + ("\n" if i % 2 else "")
                     for i, x in enumerate(array))
    fixture("concat.json", concat, rows=40, rejects=1, args=[], same_as="records.jsonl")

    # Elasticsearch-style dump, flattened: pandas json_normalize is the reference.
    r = random.Random(9)
    hits = [{"_index": "people", "_id": str(i), "_source": {
        "id": i, "name": r.choice(FIRST),
        "address": {"city": r.choice(CITY), "street": {"name": f"street {i}", "no": i % 40}},
        "phones": [f"+38067{r.randrange(10**7):07d}" for _ in range(1 + i % 2)],
        "rating": round(r.random() * 5, 2),
    }} for i in range(30)]
    fixture("es.json", json.dumps(hits, ensure_ascii=False, indent=1) + "\n",
            rows=30, rejects=0, args=["--source-key", "_source", "--flatten"],
            parity="normalize")
    fixture("es.jsonl", "".join(json.dumps(h, ensure_ascii=False) + "\n" for h in hits),
            rows=30, rejects=0, args=["--source-key", "_source", "--flatten"],
            parity="normalize")

    # SQLite: loose types, blobs, NULL-only columns, a view, a name that isn't a file name.
    db = OUT / "people.db"
    db.unlink(missing_ok=True)
    con = sqlite3.connect(db)
    con.executescript("""
        CREATE TABLE person (id INTEGER PRIMARY KEY, name TEXT, age INTEGER, score REAL,
                             photo BLOB, code, born DATE, nick VARCHAR(20));
        CREATE TABLE phone (person_id INTEGER, number TEXT, kind TEXT);
        CREATE TABLE "odd/name" (x INTEGER, y TEXT);
        CREATE VIEW adults AS SELECT id, name, age FROM person WHERE age >= 18;
    """)
    r = random.Random(3)
    for i in range(1, 61):
        age = r.randrange(10, 80) if i % 17 else "unknown"
        score = r.randrange(0, 100) if i % 2 else round(r.random() * 100, 2)
        photo = bytes([i % 256, 0, 255, i * 7 % 256]) if i % 3 else None
        code = [i, f"c{i}", 2.5, b"\x00\xff", "Київ"][i % 5]
        con.execute("INSERT INTO person VALUES (?, ?, ?, ?, ?, ?, NULL, NULL)",
                    (i, f"{r.choice(FIRST)} {i}", age, score, photo, code))
        for k in range(i % 3):
            con.execute("INSERT INTO phone VALUES (?, ?, ?)",
                        (i, f"+38050{r.randrange(10**7):07d}", ["mobile", "home"][k % 2]))
    con.execute("INSERT INTO \"odd/name\" VALUES (1, 'a'), (2, NULL)")
    con.commit()
    con.close()
    manifest["people.db"] = {"tables": {"person": 60, "phone": 60, "odd/name": 2},
                             "views": {"adults": None}, "parity": "sqlite"}

    (OUT / "manifest.json").write_text(json.dumps(manifest, indent=1, ensure_ascii=False) + "\n",
                                       encoding="utf-8", newline="\n")
    for name in manifest:
        print(name)


if __name__ == "__main__":
    main()
