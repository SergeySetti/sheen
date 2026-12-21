# Benchmarks

## M5: `sheen search` against the DuckDB approach of `linkedin.py`

The milestone M5 is done when `sheen search` is faster than the DuckDB approach of the
`linkedin.py` draft on the same data (docs/PLAN.md §5). Script: `tests/gen/bench_m5.py`.

**Data.** 20 LinkedIn-like part files written by DuckDB 1.5.4 (its default row groups and
Snappy compression): 20,000,000 rows, 1.18 GB on disk. The columns are `id`, `full_name`,
`job_title`, `job_company_name`, `location_name`, `linkedin_url`, `birth_year`,
`emails list<struct<email, type>>` (empty for every 4th row), and `skills list<varchar>`.
One row, in the 19th file, holds the address searched for.

**What is timed.** Each command finds that one row and writes it out:

| | Exact address, any case | Substring of the address, any case |
|---|---|---|
| `linkedin.py`: one file at a time, `count(*)`, `INSERT ... WHERE len(list_filter(emails, x -> lower(x['email']) = lower(?))) > 0` | `= lower(?)` | `contains(lower(...), lower(?))` |
| DuckDB at its best: the same predicate in one query over all files | `= lower(?)` | `contains(lower(...), lower(?))` |
| `sheen search DIR TERM -c emails.email -i -o hits.parquet` | `--exact` | (default) |

The time for sheen includes starting the process and, in the script, reading `hits.parquet`
back to count its rows.

**Results.** Measured on 2026-12-21 on Windows 11 with 24 CPUs (Intel family 6, model 191),
release build, warm file cache, best of 5 runs:

| Case | `linkedin.py` | DuckDB, one query | `sheen search` | vs `linkedin.py` |
|---|---:|---:|---:|---:|
| Exact, `-i` | 0.805 s | 0.474 s | **0.327 s** | 2.5× faster |
| Substring, `-i` | 0.856 s | 0.493 s | **0.415 s** | 2.1× faster |

All three find the same row (the script checks the counts).

**Other numbers from the same data:**

- Threads (exact, `-i`): 1.91 s with `-t 1`, 0.59 s with 4, 0.34 s with 12, 0.31 s with 24.
- Every text column at once (no `-c`, 8 text leaves): 1.05 s.
- A broad query (`@acme.com`, 5,000,000 matching rows, every column written): 4.9 s to
  Parquet, 4.5 s to JSON Lines, 11.6 s to CSV. Peak memory is about 1 GB at 24 threads: it
  follows the thread count, not the number of matches. Searching for one row peaks at 171 MB.

**Why it is faster.** sheen decodes only the searched leaf (`emails.email`, not `emails.type`
or the other columns) and reads the other columns only for the matching rows. Substring
search runs one Aho-Corasick scan over each page's whole value buffer instead of one call per
value, and `-i` with ASCII terms folds case as it scans instead of lowering every value
first. Work is spread over (file, row group) pairs, so all files are searched at once, not
one after another.

Case-sensitive `--exact` and `--prefix` can also skip row groups by their min/max statistics
and bloom filters. That doesn't help on this data: the addresses are random, so every row
group's range covers everything, and DuckDB writes bloom filters only for dictionary-encoded
columns. `crates/sheen-cli/tests/m5.rs` (`pruning_by_statistics_and_bloom_filters`) tests
pruning on sorted data instead.
