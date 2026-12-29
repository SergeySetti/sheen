# sheen

**Put a shine on raw data dumps.** `sheen` is a fast, single-binary CLI written in Rust. It turns messy
data dumps (CSV, TSV, JSON, JSONL, PostgreSQL `COPY`, MySQL dumps, SQLite, Excel, gzipped or not, in
any encoding) into clean Parquet, then lets you inspect and search them.

One tool, many subcommands: pipe-friendly, quiet when asked, JSON when asked, fast by default.

> Status: every command and source works. Before 1.0, options and output may still change between
> versions. Plans and design notes are in [docs/PLAN.md](docs/PLAN.md).

![sheen convert turns a CSV file into Parquet with a live progress bar and, with --stats, the time each phase took](docs/gifs/convert.gif)

![sheen grep and sheen search look through the same data](docs/gifs/search.gif)

The recordings are real runs on generated data ([how](docs/gifs/record.py)).

## Why

OSINT and data work means taking dumps you didn't make and getting answers from them fast. The
dumps are huge (tens to hundreds of GB), often not valid UTF-8, sometimes on a network share,
and they come in many formats. Scripted pipelines tend to break on the first bad byte, run out
of memory, or spill to disk. `sheen` should never lose a row, never need the whole file in memory,
and tell you exactly what it found.

## Principles

- **One binary, no runtime.** No Python, no JVM, no DuckDB install needed.
- **Streaming everywhere.** Memory stays bounded by the batch size, whatever the input size.
- **No row is lost.** Bytes that don't decode become U+FFFD; rows that don't parse go to a
  `*.rejects` file with their line number. The run always ends with a summary.
- **Detect first, then act.** Format, encoding, delimiter and header are sniffed from the content,
  not only from the extension. You can always override them.
- **Resumable.** Long conversions keep a `*.progress.json` sidecar. Run the same command again
  and it continues where it stopped.
- **Pipe-friendly.** Inputs come from arguments, from `-l list.txt`, or from stdin. Results go to
  stdout, logs to stderr. `--silent` prints only results, `-j` prints JSON Lines, and `--stats`
  shows live progress.
- **Modular.** Formats, search and torrents are separate crates; each command is a module.
- **Network paths are first-class.** UNC (`\\nas\share\x`), `//server/share/x`, `smb://` and
  `file:///` paths are normalized.

## Commands

| `sheen`&nbsp;command | What it does |
|:--|:--|
| `analyze`  | Check files: encoding (BOM, invalid UTF-8 with byte offsets, code-page guess), format, CSV dialect. Prints the exact `sheen convert` command to run next. Parquet: schema from the footer only. SQLite: tables and declared types. Excel: sheets, their header row and column types. |
| `convert`  | Any supported input → Parquet. Auto-detects the format, or force it with `-f csv\|tsv\|json\|jsonl\|pgcopy\|sqlite\|mysql\|xlsx`. Skips junk lines before the header, streams in bounded memory, writes `NAME.parquet.part` and renames it when done. Rows with the wrong field count (or a value that doesn't fit the column type) go to `NAME.parquet.rejects` with their line number; JSON values that don't fit go to an `_extra` column. JSON arrays and concatenated objects too; `--flatten` turns nested objects into `a.b.c` columns. SQLite: every table (or `--table`, `-q`), typed by the values actually stored. MySQL dumps (`mysqldump`, phpMyAdmin): every table in one pass, typed by its `CREATE TABLE`. Excel (`.xlsx`, `.xlsm`): every sheet with data (or `--sheet`), with rows above the header skipped, dates as ISO text and error cells as NULL. `--partition-rows` / `--partition-mem` write `NAME_0.parquet`, `NAME_1.parquet`, …; after an interruption `--resume` continues and gives the same files as an uninterrupted run. |
| `fix-utf8` | Stream a text file into a clean UTF-8 copy, transcoding from a detected or given code page (`--from cp1251`). |
| `schema`   | Columns and types of Parquet files, read from the footer only, so it's instant even on huge files over SMB. SQLite: tables and declared types. MySQL dumps (`.sql`, `.sql.gz`): tables, declared types and row counts; the whole dump is read. Excel: sheets and column types. Has `--filter` and `-j`. |
| `head`     | First N rows of a Parquet file SQLite table (`--table`) or Excel sheet (`--sheet`), or first N lines of a text file in any encoding, compressed or not. |
| `search`   | Substring, `a\|b` OR, `--exact`, `--prefix` or `--regex` search across many Parquet files, folders and globs, in parallel over row groups. Searches every text column by default, nested ones too; `-c emails.email` reaches into lists of structs. `-i`, `-n limit`, `--ordered`. Each match comes with `_file` and `_row`, as a table, `-j` JSON Lines, or `-o` CSV, JSON Lines or Parquet. `--exact` and `--prefix` skip row groups by statistics and bloom filters. Exit code 3 when nothing matched. |
| `grep`     | Lines that match, in text files of any encoding, compressed or inside zip and tar archives, in parallel. `a\|b` OR, `-i`, `--regex`, `-n limit`, `--glob` for files or archive members. Prints `file:line:text`, or `-j` JSON Lines; `-o` writes `.csv` or `.jsonl`, or only the lines to any other name. Exit code 3 when nothing matched. |
| `ls`       | The files that a folder, glob or archive stands for, one per line, ready to pipe into another command. `-j` adds sizes. |
| `sheet`    | A ready-to-paste DuckDB SQL cheat sheet made for one specific Parquet file and its real column names, with sections like `like`, `regex` and `multi` (`-s` picks some). Give one or two words to search for, `-c` for the main column and `-u a,b` for the several-columns examples. `-o` writes it to a file, `--copy` puts it on the clipboard, and `--run` runs the `basics` queries, or the `-s` sections, with the `duckdb` on your PATH. |
| `torrent`  | List the files inside `.torrent` files (v1 and v2) as CSV or JSONL, with info-hash, sizes and a magnet link. Padding files are left out unless `--padding`. |
| `history`  | The last 40 files given by name to `analyze` or `sheet`, newest first. `@N` as an argument stands for one anywhere an input path is expected: `sheen sheet @1`. `--clear` deletes it; `--no-history` or `SHEEN_HISTORY=off` keeps files out of it. |

### Examples

```sh
# What is this file, and how do I get Parquet from it?
sheen analyze dump.csv.gz

# Convert with auto-detection (format, encoding, delimiter, header)
sheen convert dump.csv.gz -o dump.parquet

# Elasticsearch dump: keep only the nested _source, 10M rows per part file
sheen convert es_dump.txt -o out.parquet --source-key _source --partition-rows 10000000

# Folder of gzipped JSONL parts, new part every ~4 GB of rows in memory
sheen convert ./gz/ -o out.parquet --glob '*.gz' --partition-mem 4G
# ...interrupted? Run the same command with --resume
sheen convert ./gz/ -o out.parquet --glob '*.gz' --partition-mem 4G --resume

# A JSON array of nested records, flattened to user.name, user.geo.city, ...
sheen convert export.json -o export.parquet --flatten

# PostgreSQL COPY text dump (\N nulls, backslash escapes) with column names
sheen convert base.txt -f pgcopy --names id,phone,name,city -o base.parquet

# SQLite: every table to its own Parquet file, or one query to one file
sheen convert app.db --list-tables
sheen convert app.db -o out/
sheen convert app.db -q "select * from users where city = 'Kyiv'" -o kyiv.parquet

# MySQL dump: every table in one pass, or just one. No server needed
sheen convert dump.sql.gz -o out/
sheen convert dump.sql.gz --table users -o users.parquet

# Repair encoding first
sheen fix-utf8 legacy.csv --from cp1251 -o legacy.utf8.csv

# Search across a folder; quote the query because of the pipe
sheen search ./parquet "@gmail.com|@ukr.net" -i -c email -n 1000 -o hits.csv

# An address inside a list<struct> column, case-insensitive whole-value match
sheen search ./linkedin "syqra@tqzc.ca" -c emails.email --exact -i -o matches.parquet

# Look into an archive, search it, and convert what's in it, without unpacking
sheen ls dump.zip
sheen grep dump.zip "@gmail.com|@ukr.net" -i --glob '*.txt' -o hits.csv
sheen convert dump.tar.gz --glob 'data/*' -o parquet/
sheen head 'dump.zip!/data/1.txt'

# What is in these torrents?
sheen torrent ./torrents/ -o files.csv

# The same into MongoDB (built with the feature `mongo`)
sheen torrent ./torrents/ --mongo-db osint --silent > /dev/null

# Piping
cat files.txt | sheen schema --silent -j | jq .columns
find /data -name '*.parquet' | sheen search --silent "setti"

# Cheat sheet for the file you just analyzed
sheen sheet @1 alice bob -c name --copy

# Run its regex queries right away
sheen sheet @1 --run -s regex
```

### Archives

`.zip`, `.tar` and compressed tar (`.tgz`, `.tar.gz`, `.tar.zst`, `.tar.bz2`, `.tar.xz`) stand for
the files in them. One of these files is written `archive.zip!/data/1.txt`; in a shell put it in
single quotes. After the `!/` a glob works too, and so does a bare file name if only one file has
it. `convert dump.zip` writes to `dump_parquet/` and keeps the folders. Parquet files and SQLite
databases in an archive, archives in an archive and encrypted zips must be unpacked first.

### Common flags

| Flag | Meaning |
|------|---------|
| `-l, --list FILE` | Read input paths from a file, one per line. Stdin works the same way. |
| `-o, --output PATH` | Output file or folder. |
| `-j, --jsonl` | Machine-readable JSON Lines output. |
| `--silent` | Results only, with no banner or log lines. |
| `-v, --verbose` / `--debug` | More logging. |
| `--stats` | At the end, the time spent reading, parsing and writing. The progress bar shows on every terminal. |
| `-t, --threads N` | Worker threads (default: number of CPUs). |
| `--compression` | Parquet codec: `zstd` (default), `snappy`, `lz4`, `gzip`, `none`. |
| `--batch N` | Rows per batch and row group (default 100,000). |
| `--resume` | Continue from the `*.progress.json` sidecar (on by default for partitioned output). |
| `--force` | Overwrite existing outputs. |
| `--no-config` | Ignore the config file. |

### MySQL dumps

The SQL is read, never run. Rows that don't fit their table go to `TABLE.parquet.rejects`. A dump
without `CREATE TABLE` gets its types from the values, and its names from `--names` or `col_1`,
`col_2`, … Tables of a second database are named `database.table`. Make dumps with `--hex-blob` if they hold
binary columns: raw bytes inside SQL text don't survive decoding. `--resume` is not available here.

### Config file

`~/.config/sheen/config.yaml`, on Windows `%APPDATA%\sheen\config.yaml`, or the file that
`SHEEN_CONFIG` names (`off` for none). It holds defaults for flags, by their long names:

```yaml
threads: 8              # flags that every command has
convert:                # flags of one command
  compression: snappy
  null: ['\N', 'NULL']  # quotes: a bare NULL is YAML's empty value
search:
  ignore-case: true
```

What you type on the command line wins. A flag without a value that is `true` here can only be
turned off with `--no-config`. A misspelled setting is an error, not ignored.

### MongoDB

Built with `--features mongo`, `torrent` and `analyze` (for Parquet files) take `--mongo-db NAME`,
`--mongo-collection` and `--mongo-uri`. The address comes from `MONGO_URI` in the environment or in
`./.env` if not given, which keeps passwords out of the shell history. Running again adds nothing
twice.

## Architecture

```mermaid
flowchart TB
    input["paths · folders · globs · -l list · stdin"] --> expand["expand: walk folders, match globs, dedupe"]
    expand --> sources

    subgraph sources["sources"]
        direction LR
        detect["detect<br/>magic bytes, sniffing"] --> decompress["decompress<br/>gz · zst · bz2 · xz"]
        decompress --> decode["decode<br/>BOM, UTF-16/32, code pages"]
        decode --> parse["parse<br/>csv · jsonl · json · pgcopy<br/>sqlite · mysql · xlsx · torrent"]
    end

    sources --> batches(["Arrow RecordBatches"])
    batches --> sinks

    subgraph sinks["sinks"]
        direction LR
        parquet["parquet"] ~~~ csv["csv"] ~~~ jsonl["jsonl"] ~~~ mongo["mongo (feature)"]
    end
```

- Text formats share one pipeline: a reader cuts the input into blocks at record boundaries,
  workers parse them into Arrow batches, and one writer puts them out in order.
- SQLite tables, MySQL dumps and Excel sheets have readers of their own and use the same writer.
  SQLite columns mixing integers and reals use Float64 when every integer fits exactly.
  If any integer would be rounded, the column is written as text to keep all its digits.
- Schema handling: the schema is inferred from the first batch, and later batches are reconciled
  to it (columns widened, missing columns filled with nulls). `--all-text` skips inference.

### Built with

`clap` (CLI) · `arrow` / `parquet` (arrow-rs) · `crossbeam-channel` (parallel pipelines) ·
`encoding_rs` + `chardetng` (encodings) · `serde_json` · `rusqlite` (bundled) · `calamine` (Excel) · `flate2` / `zstd` /
`bzip2` / `liblzma` · `memchr` / `aho-corasick` / `regex` (search) · `indicatif` (progress) ·
`mongodb` (optional feature).

## Install

**Prebuilt binaries** for Windows (x86_64), Linux and macOS (x86_64 and ARM) are on the
[Releases page](https://github.com/SergeySetti/sheen/releases), with `SHA256SUMS`. Unpack the archive
and put `sheen` on your `PATH`. They include the MongoDB sink; the Linux ones run on any distribution.

**Homebrew** (macOS and Linux):

```sh
brew tap SergeySetti/sheen https://github.com/SergeySetti/sheen
brew install sheen
```

**Cargo, without compiling** (needs [cargo-binstall](https://github.com/cargo-bins/cargo-binstall);
from 0.2.0 on):

```sh
cargo binstall sheen-cli
```

**Cargo, from source** (Rust 1.89 or newer and a C compiler):

```sh
cargo install sheen-cli                    # the binary is `sheen`
cargo install sheen-cli --features mongo   # with the MongoDB sink
```

The macOS binaries are not signed. If you downloaded one with a browser, macOS blocks it until you
run `xattr -d com.apple.quarantine sheen`. Homebrew and Cargo installs are not affected.

## Roadmap

- [x] `analyze`: encoding, format and dialect detection with offsets of bad bytes
- [x] `convert`: csv / tsv / jsonl / pgcopy → Parquet, streaming, with preamble and header detection
- [x] `convert`: json / sqlite sources, `--flatten`, partitions, resume
- [x] `fix-utf8`
- [x] `schema` and `head` (footer-only reader)
- [x] `search`: parallel over row groups; statistics pruning for `--exact` / `--prefix`
- [x] `sheet`: DuckDB cheat sheets
- [x] `torrent`
- [x] `history` and `@N`
- [x] MongoDB sink (cargo feature `mongo`)
- [x] Archives (zip, tar, tgz) as inputs: `ls`, `grep` and `convert` members without unpacking
- [x] MySQL dumps and `.sql` files with `INSERT` statements
- [x] Config file
- [x] Excel workbooks (`.xlsx`, `.xlsm`)

## Contributing

Issues and PRs are welcome. Formats live in
`crates/sheen-formats/src/convert/`; their detection is in `crates/sheen-core/src/sniff.rs`. Add a
fixture under `tests/fixtures/` with every new one.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT),
at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without
any additional terms or conditions.
