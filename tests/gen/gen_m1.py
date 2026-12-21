#!/usr/bin/env python3
"""Writes the M1 fixtures (encodings, line endings, preambles) to tests/fixtures/m1/.

All values are made up. The files are small and committed, so CI needs no Python:
run this only to change the fixtures, then run parity_m1.py.

    python tests/gen/gen_m1.py
"""

from __future__ import annotations

import gzip
import random
from pathlib import Path

OUT = Path(__file__).resolve().parents[1] / "fixtures" / "m1"

FIRST = ["Олександр", "Марія", "Іван", "Олена", "Дмитро", "Наталія", "Сергій", "Тетяна", "Андрій", "Юлія"]
LAST = ["Шевченко", "Коваленко", "Бондаренко", "Ткаченко", "Кравченко", "Олійник", "Мельник", "Поліщук"]
CITY = ["Київ", "Львів", "Одеса", "Харків", "Дніпро", "Вінниця", "Полтава", "Чернігів"]
# Russian-only letters (no і/ї/є/ґ), so cp1251 and KOI8-R can both encode the text.
FIRST_RU = ["Александр", "Мария", "Иван", "Елена", "Дмитрий", "Наталья", "Сергей", "Татьяна"]
LAST_RU = ["Иванов", "Смирнова", "Кузнецов", "Попова", "Соколов", "Лебедева", "Козлов", "Новикова"]
CITY_RU = ["Москва", "Казань", "Самара", "Пермь", "Тверь", "Омск", "Сочи", "Уфа"]


def rows(n: int, ru: bool = False, seed: int = 1) -> list[list[str]]:
    r = random.Random(seed)
    first, last, city = (FIRST_RU, LAST_RU, CITY_RU) if ru else (FIRST, LAST, CITY)
    out = []
    for i in range(n):
        out.append([str(1000 + i), f"{r.choice(last)} {r.choice(first)}", f"user{i}@mail.test",
                    f"+38050{r.randrange(10**7):07d}", r.choice(city)])
    return out


HEADER = ["user_id", "full_name", "email", "phone", "city"]


def table(rs: list[list[str]], delim: str = ",", header: bool = True, eol: str = "\n") -> str:
    lines = ([delim.join(HEADER)] if header else []) + [delim.join(r) for r in rs]
    return eol.join(lines) + eol


def write(name: str, data: bytes) -> None:
    (OUT / name).write_bytes(data)


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    ua = table(rows(60))
    ru = table(rows(60, ru=True))

    write("ascii.csv", table([["1", "Alice", "a@x.test", "+380501111111", "Kyiv"]] * 30).encode())
    write("utf8.csv", ua.encode())
    write("utf8_crlf.csv", ua.replace("\n", "\r\n").encode())
    write("utf8_bom.csv", b"\xef\xbb\xbf" + ua.encode())
    write("utf16le_bom.csv", b"\xff\xfe" + ua.encode("utf-16-le"))
    write("utf16be_bom.csv", b"\xfe\xff" + ua.encode("utf-16-be"))
    write("utf16le.csv", ua.encode("utf-16-le"))
    write("utf16be.csv", ua.encode("utf-16-be"))
    write("utf32le_bom.csv", ua.encode("utf-32"))  # Python writes the LE BOM
    write("cp1251.csv", ru.encode("cp1251"))
    write("koi8r.csv", ru.encode("koi8_r"))
    write("cp866.csv", ru.encode("cp866"))

    broken = bytearray(ua.encode())
    for pos in (40, 700, 1500):  # a stray byte and two cut-off sequences
        broken[pos:pos] = b"\xff" if pos == 40 else "Ж".encode()[:1]
    write("utf8_broken.csv", bytes(broken))
    write("mixed_eol.txt", b"one\r\ntwo\nthree\rfour\r\n")

    # Junk before a TAB header, shaped like docs/test.txt (made-up values).
    pre = "".join(f"https://leaks{i}.example/dumps/2024\n" for i in range(6))
    pre += "\n\n╔════════════════════════════╗\n║    FRESH  DUMPS  DAILY     ║\n╚════════════════════════════╝\n"
    pre += "t.me/example_channel\n\nDownloaded from our site. Share with friends!\n"
    write("preamble_tab.txt", (pre + table(rows(40), "\t")).replace("\n", "\r\n").encode())
    write("comments.csv", ("# export 2024-01-01\n# source: test\n" + table(rows(30), ";")).encode())
    write("noheader.csv", table(rows(30), header=False).encode())
    write("single_column.txt", ("# emails\n\n" + "".join(f"user{i}@mail.test\n" for i in range(30))).encode())

    write("data.jsonl", "".join(f'{{"id": {i}, "name": "{r[1]}"}}\n' for i, r in enumerate(rows(10))).encode())
    write("data.json", ("[\n" + ",\n".join(f'  {{"id": {i}}}' for i in range(10)) + "\n]\n").encode())
    write("dump.pgcopy", ("".join(f"{r[0]}\t{r[1]}\t\\N\t{r[4]}\n" for r in rows(20)) + "\\.\n").encode())
    write("utf8.csv.gz", gzip.compress(ua.encode(), mtime=0))


if __name__ == "__main__":
    main()
