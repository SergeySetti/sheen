#!/usr/bin/env python3
"""Writes one very dirty text file for manual tests (docs/LOCAL_TESTS.md), and next to it
NAME.json, which says what is in it and on which lines.

windows-1251, `|` between three columns, a banner, junk lines, blank lines, NUL bytes, rows
with too many and too few fields, stray quotes. All values are made up. Never commit the output:

    python tests/gen/gen_dirty.py data/dirty.txt 10G
"""

from __future__ import annotations

import json
import random
import sys
from pathlib import Path

BANNER = """\
#################################################
##   ~~ made up by gen_dirty.py ~~   ##
#################################################
Джерело: https://example.com/files?id=42 | дзеркало: example.org
дата: 2024-01-02, рядків: багато; "без гарантій"

"""
HEADER = "Ім'я|Телефон|Примітка"
JUNK = ["=== частина 2 ===", "-----", "https://example.com/next", "ERROR 1045 (28000): нема доступу",
        "продовження нижче..."]
FIRST = ["Зоряна", "Остап", "Мирослава", "Іван", "Любомир", "Ольга", "Тарас", "Єва"]
LAST = ["Коваль", "Мельник", "Бондар", "Гончар", "Шевчук", "Ткач", "Ґудзь"]
NOTES = ["постійний клієнт", "передзвонити у вівторок", "", "м. Київ, вул. Тестова, 1", "№ 15 – склад",
         "user{}@example.com", "знижка 5%; картка {}", "O.K."]

# kind -> (row, the fields a careful reader gets, or None: not a row of three fields)
SPECIAL = {
    "nul": [("Нуль\0Байт|+000111|a\0b", ["Нуль\0Байт", "+000111", "a\0b"]),
            ("Нуль Кінець|+000112|\0\0\0", ["Нуль Кінець", "+000112", "\0\0\0"])],
    "missing": [("Мало Полів|+000121", None), ("Одне Поле", None)],
    "extra": [("Багато Полів|+000131|примітка|зайве", None), ("Багато Полів|+000132|a|b|c|d", None)],
    "pipe": [("Труба Усередині|+000141|ліворуч | праворуч", None)],
    "quote": [('Лапка Усередині|+000151|кафе "Ромашка" біля парку',
               ["Лапка Усередині", "+000151", 'кафе "Ромашка" біля парку']),
              ('Лапка Одна|+000152|монітор 24" чорний', ["Лапка Одна", "+000152", 'монітор 24" чорний']),
              ("О'Лапка|+000153|м'яч і 'слово", ["О'Лапка", "+000153", "м'яч і 'слово"]),
              ('Лапка Перша|+000154|"Ромашка" кафе', ["Лапка Перша", "+000154", '"Ромашка" кафе']),
              ('Лапка Незакрита|+000155|"Ромашка і далі', ["Лапка Незакрита", "+000155", '"Ромашка і далі']),
              ('Лапки Правильні|+000156|"a | b"', ["Лапки Правильні", "+000156", "a | b"])],
    "blank": [("", None)],
}


def main() -> None:
    out, size = Path(sys.argv[1]), sys.argv[2].upper()
    size = int(float(size.rstrip("GM")) * {"G": 1 << 30, "M": 1 << 20}[size[-1]])
    r = random.Random(7)

    # Ready blocks of rows, written in random order: fast, and still counted exactly.
    blocks = []
    for _ in range(24):
        rows = []
        for _ in range(8000):
            note = r.choice(NOTES).format(r.randrange(10**5))
            rows.append(f"{r.choice(FIRST)} {r.choice(LAST)}|+000{r.randrange(10**9):09}|{note}\n")
        text = "".join(rows)
        blocks.append((text.encode("cp1251"), len(rows), text.count("Ґудзь"), text.count("user77")))

    total = max(40, size // len(blocks[0][0]))
    special = [(k, row, want) for k, v in SPECIAL.items() for row, want in v for _ in range(3)]
    special += [("junk", j, None) for j in JUNK]
    places: dict[int, list] = {}
    for s in special:
        places.setdefault(r.randrange(1, total), []).append(s)

    m = {"rows": 0, "gudz": 0, "user77": 0, "header_line": BANNER.count("\n") + 1, "special": []}
    line = 1
    with open(out, "wb", buffering=8 << 20) as f:
        f.write((BANNER + HEADER + "\n").encode("cp1251"))
        line += BANNER.count("\n") + 1
        for i in range(total):
            for kind, row, want in places.get(i, []):
                f.write((row + "\n").encode("cp1251"))
                m["special"].append({"kind": kind, "line": line, "raw": row, "want": want})
                line += 1
            b, rows, gudz, user = r.choice(blocks)
            f.write(b)
            line += rows
            m["rows"] += rows
            m["gudz"] += gudz
            m["user77"] += user
    m["lines"] = line - 1
    m["bytes"] = out.stat().st_size
    out.with_suffix(".json").write_text(json.dumps(m, ensure_ascii=False, indent=1), encoding="utf-8")
    print({k: v for k, v in m.items() if k != "special"}, len(m["special"]), "special lines")


if __name__ == "__main__":
    main()
