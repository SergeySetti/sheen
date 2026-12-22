#!/usr/bin/env python3
"""Records the README's gifs: real runs of sheen on generated data.

Every person, address and number is made up. Runs `sheen` in a pseudo-terminal, replays what
it wrote through a terminal emulator at the speed it was written, and draws the screens.
Windows only (ConPTY). Needs a release build and `pip install pillow pyte pywinpty`:

    cargo build --release
    python docs/gifs/record.py WORK_FOLDER [NAME...]

WORK_FOLDER gets the generated data (about 1.5 GB) and is not cleaned up.
"""

from __future__ import annotations

import os
import random
import shlex
import sys
import threading
import time
from pathlib import Path

import pyte
from PIL import Image, ImageColor, ImageDraw, ImageFont
from winpty import PtyProcess

HERE = Path(__file__).resolve().parent
SHEEN = HERE.parents[1] / "target" / "release" / "sheen.exe"
FONT = "C:/Windows/Fonts/CascadiaMono.ttf"
COLS, FPS, PAD, SIZE = 108, 12, 14, 15
BACK, TEXT = "#0d1117", "#d1d7e0"
COLORS = {
    "default": TEXT, "black": "#6e7681", "red": "#ff7b72", "green": "#7ee787", "brown": "#e3b341",
    "blue": "#3d5a80", "magenta": "#d2a8ff", "cyan": "#39c5cf", "white": "#f0f6fc",
}

# name -> (rows on the screen, commands)
GIFS = {
    "convert": (16, ["sheen convert people.csv --stats", "sheen head people.parquet -n 4"]),
    "search": (20, ['sheen grep people.csv "zoryana.*77@" --regex -o hits.csv --stats',
                    'sheen search people.parquet "zoryana.koval7|taras.tkach" -c email -o hits.parquet',
                    "sheen head hits.parquet -n 1"]),
}


def generate(path: Path, size: int) -> None:
    """A CSV in an old code page, with some broken rows in it."""
    r = random.Random(42)
    first = {"Зоряна": "zoryana", "Остап": "ostap", "Мирослава": "myroslava", "Ivan": "ivan",
             "Maria": "maria", "Любомир": "liubomyr", "Olha": "olha", "Тарас": "taras"}
    last = {"Коваль": "koval", "Мельник": "melnyk", "Bondar": "bondar", "Гончар": "honchar",
            "Shevchuk": "shevchuk", "Ткач": "tkach"}
    cities = ["Київ", "Львів", "Одеса", "Харків", "Дніпро", "Полтава"]
    rows = []
    for _ in range(20_000):
        f, l = r.choice(list(first)), r.choice(list(last))
        mail = f"{first[f]}.{last[l]}{r.randrange(1000)}@example.com"
        rows.append(f";{f} {l};{mail};+000{r.randrange(10**9):09};{r.choice(cities)};"
                    f"{r.randrange(10**6) / 100:.2f};20{r.randrange(10, 25)}-0{r.randrange(1, 10)}-"
                    f"{r.randrange(10, 29)}\n")
    n = 0
    with open(path, "wb") as out:
        out.write("id;name;email;phone;city;balance;registered\n".encode())
        while out.tell() < size:
            block = []
            for x in rows:
                n += 1
                block.append(f"{n}{x}")
            if r.random() < 0.02:
                block[7] = f"{n};broken row\n"
            out.write("".join(block).encode("cp1251"))


def record(cmd: str, cwd: Path, rows: int) -> list[tuple[float, str]]:
    """Runs a command; returns what it wrote and when."""
    env = {**os.environ, "PATH": f"{SHEEN.parent};{os.environ['PATH']}",
           "SHEEN_CONFIG": "off", "SHEEN_HISTORY": "off"}
    p = PtyProcess.spawn(shlex.split(cmd), cwd=str(cwd), env=env, dimensions=(rows, COLS))
    start, out = time.perf_counter(), []

    def read() -> None:
        while True:
            try:
                s = p.read(65536)
            except EOFError:
                return
            # ConPTY asks what terminal this is, and waits 3 s for an answer.
            if "\x1b[c" in s:
                p.write("\x1b[?1;0c")
            out.append((time.perf_counter() - start, s))

    t = threading.Thread(target=read, daemon=True)
    t.start()
    p.wait()
    t.join(2)
    if p.exitstatus:
        sys.exit(f"{cmd}: exit code {p.exitstatus}\n{''.join(s for _, s in out)}")
    return out


class Film:
    def __init__(self, rows: int) -> None:
        self.font = ImageFont.truetype(FONT, SIZE)
        self.w = self.font.getlength("M")
        self.h = SIZE + 5
        self.rows = rows
        self.lines: list = []  # finished lines above the running command
        self.frames: list[tuple[Image.Image, int]] = []

    def shoot(self, lines: list, ms: int) -> None:
        im = Image.new("RGB", (round(COLS * self.w) + 2 * PAD, self.rows * self.h + 2 * PAD), BACK)
        d = ImageDraw.Draw(im)
        for y, line in enumerate(lines[-self.rows:]):
            for x, (ch, color) in enumerate(line):
                if ch != " ":
                    d.text((PAD + x * self.w, PAD + y * self.h), ch, fill=color, font=self.font)
        if self.frames and self.frames[-1][0].tobytes() == im.tobytes():
            self.frames[-1] = (im, self.frames[-1][1] + ms)
        else:
            self.frames.append((im, ms))

    def command(self, cmd: str, cwd: Path) -> None:
        prompt = [("$", COLORS["green"]), (" ", TEXT)]
        for i in range(0, len(cmd) + 1, 2):
            self.shoot(self.lines + [prompt + [(c, COLORS["white"]) for c in cmd[:i]]], 60)
        self.lines.append(prompt + [(c, COLORS["white"]) for c in cmd])
        self.shoot(self.lines, 400)
        screen = pyte.Screen(COLS, 60)
        stream = pyte.Stream(screen)
        chunks = record(cmd, cwd, 60)
        end, i, t = chunks[-1][0], 0, 0.0
        while i < len(chunks):
            t += 1 / FPS
            while i < len(chunks) and chunks[i][0] <= t:
                stream.feed(chunks[i][1])
                i += 1
            self.shoot(self.lines + self.read(screen), round(1000 / FPS))
        print(f"{cmd}: {end:.1f} s")
        self.lines += self.read(screen) + [[]]

    @staticmethod
    def read(screen: pyte.Screen) -> list:
        out = []
        for y in range(screen.lines):
            row = [screen.buffer[y][x] for x in range(COLS)]
            out.append([(c.data, COLORS.get(c.fg, TEXT)) for c in row])
        while out and all(c == " " for c, _ in out[-1]):
            out.pop()
        return out

    def save(self, path: Path) -> None:
        # One palette for all frames, or the colors flicker: every color, faded in steps into
        # the background for the edges of the letters.
        back, steps = ImageColor.getrgb(BACK), 10
        colors = [ImageColor.getrgb(c) for c in COLORS.values()]
        flat = [round(b + (c - b) * k / steps) for color in colors for k in range(steps + 1)
                for b, c in zip(back, color)]
        palette = Image.new("P", (1, 1))
        palette.putpalette(flat)
        frames = [f.quantize(palette=palette, dither=Image.Dither.NONE) for f, _ in self.frames]
        frames[0].save(path, save_all=True, append_images=frames[1:], loop=0, optimize=True,
                       duration=[ms for _, ms in self.frames])
        print(f"{path}: {path.stat().st_size / 1024:.0f} KiB, {len(frames)} frames, "
              f"{sum(ms for _, ms in self.frames) / 1000:.0f} s")


def main() -> None:
    work = Path(sys.argv[1])
    work.mkdir(parents=True, exist_ok=True)
    if not (work / "people.csv").exists():
        generate(work / "people.csv", 1_200_000_000)
    for name in sys.argv[2:] or GIFS:
        for old in ("hits.csv", "hits.parquet", *(("people.parquet",) if name == "convert" else ())):
            (work / old).unlink(missing_ok=True)
        rows, commands = GIFS[name]
        film = Film(rows)
        for cmd in commands:
            film.command(cmd, work)
            film.shoot(film.lines + [[("$", COLORS["green"])]], 1500)
        film.shoot(film.lines + [[("$", COLORS["green"])]], 3000)
        film.save(HERE / f"{name}.gif")
        film.frames[len(film.frames) // 2][0].save(work / f"{name}-middle.png")
        film.frames[-1][0].save(work / f"{name}-last.png")


if __name__ == "__main__":
    main()
