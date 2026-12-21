#!/usr/bin/env python3
"""Records what the Python drafts say about the M1 fixtures, for the parity test
(crates/sheen-cli/tests/parity_m1.rs).

Runs `parquet_guru.py analyze --json` and `parquet_guru.py to-utf8` on every fixture, and
`Show-Head.ps1` (PowerShell 7) on the Unicode ones. Writes tests/fixtures/m1/parity.json and
the to-utf8 outputs to tests/fixtures/m1/expected/. Run locally only; the results are
committed. The drafts live outside this repository:

    python tests/gen/parity_m1.py C:/stt/osint/scripts
"""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
from pathlib import Path

FIX = Path(__file__).resolve().parents[1] / "fixtures" / "m1"
# Show-Head shows 8-bit text in the machine's code page, and broken UTF-8 as cp1252: skip those.
SHOW_HEAD_SKIP = {"cp1251.csv", "koi8r.csv", "cp866.csv", "utf8_broken.csv", "utf8.csv.gz"}


def main() -> None:
    scripts = Path(sys.argv[1] if len(sys.argv) > 1 else "C:/stt/osint/scripts")
    guru = scripts / "parquet_guru.py"
    show_head = scripts / "Show-Head.ps1"
    exp = FIX / "expected"
    shutil.rmtree(exp, ignore_errors=True)
    exp.mkdir()
    out: dict = {}
    for f in sorted(p for p in FIX.iterdir() if p.is_file() and p.name != "parity.json"):
        r = subprocess.run([sys.executable, str(guru), "analyze", "--json", str(f)],
                           capture_output=True, text=True, encoding="utf-8")
        if r.returncode != 0:
            # The draft's csv.Sniffer fails on some inputs (e.g. a preamble before the header).
            entry = {"python_error": r.stderr.strip().splitlines()[-1]}
        else:
            rep = json.loads(r.stdout)
            e = rep["encoding"]
            entry = {"kind": rep["kind"], "codec": e["codec"], "bom": e["bom"],
                     "invalid_sequences": e["invalid_sequences"],
                     "first_invalid_offset": e["first_invalid_offset"], "line_endings": e["line_endings"]}
        target = exp / (f.name + ".utf8")
        subprocess.run([sys.executable, str(guru), "to-utf8", str(f), "-o", str(target)],
                       capture_output=True, check=True)
        entry["to_utf8"] = target.name
        if f.name not in SHOW_HEAD_SKIP:
            r = subprocess.run(["pwsh", "-NoProfile", "-File", str(show_head), "-Path", str(f), "-Lines", "5"],
                               capture_output=True, text=True, encoding="utf-8", check=True)
            lines = [ln for ln in r.stdout.splitlines() if len(ln) > 5 and ln[4] == ":" and ln[:4].strip().isdigit()]
            entry["show_head"] = [ln[6:] for ln in lines]
            enc = next((ln.split(":", 1)[1].strip() for ln in r.stdout.splitlines() if ln.startswith("Encoding")), "")
            entry["show_head_encoding"] = enc
        out[f.name] = entry
    (FIX / "parity.json").write_text(json.dumps(out, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"{len(out)} fixtures recorded")


if __name__ == "__main__":
    main()
