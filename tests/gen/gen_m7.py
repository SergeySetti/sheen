#!/usr/bin/env python3
"""Writes the M7 fixtures (archives and torrents) to tests/fixtures/m7/.

All values are made up. The files are small and committed, so CI needs no Python: run this
only to change the fixtures, then run parity_m7.py. Needs Python 3.14 (zstd in zipfile).

    python tests/gen/gen_m7.py
"""

from __future__ import annotations

import gzip
import hashlib
import io
import random
import tarfile
import zipfile
from compression import zstd
from pathlib import Path

OUT = Path(__file__).resolve().parents[1] / "fixtures" / "m7"
WHEN = (2024, 1, 2, 3, 4, 6)


def people(seed: int, n: int, eol: str = "\n") -> str:
    r = random.Random(seed)
    names = ["Олена Коваль", "Ivan Petrov", "Maria Nowak", "Дмитро Бондар", "Jürgen Weiß"]
    mail = ["gmail.com", "ukr.net", "i.ua"]
    rows = [f"{i},{r.choice(names)},user{r.randrange(1000)}@{r.choice(mail)}" for i in range(n)]
    return eol.join(["id,name,email", *rows]) + eol


# Read by the parity test: UTF-8, as the draft expects.
PLAIN = {
    "data/1.txt": people(1, 60),
    "data/2.txt": people(2, 60, "\r\n"),
    "data/10.txt": people(3, 60).rstrip("\n"),
    "other/1.txt": people(4, 5),
    "empty.txt": "",
    "notes.csv": people(5, 20),
}


def add(z: zipfile.ZipFile, name: str, data: bytes | str, method: int) -> None:
    i = zipfile.ZipInfo(name, WHEN)
    i.compress_type = method
    i.external_attr = 0o644 << 16
    z.writestr(i, data)


def make_tar(files: dict[str, bytes]) -> bytes:
    b = io.BytesIO()
    with tarfile.open(fileobj=b, mode="w", format=tarfile.PAX_FORMAT) as t:
        d = tarfile.TarInfo("data")
        d.type = tarfile.DIRTYPE
        t.addfile(d)
        for name, data in files.items():
            i = tarfile.TarInfo(name)
            i.size, i.mtime = len(data), 1704164646
            t.addfile(i, io.BytesIO(data))
    return b.getvalue()


def patch_flag(raw: bytes, bit: int) -> bytes:
    """Sets a general-purpose flag in every header (to mark the members encrypted)."""
    b = bytearray(raw)
    for sig, off in ((b"PK\x03\x04", 6), (b"PK\x01\x02", 8)):
        at = b.find(sig)
        while at >= 0:
            b[at + off] |= bit
            at = b.find(sig, at + 4)
    return bytes(b)


def benc(v) -> bytes:
    if isinstance(v, int):
        return b"i%de" % v
    if isinstance(v, str):
        v = v.encode()
    if isinstance(v, bytes):
        return b"%d:%s" % (len(v), v)
    if isinstance(v, list):
        return b"l" + b"".join(map(benc, v)) + b"e"
    items = sorted((k.encode() if isinstance(k, str) else k, x) for k, x in v.items())
    return b"d" + b"".join(benc(k) + benc(x) for k, x in items) + b"e"


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    data = {k: v.encode() for k, v in PLAIN.items()}
    with zipfile.ZipFile(OUT / "plain.zip", "w") as z:
        for k, v in data.items():
            add(z, k, v, zipfile.ZIP_DEFLATED)
    tar = make_tar(data)
    (OUT / "plain.tar").write_bytes(tar)
    (OUT / "plain.tar.gz").write_bytes(gzip.compress(tar, mtime=0))
    (OUT / "plain.tar.zst").write_bytes(zstd.compress(tar))

    # Every way to pack a member, encodings, and names that try to leave the folder.
    text = "id;name\n1;Олена Коваль\n2;Иван Петров\n"
    inner = io.BytesIO()
    with zipfile.ZipFile(inner, "w") as z:
        add(z, "deep.txt", "Олена\n", zipfile.ZIP_STORED)
    with zipfile.ZipFile(OUT / "mixed.zip", "w") as z:
        add(z, "stored.csv", text, zipfile.ZIP_STORED)
        add(z, "bzip2.csv", text, zipfile.ZIP_BZIP2)
        add(z, "zstd.csv", text, zipfile.ZIP_ZSTANDARD)
        add(z, "lzma.csv", text, zipfile.ZIP_LZMA)
        add(z, "cp1251.csv", (text * 20).encode("cp1251"), zipfile.ZIP_DEFLATED)
        add(z, "utf16.csv", text.encode("utf-16"), zipfile.ZIP_DEFLATED)
        add(z, "inner.csv.gz", gzip.compress(text.encode(), mtime=0), zipfile.ZIP_STORED)
        add(z, "table.parquet", b"PAR1" + b"\0" * 64 + b"PAR1", zipfile.ZIP_STORED)
        add(z, "nested.zip", inner.getvalue(), zipfile.ZIP_STORED)
        add(z, "../../evil.csv", text, zipfile.ZIP_DEFLATED)
        add(z, "дані/люди.csv", text, zipfile.ZIP_DEFLATED)
    b = io.BytesIO()
    with zipfile.ZipFile(b, "w") as z:
        add(z, "secret.txt", "Олена\n", zipfile.ZIP_STORED)
    (OUT / "encrypted.zip").write_bytes(patch_flag(b.getvalue(), 1))
    # One wrong byte in the data: the checksum must catch it.
    (OUT / "damaged.zip").write_bytes(b.getvalue().replace("Олена".encode(), "Олема".encode(), 1))

    h = lambda n: hashlib.sha1(b"%d" % n).digest()
    v1 = {
        "announce": "http://tracker.example/announce",
        "announce-list": [["http://tracker.example/announce"], ["udp://tracker.example:80"]],
        "info": {
            "name": "Набір, \"даних\"", "piece length": 16384, "pieces": h(1) + h(2),
            "files": [
                {"length": 1536, "path": ["docs", "read me.txt"]},
                {"length": 14848, "path": [".pad", "14848"], "attr": "p"},
                {"length": 5 << 30, "path": ["дані.csv"]},
                {"length": 7, "path": ["bad"], "path.utf-8": ["добре.txt"]},
            ],
        },
    }
    leaf = lambda n: {"": {"length": n, "pieces root": hashlib.sha256(b"%d" % n).digest()}}
    single = {"info": {"name": "one.iso", "length": 700, "piece length": 16384, "pieces": h(3)}}
    v2 = {"info": {"name": "set", "meta version": 2, "piece length": 16384,
                   "file tree": {"a.txt": leaf(10), "dir": {"b.txt": leaf(2048)}}}}
    v2_single = {"info": {"name": "solo.bin", "meta version": 2, "piece length": 16384,
                          "file tree": {"solo.bin": leaf(99)}}}
    hybrid = {"info": {**v2["info"], "pieces": h(4),
                       "files": [{"length": 10, "path": ["a.txt"]},
                                 {"length": 16374, "path": [".pad", "16374"], "attr": "p"},
                                 {"length": 2048, "path": ["dir", "b.txt"]}]}}
    cp1251 = {"encoding": "windows-1251",
              "info": {"name": "Архив".encode("cp1251"), "piece length": 16384, "pieces": h(5),
                       "files": [{"length": 1, "path": ["файл.txt".encode("cp1251")]}]}}
    for name, t in {"v1": v1, "single": single, "v2": v2, "v2_single": v2_single,
                    "hybrid": hybrid, "cp1251": cp1251}.items():
        (OUT / f"{name}.torrent").write_bytes(benc(t))
    (OUT / "broken.torrent").write_bytes(benc(v1)[:200])


if __name__ == "__main__":
    main()
