# sheen: implementation plan

Status: draft, 2026-12-16. Source material: the Python drafts in `C:\stt\osint\scripts`. The
target interface is in [README.md](../README.md).

## 1. Decisions

### License: `MIT OR Apache-2.0` (dual)

This is the Rust ecosystem default: `clap`, `serde`, `rayon`, `regex` and most of the stack use it.

- **Inbound (what we can depend on):** a permissive license puts no limits on what we depend on.
  MIT, Apache-2.0, BSD, ISC, Zlib, Unicode-3.0, Unlicense, MPL-2.0 and public domain (SQLite) can
  all be bundled into a binary under either license.
- **Outbound (who can depend on us):** anyone can use our crates, including proprietary projects,
  Apache-2.0 projects, and GPLv2 projects. GPLv2 is the reason to offer MIT as well, because
  Apache-2.0 alone is incompatible with GPLv2. Apache-2.0 adds an explicit patent grant for those
  who want it.
- **What we avoid in dependencies:** GPL, LGPL (static linking makes it awkward), AGPL, SSPL, and
  "non-commercial" licenses. `cargo-deny` enforces this in CI with an allowlist in `deny.toml`.
  Include `Unicode-3.0` (pulled in by `url`/`idna`) and `BSD-3-Clause` (`encoding_rs` data) in the
  allowlist from day one, otherwise the first CI run fails.

Files: `LICENSE-MIT`, `LICENSE-APACHE`, `license = "MIT OR Apache-2.0"` in every `Cargo.toml`.

### DuckDB: allowed, and optional

DuckDB is MIT-licensed, and so is the Rust crate `duckdb` (duckdb-rs). MIT is compatible with
every license above, including our dual license, and with proprietary code. So the license is not
a problem, and the question is not a silly one. The real question is engineering cost:

| For linking DuckDB | Against linking DuckDB by default |
|---|---|
| A real SQL engine: `sheen sql "select ..."` over Parquet, CSV and JSON | `bundled` compiles DuckDB's C++ source: several extra minutes per clean build, on every CI OS |
| Its CSV sniffer and JSON reader are very good | The binary grows by tens of MB |
| `sheet --run` could run the generated SQL in place | `duckdb-rs` pins its own `arrow` version; if it differs from ours, there are two copies of arrow and batches can't pass between them without IPC |
| | Extensions (`httpfs`, `spatial`) download at runtime, which goes against "one binary, works offline" |

**Recommendation:**

1. Core `sheen` does not link DuckDB. Everything in the README works with arrow-rs alone.
2. `sheet` only *generates* DuckDB SQL text. That needs no dependency.
3. `sheet --run` runs the sheet with a `duckdb` executable if one is on `PATH`. No linking needed.
4. If an embedded SQL engine is wanted later, add it as a cargo feature `duckdb` (off by default)
   with a `sheen sql` command, and pin `arrow` to the version `duckdb-rs` uses. Pure-Rust
   alternatives to weigh then: DataFusion (Apache-2.0, same arrow-rs, no C++) or Polars (MIT).

### CLI flag style: GNU (`--silent`), not single-dash long flags

`clap` reads `-silent` as six short flags. Single-dash long flags would fight the parser and the
habits of Rust CLI users. The README now uses `--silent`, `--jsonl`/`-j`, `--stats`, `--regex`,
and so on.

### Scope: which drafts become sheen

| Draft | Becomes | Notes |
|---|---|---|
| `parquet_guru.py` | `analyze`, `schema`, `sheet`, `fix-utf8`, `history`, `@N` | Port the footer reader, path normalizer, encoding scan, CSV sniffer and sheet generator. Parquet footers via the `parquet` crate instead of a hand-written Thrift reader. |
| `Show-Head.ps1` | `analyze` (encoding, EOL), `head` on text files | BOM, UTF-16 without BOM by NUL parity, strict UTF-8 cut at the last newline. |
| `jsonl_to_parquet.py` | `convert -f jsonl` | `--source-key`, partitions by rows / memory, `.gz` input, resume sidecar. Stream `.gz` in memory; no temporary decompressed copy on disk. |
| `process_novapost_records.py` | `convert -f json` | Concatenated (not newline-delimited) JSON objects, nested keys flattened to dotted names (`--flatten`). |
| `pgcopy_to_parquet.py` | `convert -f pgcopy` | `\N`, backslash escapes, `\.` marker, wrong field count to `.rejects`. |
| `sqlite_to_parquet.py` | `convert` from SQLite | Storage-class pass for types, `--all-text`, `--list`, `-t`, `-q`, read-only open, `.part` then rename. |
| `mysqldump_person_to_sqlite.py` | `convert -f mysql` (M8) | Generalize: any table, column names from `CREATE TABLE` when present, multi-row `INSERT`. Writes Parquet directly, no SQLite step. |
| `explore.py` | `head`, `schema`, `search` | Path expansion (dirs, globs on Windows). |
| `linkedin.py` | `search` | Search inside nested `list<struct>` columns, e.g. `-c emails.email`. |
| `search.py` + tutorial | archive inputs + `ls` and `grep` | zip / tar / tgz members listed, searched and converted without unpacking. Per-phase time breakdown becomes `--stats`. |
| `torrent_files_to_csv.py` | `torrent` | v1, v2, hybrid, skip padding files, CSV / JSONL, optional Mongo sink. |
| `top_breaches_dataset_downloader.py` | not now | Network fetchers are a different kind of tool. Possible later as `sheen fetch hibp` behind a feature. |
| `mac_asset_audit.py`, `string_without_string*.py` | out of scope | Not about data dumps. Keep them in the osint repo. |

## 2. Workspace layout

A cargo workspace, so that other projects can depend on single parts (for example only the
Parquet footer reader or the torrent parser) without pulling in the CLI.

```
Cargo.toml                 workspace, shared [workspace.dependencies], lints, profile.release
crates/
  sheen-core/              paths, input expansion, decompression, encoding detection,
                           Source/Sink traits, schema reconcile, progress sidecar, errors
  sheen-formats/           sources: csv, tsv, jsonl, json, pgcopy, sqlite, mysql
                           sinks: parquet, csv, jsonl, mongo (feature)
  sheen-search/            parallel Parquet search, matchers, nested-column access
  sheen-torrent/           bencode parser + torrent file listing (no other sheen deps)
  sheen-cli/               the `sheen` binary: clap, logging, output modes, history, sheet
tests/fixtures/            small sample files for every format and encoding
docs/
```

Crate names on crates.io: `sheen-cli` (binary `sheen`), the rest as listed. Check the names are
free before the first publish.

### Dependencies

All permissive. Each crate is added to `[workspace.dependencies]`, at its latest version, by the
milestone that first uses it (M0 added only `clap`, `anyhow`, `thiserror`, `assert_cmd`,
`predicates`). MSRV is 1.89, set by `rusqlite` 0.44 (arrow-rs 60 needs 1.88); raise it
together with those two.

| Area | Crates | License |
|---|---|---|
| CLI, logging | `clap` (derive), `anyhow`, `thiserror`, `tracing`, `tracing-subscriber`, `indicatif`, `owo-colors` | MIT / Apache |
| Columnar | `arrow`, `parquet` (features `zstd`, `snap`, `lz4`, `flate2`, `arrow`) | Apache-2.0 |
| Parallelism | `rayon`, `crossbeam-channel` | MIT / Apache |
| Encodings | `encoding_rs`, `chardetng`, `simdutf8` | MIT / Apache (+ BSD-3 data) |
| Parsing | `csv-core`/`csv`, `serde_json`, `simd-json` (optional), `memchr` | MIT / Apache / Unlicense |
| Search | `aho-corasick`, `regex`, `memchr` | MIT / Apache / Unlicense |
| Compression | `flate2` (zlib-rs backend), `zstd`, `bzip2`, `liblzma` | MIT / Apache / BSD |
| Archives | `zip`, `tar` | MIT / Apache |
| SQLite | `rusqlite` (feature `bundled`) | MIT; SQLite is public domain |
| Files, paths | `globset`, `walkdir`, `etcetera`, `tempfile`, `fs4` (file locks) | MIT / Apache / Unlicense |
| Config, history | `serde`, `serde_yaml_ng` or `toml` | MIT / Apache |
| Optional | `mongodb` (feature `mongo`, rustls only) | Apache |
| Hashing | `sha1`, `sha2` (torrent info-hash v1 / v2) | MIT / Apache |
| Tests | `assert_cmd`, `predicates`, `insta`, `proptest`, `tempfile` | MIT / Apache |

No OpenSSL anywhere: `mongodb` uses rustls. That avoids the usual Windows and macOS build pain.

## 3. Core design

### Traits

```rust
pub trait Source: Send {
    fn name(&self) -> &'static str;
    /// Arrow schema after inference (may be refined by later batches, see SchemaReconciler).
    fn schema(&mut self) -> Result<SchemaRef>;
    /// Next batch, or None at the end. Bad rows go to the RejectSink, not to an Err.
    fn next_batch(&mut self) -> Result<Option<RecordBatch>>;
    /// Where we are, for the resume sidecar.
    fn position(&self) -> Position;
}

pub trait SourceFactory: Sync {
    fn detect(&self, head: &Sniff) -> Confidence;          // magic bytes + content
    fn open(&self, input: Input, opts: &SourceOpts) -> Result<Box<dyn Source>>;
}

pub trait Sink {
    fn write(&mut self, batch: &RecordBatch) -> Result<()>;
    fn finish(self: Box<Self>) -> Result<Summary>;
}
```

A registry (`sheen-formats::registry()`) lists every `SourceFactory`; `detect` picks the
highest confidence; `-f` overrides.

### Input layer (sheen-core)

1. **Path normalization** (port of `normalize_path`): local, `\\server\share\x`,
   `//server/share/x`, `smb://server/share/x`, `file:///`. On Windows, `smb://` and `//` become UNC.
   On Linux and macOS there is no built-in SMB client, so `smb://host/share/x` gives a clear error
   that names the mount point to use (`/mnt/...`, `/Volumes/share/...`). No SMB client in sheen.
2. **Expansion:** arguments, `-l list.txt`, stdin when it is not a terminal; folders are walked;
   globs are expanded by sheen itself (PowerShell and cmd don't); `--glob` filters; duplicates are
   removed; natural sort (`part_2` before `part_10`).
3. **Containers:** `archive.zip`, `x.tar`, `x.tar.gz`, `x.tgz` expand to members. A member is
   addressed as `archive.zip!/data/1.txt`. Zip members are read by seeking; tar is streamed in one
   pass.
4. **Decompression** by magic bytes, not extension: gzip (including multi-member, as written by
   `pigz`), zstd, bzip2, xz.
5. **Decoding:** sniff the first N MB (default 8): BOM, UTF-16 by NUL parity, UTF-8 validation
   with `simdutf8` (byte offsets of the first K invalid sequences), else `chardetng` guess with a
   confidence. The decoder runs on blocks cut at the last newline (for UTF-16, at a code unit
   boundary). Invalid bytes become U+FFFD, and the count is reported.
6. **Preamble and header detection** for delimited text (CSV, TSV, `;`, `|`), see below. Runs on
   the decoded sample, after step 5, so it works the same inside `.gz` and archive members.

### Preamble and header detection

Dumps often start with junk before the real header: a list of URLs, blank lines, an ASCII-art
banner with a site name or a Telegram link, `#` comments. Example: `docs/test.txt` has 23 such
lines, then a TAB header with 76 columns on line 24, then data. Python's `csv.Sniffer` and most
tools fail here: they take line 1 as the header and produce a one-column table.

The rule that finds the data is **field-count stability**, not the look of the junk:

1. Take the decoded sample (first 1,000 lines or 1 MiB, whichever is smaller). For each candidate
   delimiter (`\t`, `,`, `;`, `|`), count fields per line with a quote-aware scan (`csv-core`).
2. Find the earliest line `L` from which a run of lines share one field count `F ≥ 2`: of the
   40 lines from `L` (or all remaining sample lines, if fewer, but at least 2), at most 25 % may
   deviate. Bad rows exist in real dumps: in `docs/test.txt` about 10 % of the lines are rows
   broken in two by an unquoted line break inside a field (a line with 26 fields followed by one
   with 51, for 76 columns), so a tight limit (5 % of 20, tried first) misses the real header.
   Blank lines inside the run don't count. `analyze` reports such broken rows: two neighbouring
   lines whose field counts add up to `F + 1`.
3. Pick the delimiter whose run starts earliest and is longest; break ties by higher `F`, then by
   the order above. Everything before line `L` is the **preamble**.
4. **Is line `L` a header?** Score it against the rows below: fields non-empty and unique,
   identifier-like (`user_id`, `E-mail`, `Дата`), none parse as number or date while the column
   below does, the line is not repeated later. Score above a threshold: header. Otherwise no
   header, and columns are named `col_1 ... col_F`.
5. **Signals that only help, never decide:** blank lines, lines that start with `#`, `//`, `--`,
   `;`, lines made mostly of `-=+|[]*~_` (banner boxes), lines that are only a URL. They raise the
   confidence that the lines before `L` are a preamble, and they are what `analyze` names in its
   report ("preamble: lines 1–23: 8 URLs, banner, blank").
6. **Single-column files (`F = 1`):** field counts can't separate preamble from data, so only the
   signals in step 5 are used, and only from the top of the file. `analyze` says so.

After the data starts:

- A line equal to the detected header is skipped and counted (concatenated dumps repeat it).
- A line with the wrong field count goes to `.rejects`, as any bad row does. So a banner in the
  middle or at the end of a file never breaks the conversion; the summary reports how many.
- The preamble is kept as provenance: stored in the Parquet key-value metadata as
  `sheen.preamble` (first 64 KiB), and shown by `schema` and `analyze`.
- The byte offset where the data starts is recorded, so resume (see the pipeline) seeks past the
  preamble too. The reader drops the preamble before blocks go to the parse workers, so block
  cutting never sees it.

**Overrides**, for when the guess is wrong (all also accepted by `analyze` to check a guess):
`--skip-lines N` (exact, turns detection off), `--header-line N` (1-based), `--no-header`,
`--comment '#'` (skip lines with this prefix anywhere in the file), `--preamble auto|none`
(default `auto`). The `sheen convert ...` command that `analyze` prints always spells out the
detected `--skip-lines` and `-d`, so a run is reproducible even if the heuristic changes later.

**Related: null tokens.** While profiling columns for step 4, `analyze` also reports tokens that
fill a large part of a column and look like markers (`\N`, `\Z`, `NULL`, `null`, `-`). It suggests
`--null '\Z'` but does not apply it on its own; `\N` is already the default for `pgcopy`.

### Conversion pipeline

```
reader thread ──► block channel ──► rayon parse workers ──► ordered batch channel ──► writer thread
 (I/O, decompress,   (bounded,        (decode + parse to       (reorder by block       (ArrowWriter,
  cut at newline)     backpressure)    arrow builders)          sequence number)        partitions, sidecar)
```

- Block size default 8 MiB; channel capacity bounds memory to about
  `threads × block × 3 + one row group`.
- Rows never cross blocks, because blocks are cut at a record boundary. For CSV with quoted
  newlines, the cut uses a quote-aware scan (`csv-core` state). If a block ends inside quotes,
  the reader carries the tail forward.
- **Schema:** infer from the first batch (or `--infer-rows N`). Later batches go through
  `SchemaReconciler`. Rows already written can't be given a new column later, so the rules are:
  - single file output: types only widen (int → float → string); a column that first appears
    later goes into `_extra` as a JSON string column, so no data is lost and the file stays valid;
  - partitioned output: each new part may carry the wider schema, and the `.progress.json`
    records the union schema.
  - `--all-text` makes everything `Utf8`. That is the default for `pgcopy`, as in the
    draft; `mysql` takes its types from `CREATE TABLE` (§5.7).
- **Rejects:** `<output>.rejects` gets `line_no<TAB>reason<TAB>raw line` for each bad row.
- **Atomic output:** write `NAME.parquet.part`, fsync, rename. Never leave a half file under the
  final name.
- **Partitions:** `--partition-rows N` and/or `--partition-mem 4G`
  (`RecordBatch::get_array_memory_size` of buffered batches). Names `<stem>_<n>.parquet`.
- **Resume:** sidecar `<output>.progress.json` with: command fingerprint (hash of inputs + options
  that change output), list of finished input files, for the current file the record count and, for
  plain uncompressed files, the byte offset; next partition index; rows so far. On restart:
  check the fingerprint, delete `.part` leftovers, seek (plain files) or re-read and skip records
  (compressed, since gzip can't seek). The sidecar is deleted after a clean finish. File lock via
  `fs4` so two runs can't share one sidecar.

### Search (sheen-search)

- Unit of work: (file, row group). Rayon over all of them. Results go to an ordered or unordered
  sink (`--ordered` off by default for speed).
- Read only the needed columns (projection). Default columns: all string columns, plus string
  leaves inside lists and structs (`emails.email`).
- Matchers: one `aho-corasick` automaton for `a|b|c` (with ASCII case folding for `-i`), `regex`
  for `--regex`; `-i` with non-ASCII uses Unicode simple case folding on both sides.
- Match on the raw bytes of the string array's value buffer first (one scan per page), then map
  offsets back to rows. Much faster than per-row calls.
- **Row-group pruning:** min/max statistics can't help a substring search. They help only for
  `--exact` and `--prefix` modes, and bloom filters help `--exact`. So: substring and regex scan
  everything; `--exact`/`--prefix` prune. (The README roadmap item is updated to say this.)
- `-n limit` stops all workers through a shared atomic counter.
- Outputs: table on terminal, CSV, JSONL, Parquet (adds `_file` and `_row` columns).

### Other commands

- `schema`: footer only (`ParquetMetaDataReader` reads the last 8 bytes, then the footer). Works
  fast over SMB. Multiple files: one line each, `--filter`, `-j`.
- `head`: first N rows from the first row group; text files go through the decoding layer.
- `analyze`: per file, a report (format, encoding with confidence and bad-byte offsets, EOL, CSV
  dialect, preamble lines and what they look like, header line, column count), and the exact `sheen convert ...` command to run next.
  Parquet: schema, rows, row groups, codec. SQLite: tables, declared and real types.
- `sheet`: port the section generator (`like`, `regex`, `multi`, ...) using real column names.
  `--copy` (the system's clipboard tool), `-o`, `--run` (needs `duckdb` on PATH).
- `history`: JSON file in the platform data directory, last 40 entries; `@N` is resolved wherever a
  path is accepted.
- `torrent`: own bencode parser (about 150 lines, fuzz-tested), info-hash v1 (SHA-1 of the raw
  `info` bytes) and v2 (SHA-256), files with sizes, magnet link.
- Mongo sink (feature `mongo`): upsert with a unique index, as in the torrent and guru drafts.
  Reads `MONGO_URI` from the environment or `.env`.

### Output modes and logging

- stdout carries results only; logs, banner and progress go to stderr. So piping always works.
- `--silent`: results only. `-j`: JSON Lines results. `--stats`: live progress and, at the end, the
  per-phase time breakdown (read, decompress, decode, parse, write).
- Exit codes: 0 ok, 1 error, 2 finished with rejects (with `--fail-on-rejects`), 3 nothing matched
  (search, like `grep`).

## 4. Cross-platform (Ubuntu, macOS, Windows)

macOS can't be tested locally, so CI does it. GitHub Actions has macOS runners (Apple Silicon);
they are free for public repositories.

**CI matrix** (`.github/workflows/ci.yml`), every push and PR:

| Runner | Targets | Jobs |
|---|---|---|
| `ubuntu-latest` | `x86_64-unknown-linux-gnu` | fmt, clippy `-D warnings`, test, `cargo deny check`, MSRV build |
| `windows-latest` | `x86_64-pc-windows-msvc` | clippy, test |
| `macos-latest` | `aarch64-apple-darwin` | clippy, test |

Release workflow (on tag): a plain matrix (`release.yml`; see [RELEASE.md](RELEASE.md)) for Linux x86_64 (musl, so
one binary runs on any distro), Linux aarch64, Windows x86_64, macOS aarch64 and x86_64. Attach
archives and SHA-256 sums.

**Things that differ by OS, and how sheen handles them:**

- **Paths:** use `Path`/`PathBuf`, never string concatenation. UNC and `\\?\` long paths on
  Windows (`dunce` to show them without the `\\?\` prefix). Tests use `tempfile`, never hardcoded
  `/tmp` or `C:\`.
- **Globs:** sheen expands them itself, since PowerShell and cmd don't.
- **Line endings:** add `.gitattributes` with `tests/fixtures/** -text`, so git never rewrites
  CRLF fixtures, and test both CRLF and LF inputs on every OS.
- **Case sensitivity:** macOS and Windows file systems are usually case-insensitive. Deduplicate
  inputs by canonical path, not by string.
- **Config and data dirs:** `etcetera` with the XDG strategy on all three, so the README's
  `~/.config/sheen/config.yaml` is true everywhere; on Windows `%APPDATA%\sheen`. Document both.
- **Terminal:** `indicatif` and colors work on Windows 10+. Turn colors off when not a TTY or when
  `NO_COLOR` is set.
- **Clipboard:** the system's own tool (PowerShell's `Set-Clipboard`, `pbcopy`, `wl-copy`, `xclip`, `xsel`; see
  §5.5). A failure only warns.
- **C code:** `rusqlite` bundled, `zstd-sys`, `bzip2-sys` need a C compiler. All three runners have
  one. No C++ (a reason to keep DuckDB optional).
- **macOS Gatekeeper:** an unsigned binary downloaded with a browser is quarantined. Options:
  install via a Homebrew tap or `cargo install` (neither quarantines), or document
  `xattr -d com.apple.quarantine sheen`. Signing and notarization need a paid Apple developer
  account; decide before 1.0.
- **Memory mapping:** don't mmap. Files on network shares can change or vanish under a map and
  crash the process. Buffered reads with large blocks are fast enough.

## 5. Milestones

Each milestone ends with green CI on all three OSes.

| # | Milestone | Content | Done when |
|---|---|---|---|
| M0 | Scaffold | Workspace, both license files, `deny.toml`, CI matrix, `.gitattributes`, commit `Cargo.lock` (remove it from `.gitignore`: this is a binary), `rust-toolchain.toml`, MSRV, clap skeleton with all subcommands returning "not implemented" | `sheen --help` builds and tests pass on 3 OSes |
| M1 | Input + encoding | Path normalization, expansion, decompression, sniffing, decoder, `fix-utf8`, `analyze` for text files | Parity with `parquet_guru.py analyze` / `to-utf8` and `Show-Head.ps1` on fixtures (UTF-8, BOM, UTF-16 LE/BE, cp1251, koi8-r, broken bytes) |
| M2 | Parquet read | `schema`, `head`, `analyze` for Parquet and SQLite | Footer-only read verified (byte counter in tests) |
| M3 | Convert, part 1 | Pipeline, Parquet sink, rejects, atomic write; sources csv/tsv (with preamble and header detection), jsonl, pgcopy | Same row counts and values as the Python drafts on fixtures; every preamble fixture detects the right header line; 10 GB generated file converts in bounded memory |
| M4 | Convert, part 2 | json (array and concatenated), `--source-key`, `--flatten`, sqlite source, partitions, resume | Kill-and-rerun test produces identical output to an uninterrupted run |
| M5 | Search | Parallel row-group search, nested columns, outputs, `--exact`/`--prefix` pruning | Faster than the DuckDB `linkedin.py` approach on the same data (benchmark recorded in `docs/`) |
| M6 | Sheet + history | Port of the sheet generator, `history`, `@N`, `--copy`, `--run` | Snapshot tests (`insta`) of sheets for fixture files |
| M7 | Containers + torrent | zip/tar members, `grep` on text/archives, `torrent` | Parity with `search.py` and `torrent_files_to_csv.py` |
| M8 | Extras | `mysql` source, Mongo sink, config file, `indicatif` progress bars (instead of the hand-written status line in `ui.rs`) | — |
| M9 | Release | `cargo-dist`, crates.io publish, Homebrew tap, README install section | Binaries for 5 targets on the Releases page |

### 5.1 Between milestones additions

* [x] sheen head - First N rows not only for Parquet, but also for text files (CSV, TSV, JSONL, JSON, pgcopy, SQLite).
* [x] Heuristics for workarounds if input containing comments in first N lines. Not a separate command, but a subroutine on header detection and automatic fix/inform. Usually it is a CSV file with a banner
* [x] After M8 create our own gifs similar to https://github.com/console-rs/indicatif and add them to the README. The gifs should show our original progress bar and the stats output. Don't use any real breach data in the gifs. Use generated data instead. (`docs/gifs/record.py` records them; run it again when the output changes.)

### 5.2 M3 notes

Done when, as measured on 2026-12-21 (Windows, 24 threads, release build):

- Parity: `crates/sheen-cli/tests/m3.rs` compares every value with `pgcopy_to_parquet.py`,
  `jsonl_to_parquet.py` and DuckDB `read_csv` (the reader `parquet_guru.py` prints its
  command for) on `tests/fixtures/m3` (`tests/gen/gen_m3.py`, `tests/gen/parity_m3.py`).
- Every preamble fixture finds its header line (`manifest.json` says which).
- 10 GB of CSV (gzipped, 87.3 M rows) converts in 41.5 s with a peak working set of 594 MiB;
  2 GB peaks at 578 MiB. Memory follows the worker count, not the file size. The test is
  `big_file_converts_in_bounded_memory` (ignored by default; the nightly workflow runs it).

Choices made on the way:

- CSV parsing is our own (`convert/csv.rs`), not `csv-core`, so the block cutter and the
  parser share one quote state machine. Dialect detection counts fields per record, not per
  line, so quoted line breaks don't hide the header.
- Types for CSV come from the first `--infer-rows` rows (default: `--batch`): `Int64` (no
  leading zeros, no `+`, so codes and phone numbers stay text), `Float64`, `Boolean`, else
  `Utf8`. Empty fields are NULL, as in DuckDB. A later value that doesn't fit sends its row
  to `.rejects`; `--all-text` keeps everything. `pgcopy` is always text.
- JSON Lines: top-level keys are columns; nested objects and arrays are kept as JSON text
  (`--flatten` comes with M4). `_extra` is always present and NULL unless a value didn't fit.
  MongoDB Extended JSON wrappers are unwrapped as in the draft.
- Several inputs with `-o FILE` go into one file if they share their columns; `-o DIR/`
  writes one file per input.

### 5.3 M4 notes

Done when, as measured on 2026-12-21: `crates/sheen-cli/tests/m4.rs`
(`kill_and_rerun_gives_identical_output`) stops runs of CSV (quoted line breaks, bad rows,
a preamble), a flattened JSON array (parts by memory) and a SQLite table at several parts
(an abort hook, `SHEEN_TEST_ABORT_AFTER_PARTS`, dies like a killed process in the middle of
the next part), resumes them on another thread count, and compares every part and the
rejects file byte for byte with an uninterrupted run. `real_kill_then_resume_...` does the
same with a real kill, wherever it lands. Parity: JSON arrays, concatenated JSON and JSON
Lines match `jsonl_to_parquet.py`; `--source-key _source --flatten` matches pandas
`json_normalize`; SQLite matches `sqlite_to_parquet.py` (`tests/gen/gen_m4.py`,
`tests/gen/parity_m4.py`).

Choices made on the way:

- The writer regroups rows so each row group is written as one batch of exactly `--batch`
  rows (the last of a part may be smaller). Files then depend only on the rows, not on where
  blocks were cut, which is what makes a resumed run byte-identical.
- Parts: `--partition-rows N` cuts at exactly N rows; `--partition-mem SIZE` ends a part
  after the row group that brings its Arrow size to SIZE. Names `NAME_0.parquet`, ...
- The sidecar `NAME.parquet.progress.json` is written after each finished part: a hash of
  the inputs (path, size, mtime) and of the options that change the output, the schema, the
  next part, rows so far, the input and line (records for JSON and SQLite) to read from, and
  how many bytes of the rejects file belong to the finished parts. `--resume` truncates the
  rejects file to that, removes later parts and `.part` leftovers, reuses the schema, and
  re-reads from that place. Resume re-reads and skips lines even for plain files rather than
  seeking, since the decoded text and the bytes on disk don't line up for every encoding;
  skipping runs at decode speed. Two partitioned runs can't share an output: `NAME.parquet.lock` (a file
  lock, `std::fs::File::try_lock`). The summary counters for repeated headers and comment
  lines may undercount after a resume (they are kept per block, not per line).
- JSON: the reader rewrites a top-level array, or values written one after another, to one
  record per line, and the JSON Lines parser does the rest. Rejects name the line the record
  starts on. `--flatten` turns nested objects into `a.b.c` columns; arrays, empty objects and
  MongoDB wrappers stay one value.
- SQLite: one counting pass picks a type that fits every stored value, as the draft does
  (`--all-text` skips it). Blobs are `Binary`; blobs in a text column that aren't UTF-8 are
  `\x<hex>`. No `-o`: `<db>_parquet/<table>.parquet`. Views only with `--table`.

## 6. Testing

- **Fixtures:** small files for every format × encoding × line ending, plus broken ones (bad
  bytes, wrong field counts, truncated gzip, unclosed quotes). Preamble fixtures: URL list +
  banner + TAB header (shaped like `docs/test.txt`, with made-up values, not the real rows), `#`
  comments, a banner line that contains the delimiter, no header at all, a repeated header in
  the middle, a trailing banner, a single-column file. Generated by a script in
  `tests/gen/`, committed (small) so CI doesn't need Python.
- **Parity:** for M1–M7, run the Python draft and sheen on the same fixture and compare outputs
  (row counts, values, schemas). Run locally only; the expected outputs are committed.
- **Property tests (`proptest`):** pgcopy escaping round-trip, MySQL tuple tokenizer, bencode,
  block cutting never splits a record, decoder never panics on random bytes, random junk lines
  prepended to a valid CSV never change the detected header line or delimiter.
- **Fuzzing (`cargo-fuzz`, Linux only):** bencode, MySQL tokenizer, CSV block cutter.
- **Large-file test:** generate ~10 GB, check peak RSS stays under a limit. Run nightly, not on
  every push.
- **CLI tests:** `assert_cmd` for exit codes, stdout vs stderr, `--silent`, `-j`.

## 7. Risks

| Risk | Mitigation |
|---|---|
| arrow-rs releases a breaking version every few months | Pin in `[workspace.dependencies]`; upgrade in one PR |
| JSON with drifting types across hundreds of GB | `_extra` column and widening rules; `--all-text` as escape hatch; report schema changes in the summary |
| Resume of compressed input is a re-read, which is slow | Report it; recommend `--partition-rows` so less work is lost |
| Encoding guesses are wrong on short or mixed samples | Show the confidence; `--from` overrides; `analyze --full` scans all bytes |
| Preamble heuristic picks the wrong line (e.g. a banner of 20+ lines with commas) | Run length and type profile, not one signal; `analyze` shows the guess and its reasons; `--skip-lines`/`--header-line` override; the printed command pins the guess |
| No local macOS | CI on macOS runners for every PR; release builds made there too |

### 5.4 M5 notes

Done when, as measured on 2026-12-21: `sheen search` finds an address in a
`list<struct<email, type>>` column of 20 M rows (20 DuckDB-written files) in 0.33 s, against
0.81 s for the `linkedin.py` loop and 0.47 s for the same predicate in one DuckDB query; a
substring takes 0.42 s against 0.86 s and 0.49 s. Details and other numbers are in
[BENCHMARKS.md](BENCHMARKS.md) (`tests/gen/bench_m5.py`). Parity: `crates/sheen-cli/tests/m5.rs`
compares the rows of 19 queries (substring, OR, `-i` with ASCII and Cyrillic, `--exact`,
`--prefix`, `--regex`, nested lists, list<struct>, maps, a number column) with DuckDB on
`tests/fixtures/m5` (`tests/gen/gen_m5.py`, `tests/gen/parity_m5.py`), on 1 and 5 threads,
ordered and not.

Choices made on the way:

- A unit (file, row group) is read twice: first only the searched leaves (a Parquet leaf
  projection, so `emails.email` doesn't read `emails.type`), then every column of just the
  matching rows (a row selection). When the searched columns are all the columns, the first
  read is filtered instead. A map is always read whole: the Parquet reader can't project one
  of its leaves.
- Substring search scans each array's whole value buffer once (Aho-Corasick, or a regex of
  escaped terms for `-i` with non-ASCII terms) and maps matches to values through the
  offsets; a match that runs across two values is checked against its first value alone.
  `--regex` runs per value, so `^` and `$` anchor to the value. `--exact` and `--prefix`
  compare per value.
- `-i` is ASCII case folding for ASCII terms and Unicode simple case folding otherwise.
  Statistics are in byte order, so pruning only works without `-i`.
- Default columns: every text leaf, nested ones included (strings, large strings, string
  views, dictionaries of strings). `-c NAME` takes the leaves at or below `NAME`; a number,
  date or boolean column named with `-c` is searched as its text. A file without any of the
  `-c` columns is skipped with a note, not an error; with none having them it is an error.
- Pruning: a row group is skipped only if no searched leaf can hold a match: its min/max
  (only with a type-defined unsigned column order and non-deprecated statistics) or, for
  `--exact`, its bloom filter rules out every term. Columns searched as cast text never
  prune.
- Results are unordered by default (row groups as they finish; rows in order inside one).
  `--ordered` delivers them in file and row order; workers then stay within
  `2 × threads + 2` units of the next one to deliver, so waiting results stay bounded. `-n`
  stops the workers once enough rows are delivered.
- Every output has `_file` (as shown to the user) and `_row` (0-based, DuckDB's
  `file_row_number`) first, then the union of the files' columns in order of first
  appearance. CSV and the terminal table show nested values as JSON. Parquet keeps the
  types and refuses files whose shared columns differ in type (the message says to use CSV
  or JSON Lines). Output files are written as `.part` and renamed.
- Files in folders that are not Parquet are skipped quietly (with a count); one named on
  the command line is an error. Exit codes: 0 with matches, 3 with none, 1 if any file
  failed.

### 5.5 M6 notes

Done when, as measured on 2026-12-22: `crates/sheen-cli/tests/m6.rs` holds `insta` snapshots of
the sheets of two M5 fixtures and of a file whose name and columns need every kind of quoting.
`every_query_runs_in_duckdb` (ignored by default, needs `duckdb` on PATH) runs every query of
all three sheets in DuckDB 1.5.4.

Choices made on the way:

- The sheet is a port of `parquet_guru.py`, with these differences: `[`, `*` and `?` in the
  file name are escaped, since `read_parquet` takes a glob and `x[1].parquet` would read
  `x1.parquet`; whole-word search for non-ASCII terms uses `\pL` and `\pN`, since `\b` in RE2
  knows only ASCII (`\bиван\b` never matches); matching columns by a piece of a name ignores
  case; queries that would leave no column are left out (an error in DuckDB). There is no date
  in the header, so the same file gives the same sheet.
- Column names and paths come from files the user didn't make: they are quoted in SQL, and
  control characters are taken out of comments, so a line break in a name can't start a
  statement.
- `--run` runs `basics` unless `-s` names sections, because a whole sheet scans the file dozens
  of times. Shell and dot commands are left out, `~/.duckdbrc` is not read, and `save` needs
  `--force` to overwrite `found.csv` or `found.parquet`.
- `--copy` uses the system's own tool (PowerShell's `Set-Clipboard`, `pbcopy`, `wl-copy`, `xclip`, `xsel`), not
  `arboard` behind a feature: on X11 and Wayland the program that copied must stay alive to
  serve the text, and sheen exits.
- History: `~/.local/share/sheen/history.json`, on Windows `%APPDATA%\sheen\history.json`, or
  `SHEEN_HISTORY`. Only files named one by one are remembered, not those found in a folder, by
  a glob or in a list. An entry keeps the column and terms of its last sheet, and
  `sheen sheet @N` starts from them. `@N` works for arguments, not in `-l` lists or on stdin.

### 5.6 M7 notes

Done when, as measured on 2026-12-22: `crates/sheen-cli/tests/m7.rs` compares `ls`, `grep`,
`convert` and `torrent` with what `search.py` and `torrent_files_to_csv.py` say about the same
archives and torrents. On 8 members of 750,000 lines (339 MB of text), one search takes 0.17 s
from a zip and 1.0 s from a `.tar.gz`; the draft takes 3.4 s and 14.4 s and finds the same lines.

Choices made on the way:

- A member is an ordinary path, `a.zip!/b.txt`, which `compress::open` understands, so every
  text command works on members and no command has code of its own for archives. A real file
  with such a name wins.
- Zip: the `zip` crate reads the list of members only. Unpacking is ours, over one shared file
  handle, so members are read in parallel. Size and checksum are checked at the end of each.
  Deflate, deflate64, bzip2, zstd, xz and stored are read; LZMA (method 14) and encryption are not.
- Compressed tar can only be read from the start. `grep` streams it once. Other commands open a
  member several times (to detect, then to read), so the current member is kept in an anonymous
  temporary file; members in archive order still take one pass after the one that lists them.
- In folders and globs an archive is known by its extension and then its content, a named file
  by its content alone. Office files and other documents in zip form are not opened, nor are
  archives inside archives.
- Member names are not trusted: output paths drop `..`, drives and characters that Windows
  forbids, so nothing is written outside the output folder.
- `--glob` takes a member by its path, its name, or because it takes the archive itself.
- `grep` prints lines as they are to files and pipes. On a terminal it replaces control
  characters, which could be commands to it, and cuts very long lines around the match. A line
  of over 64 MB is searched in pieces, so memory stays bounded.
- `ls` was not planned: `search.py list` needed a place.
- `torrent` computes the magnet link (the draft asked for it as an option) and adds
  `info_hash_v2`, which hybrid torrents have besides the v1 hash.

### 5.7 M8 notes

As measured on 2026-12-22 (Windows, 24 threads, release build): a generated 2 GB dump (20.6 M
rows) converts in 5.8 s with a peak working set of 599 MiB. `crates/sheen-cli/tests/m8.rs` compares
every value with what `mysqldump_person_to_sqlite.py` makes of the same dump
(`tests/gen/gen_m8.py`, `tests/gen/parity_m8.py`). The MongoDB sink is tested against a real
server in CI.

Choices made on the way:

- MySQL: one pass writes all tables. The reader splits statements and hands whole tuples to the
  workers, one block per table; each table has its own writer. Statements other than `USE`,
  `CREATE TABLE`, `INSERT` and `REPLACE` are stepped over, and so are `DELIMITER` sections, whose
  `INSERT`s are the code of triggers.
- Types come from `CREATE TABLE`, not all text as planned: the dump says what they are.
  `BIGINT UNSIGNED` is `UInt64`; `DECIMAL` of up to 15 digits is `Float64`, a longer one text;
  `ZEROFILL` is text, for the zeros; dates are text, since MySQL allows `0000-00-00`. A value
  that doesn't fit sends its row to `.rejects`; `--all-text` keeps everything.
- `--resume` doesn't work for MySQL dumps: the sidecar describes one output, and here one pass
  writes many.
- Config: values become clap's default values, so the command line wins and both are checked by
  the same rules. Unknown keys are errors.
- Progress bars show only when stderr is a terminal, and for `search` and `grep` only when the
  results go elsewhere.
- MongoDB: the `update` command instead of the driver's bulk write, which needs MongoDB 8. Error
  messages never show the address. `webpki-roots`, which the driver's TLS needs, has a
  permissive data license (CDLA-Permissive-2.0); `deny.toml` allows it for that crate only.

### 5.8 Dirty data notes

`tests/gen/gen_dirty.py` writes one very dirty file (see `docs/LOCAL_TESTS.md`) and a list of what
is in it; `tests/gen/check_dirty.py` compares a conversion with that list. On 2026-12-22 a 10 GB file
(247.2 M rows, windows-1251) came out exactly right, also after a kill and `--resume`. It found
these errors, all fixed:

- A quote that opens a field and never closes swallowed every row up to the next quote. A quote
  now counts as one only if its closing quote ends the field and the lines in between are not
  rows themselves (`quoted_end` in `convert/csv.rs`). `"Acme" ltd` therefore keeps its quotes.
- Junk right below the header made the header part of the preamble, and rows next to it.
- `analyze --full` on a code page took 4.5 minutes for 10 GB; now 1.7.

### 5.9 Release notes (M9)

0.1.0 was released on 2026-12-22: 5 binaries on the Releases page, 5 crates on crates.io, and
`Formula/sheen.rb` in this repository as a Homebrew tap (`formula.yml` installs it in CI).

0.1.1, the same day: the static Linux binaries of 0.1.0 parsed about 50 times slower than they
should with 24 threads, because musl's allocator takes one lock for all of them. They now use
mimalloc. On 400 MB of dirty data `convert` went from 7.4 to 8.0 s down to 2.9 to 3.0 s, and peak
memory from about 1,300 to 850 MiB.

0.2.0, also the same day: Excel workbooks (§5.10), and `cargo binstall sheen-cli`, which downloads the
released program (`binstall.yml` tries it in CI).

0.2.1: `schema` reads MySQL dumps: tables, declared types and row counts.

### 5.10 Excel workbooks

`.xlsx` and `.xlsm`, recognized by what is in the zip file, not by name (`sheen-formats/src/xlsx.rs`,
on top of `calamine`). A sheet is streamed twice: once to find the table, its header and the column
types from every value, once to write. Only the shared strings are in memory.

- One sheet with data goes to `NAME.parquet`; several go to `NAME_parquet/<sheet>.parquet`.
  Hidden sheets are converted too and marked; empty ones are named and skipped.
- The table starts at the first row that is at least 70 % as full as the median of the first 100.
  Whether that row is a header is decided as for CSV, over the columns that have a name.
- Dates and times become ISO 8601 text, as from the other sources; durations `HH:MM:SS`. Error cells
  become NULL and are counted. Formulas give the value that Excel saved.
- Not supported: `.xls`, `.xlsb`, `.ods`, password-protected workbooks (a clear error for `.xls` and
  protected ones), and workbooks inside archives.

Tests: `crates/sheen-cli/tests/xlsx.rs`, with fixtures from `tests/gen/make_xlsx.py` (openpyxl).
