#!/usr/bin/env python3
"""Records what mysqldump_person_to_sqlite.py makes of person.sql, for crates/sheen-cli/tests/m8.rs.

Writes tests/fixtures/m8/parity.json. Run locally only; the result is committed. The draft
lives outside this repository:

    python tests/gen/parity_m8.py C:/stt/osint
"""

from __future__ import annotations

import json
import os
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

FIX = Path(__file__).resolve().parents[1] / "fixtures" / "m8"


def main() -> None:
    root = Path(sys.argv[1] if len(sys.argv) > 1 else "C:/stt/osint")
    with tempfile.TemporaryDirectory() as tmp:
        db = Path(tmp) / "p.db"
        subprocess.run([sys.executable, str(root / "scripts" / "mysqldump_person_to_sqlite.py"),
                        str(FIX / "person.sql"), "-o", str(db), "-q"], check=True,
                       env={**os.environ, "PYTHONUTF8": "1"})
        conn = sqlite3.connect(db)
        rows = conn.execute("SELECT * FROM person ORDER BY rowid").fetchall()
        conn.close()
    text = json.dumps({"person": rows}, ensure_ascii=False).replace("], [", "],\n[")
    (FIX / "parity.json").write_bytes((text + "\n").encode())
    print(len(rows), "rows")


if __name__ == "__main__":
    main()
