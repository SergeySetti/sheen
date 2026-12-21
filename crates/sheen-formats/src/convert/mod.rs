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

mod block;
mod columns;
mod csv;
mod jsonl;
mod pipeline;
mod sink;

use std::path::PathBuf;

use serde::Serialize;
use sheen_core::encoding::TextEncoding;

pub use pipeline::run;
pub use sink::rejects_path;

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
    },
}

impl Layout {
    /// Short name for reports.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Delimited { .. } => "csv",
            Self::Pgcopy { .. } => "pgcopy",
            Self::Jsonl { .. } => "jsonl",
        }
    }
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
    /// The Parquet file written.
    pub output: PathBuf,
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
