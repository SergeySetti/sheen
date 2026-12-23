//! Text to Parquet conversion (`docs/PLAN.md` §3, "Conversion pipeline").
//!
//! ```text
//! reader thread ──► block channel ──► parse workers ──► result channel ──► writer (caller's thread)
//!  (I/O, decompress,   (bounded)        (parse to arrow    (reordered by      (ArrowWriter, rejects,
//!   decode, cut at                       batches)           sequence number)   atomic rename)
//!   record boundary)
//! ```
//!
//! Memory stays bounded: at most `2 × workers + 2` blocks exist at once (a token is taken
//! before a block is read and given back once its batch is written), plus one row group in
//! the writer.
//!
//! SQLite tables go through the same writer stage (`output.rs`), read on one thread.
//! MySQL dumps have a reader of their own (`mysql.rs`) and one writer per table.
//! Partitioned runs write `NAME_<n>.parquet` and a resume sidecar after each part.

mod block;
pub(crate) mod columns;
mod csv;
mod jsonl;
mod mysql;
pub(crate) mod output;
mod pipeline;
pub(crate) mod resume;
mod sink;
mod sqlite;

use std::path::PathBuf;

use serde::Serialize;
use sheen_core::encoding::TextEncoding;

pub use mysql::{
    MysqlColumn, MysqlJob, MysqlTable, MysqlTarget, list_mysql_tables, mysql_schema,
    mysql_tables_in, run_mysql,
};
pub use output::part_name;
pub use pipeline::run;
pub use resume::{Checkpoint, load as load_checkpoint, progress_path};
pub use sink::rejects_path;
pub use sqlite::{SqliteSource, TableInfo, list_tables, run_sqlite, tables_to_convert};

/// One text input file.
#[derive(Debug, Clone)]
pub struct TextInput {
    /// The file on disk (compressed or not).
    pub path: PathBuf,
    /// Its text encoding.
    pub encoding: TextEncoding,
    /// Lines to drop before the first record: the preamble, and the header line if any.
    pub skip_lines: u64,
}

/// How the records of the inputs look. Every input of one run shares it.
#[derive(Debug, Clone)]
pub enum Layout {
    /// CSV, TSV and other delimited text.
    Delimited {
        /// Field delimiter; `None` reads each line as one field.
        delimiter: Option<u8>,
        /// Quote character (`"`); `None` turns quoting off.
        quote: Option<u8>,
        /// Column names.
        names: Vec<String>,
        /// The header fields, if the data has a header: a line equal to it later is skipped.
        header: Option<Vec<String>>,
        /// Lines starting with this are skipped anywhere.
        comment: Option<String>,
    },
    /// PostgreSQL `COPY ... TO` text: TAB, `\N`, backslash escapes, no quoting, `\.` at the end.
    Pgcopy {
        /// Column names.
        names: Vec<String>,
    },
    /// One JSON object per line.
    Jsonl {
        /// Dotted path to the object to keep, e.g. `_source`.
        source_key: Option<String>,
        /// Nested objects become `parent.child` columns.
        flatten: bool,
    },
    /// A JSON array of objects, or objects one after another (pretty-printed or not).
    Json {
        /// Dotted path to the object to keep, e.g. `_source`.
        source_key: Option<String>,
        /// Nested objects become `parent.child` columns.
        flatten: bool,
    },
}

impl Layout {
    /// Short name for reports.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Delimited { .. } => "csv",
            Self::Pgcopy { .. } => "pgcopy",
            Self::Jsonl { .. } => "jsonl",
            Self::Json { .. } => "json",
        }
    }
}

/// When to start a new part file. With neither set, one file is written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Partitions {
    /// Rows per part.
    pub rows: Option<u64>,
    /// Arrow (in-memory) bytes per part: a part ends after the row group that reaches it.
    pub mem: Option<u64>,
}

/// Parquet codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// Zstandard (default).
    Zstd,
    /// Snappy.
    Snappy,
    /// LZ4 (raw).
    Lz4,
    /// gzip.
    Gzip,
    /// No compression.
    None,
}

/// Options of one conversion.
#[derive(Debug, Clone)]
pub struct ConvertOptions {
    /// Parse workers.
    pub workers: usize,
    /// Bytes of decoded text per block.
    pub block_size: usize,
    /// Rows per row group.
    pub row_group_rows: usize,
    /// Records to read before the column types are fixed.
    pub infer_rows: usize,
    /// Every column is a string.
    pub all_text: bool,
    /// Field values read as NULL.
    pub nulls: Vec<String>,
    /// Parquet codec.
    pub codec: Codec,
    /// Lines of preamble, kept as `sheen.preamble` in the key-value metadata.
    pub preamble: String,
    /// Part files instead of one file.
    pub partitions: Partitions,
    /// Continue an interrupted partitioned run from its sidecar.
    pub resume: bool,
    /// Test hook: abort the process during the part after this many parts are finished.
    pub abort_after_parts: Option<usize>,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            workers: std::thread::available_parallelism().map_or(4, |n| n.get()),
            block_size: 8 << 20,
            row_group_rows: 100_000,
            infer_rows: 100_000,
            all_text: false,
            nulls: Vec::new(),
            codec: Codec::Zstd,
            preamble: String::new(),
            partitions: Partitions::default(),
            resume: false,
            abort_after_parts: None,
        }
    }
}

/// Live numbers, passed to the progress callback.
#[derive(Debug, Clone, Copy, Default)]
pub struct Progress {
    /// Bytes read from disk so far (compressed bytes for compressed inputs).
    pub bytes_read: u64,
    /// Bytes on disk of all inputs.
    pub bytes_total: u64,
    /// Rows written.
    pub rows: u64,
    /// Rows in all, when known (SQLite).
    pub rows_total: Option<u64>,
    /// Rows sent to the rejects file.
    pub rejects: u64,
}

/// Seconds spent per phase. Parse time is summed over workers.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Timings {
    /// Reading, decompressing, decoding and cutting blocks.
    pub read: f64,
    /// Parsing blocks to Arrow (all workers).
    pub parse: f64,
    /// Encoding and writing Parquet.
    pub write: f64,
    /// Wall time.
    pub total: f64,
}

/// What a finished conversion did.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    /// The output as given: the file, or the name the parts are numbered after.
    pub output: PathBuf,
    /// The files written: the output, or its parts `NAME_0.parquet`, `NAME_1.parquet`, ...
    pub files: Vec<PathBuf>,
    /// Rows an earlier, interrupted run had written (they are counted in `rows`).
    pub resumed_rows: Option<u64>,
    /// The rejects file, if any row went there.
    pub rejects_file: Option<PathBuf>,
    /// Rows written.
    pub rows: u64,
    /// Columns written.
    pub columns: usize,
    /// Column names and Arrow types.
    pub schema: Vec<(String, String)>,
    /// Rows sent to the rejects file.
    pub rejects: u64,
    /// Lines equal to the header, skipped.
    pub repeated_headers: u64,
    /// Lines skipped as comments (`--comment`).
    pub comments: u64,
    /// Values that did not fit their column type and went to `_extra` (JSON only).
    pub extra_values: u64,
    /// Cells with an error such as `#N/A`, written as NULL (Excel only).
    pub error_cells: u64,
    /// Bytes that did not decode and became U+FFFD.
    pub replacements: u64,
    /// Blocks cut without a record boundary, because a quoted field ran on too long.
    pub forced_cuts: u64,
    /// Bytes read from disk.
    pub bytes_read: u64,
    /// Time per phase.
    pub timings: Timings,
}

/// Errors of a conversion.
pub type Result<T> = sheen_core::Result<T>;
