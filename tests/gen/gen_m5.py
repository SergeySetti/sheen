#!/usr/bin/env python3
"""Writes the M5 fixtures (search) to tests/fixtures/m5/: Parquet files with plain, dictionary,
large-string, list, list<struct> and map columns, nulls and several row groups, a file with
other columns, and a text file that search must skip.

All values are made up. The files are small and committed, so CI needs no Python: run this
only to change the fixtures, then run parity_m5.py.

    python tests/gen/gen_m5.py
"""

from __future__ import annotations

import random
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq

OUT = Path(__file__).resolve().parents[1] / "fixtures" / "m5"

FIRST = ["Олена", "ОЛЕНА", "Ivan", "IVAN", "Maria", "Дмитро", "Наталія", "Jürgen", "Olena", "anna"]
CITY = ["Київ", "Kyiv", "Львів", "Odesa", "Kharkiv", "Kyiv Oblast"]
DOMAIN = ["gmail.com", "GMAIL.com", "ukr.net", "i.ua", "x1.test"]
KIND = ["personal", "professional", None]


def people(n: int, seed: int, first_id: int) -> pa.Table:
    r = random.Random(seed)
    ids, names, cities, notes, emails, phones, attrs, scores = [], [], [], [], [], [], [], []
    for i in range(n):
        ids.append(first_id + i)
        names.append(None if i % 17 == 0 else f"{r.choice(FIRST)} {r.randrange(1000)}")
        cities.append(None if i % 11 == 0 else r.choice(CITY))
        notes.append(None if i % 3 else f"note {i}: call +380{r.randrange(10**8, 10**9)}")
        k = i % 5
        if k == 0:
            emails.append(None)
        elif k == 1:
            emails.append([])
        else:
            emails.append(
                [
                    {
                        "email": None if (i + j) % 13 == 0 else f"u{first_id + i}.{j}@{r.choice(DOMAIN)}",
                        "type": r.choice(KIND),
                    }
                    for j in range(k - 1)
                ]
            )
        phones.append(None if i % 7 == 0 else [f"+380{r.randrange(10**8, 10**9)}" for _ in range(i % 3)])
        attrs.append(None if i % 6 == 0 else [("src", r.choice(["leak", "scrape"])), ("v", f"v{i}")])
        scores.append(None if i % 9 == 0 else round(r.random() * 100, 2))
    email_t = pa.struct([("email", pa.string()), ("type", pa.string())])
    return pa.table(
        {
            "id": pa.array(ids, pa.int64()),
            "name": pa.array(names, pa.string()),
            "city": pa.array(cities, pa.string()).dictionary_encode(),
            "note": pa.array(notes, pa.large_string()),
            "emails": pa.array(emails, pa.list_(email_t)),
            "phones": pa.array(phones, pa.list_(pa.string())),
            "attrs": pa.array(attrs, pa.map_(pa.string(), pa.string())),
            "score": pa.array(scores, pa.float64()),
        }
    )


def other(n: int, seed: int) -> pa.Table:
    """Fewer columns, one of its own, same types for the shared ones."""
    r = random.Random(seed)
    return pa.table(
        {
            "id": pa.array([9000 + i for i in range(n)], pa.int64()),
            "name": pa.array([f"{r.choice(FIRST)} {r.randrange(1000)}" for _ in range(n)], pa.string()),
            "source": pa.array([r.choice(["forum", "shop gmail.com dump"]) for _ in range(n)], pa.string()),
        }
    )


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    pq.write_table(people(2000, 1, 1000), OUT / "people_1.parquet", row_group_size=700)
    pq.write_table(people(1500, 2, 5000), OUT / "people_2.parquet", row_group_size=400)
    pq.write_table(other(600, 3), OUT / "people_10.parquet", row_group_size=250)
    (OUT / "notes.txt").write_text("not a Parquet file: gmail.com\n", encoding="utf-8")
    for p in sorted(OUT.iterdir()):
        print(f"{p.name}: {p.stat().st_size:,} bytes")


if __name__ == "__main__":
    main()
