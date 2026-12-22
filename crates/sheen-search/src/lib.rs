//! Parallel search over Parquet files for `sheen`: one unit of work per (file, row group),
//! matchers on raw string buffers, access to nested columns such as `emails.email`
//! (docs/PLAN.md §3, Search).
//!
//! A unit reads only the searched columns, finds the matching rows, then reads every column
//! of just those rows. `--exact` and `--prefix` skip row groups by their statistics and bloom
//! filters first.

mod columns;
mod engine;
pub mod grep;
mod matcher;
pub mod output;
mod prune;

use std::path::PathBuf;

pub use engine::{Hits, Plan, PlannedFile, Progress, Stats, plan};

/// How terms match a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A term occurs anywhere in the value.
    Substring,
    /// The value equals a term.
    Exact,
    /// The value starts with a term.
    Prefix,
    /// The value matches the regular expression (the only term).
    Regex,
}

/// What to look for.
#[derive(Debug, Clone)]
pub struct Query {
    /// The terms; a value matches if it matches any of them. One pattern for [`Mode::Regex`].
    pub terms: Vec<String>,
    pub mode: Mode,
    /// Case-insensitive: ASCII case folding for ASCII terms, Unicode simple case folding
    /// otherwise.
    pub ignore_case: bool,
}

impl Query {
    /// Parses a query as typed: `a|b|c` means a OR b OR c (empty terms are dropped); a regex
    /// is kept whole.
    pub fn parse(text: &str, mode: Mode, ignore_case: bool) -> Result<Self> {
        let terms: Vec<String> = if mode == Mode::Regex {
            vec![text.to_string()]
        } else {
            text.split('|')
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .collect()
        };
        if terms.is_empty() || terms[0].is_empty() {
            return Err(Error::Query("empty query".into()));
        }
        Ok(Self {
            terms,
            mode,
            ignore_case,
        })
    }
}

/// Options of a search.
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub query: Query,
    /// Columns to search (`-c`); empty means every text column, nested ones included.
    pub columns: Vec<String>,
    /// Stop after this many matching rows.
    pub limit: Option<u64>,
    /// Deliver results in file and row order.
    pub ordered: bool,
    /// Worker threads.
    pub threads: usize,
}

/// Errors of a search.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The query can't be used.
    #[error("{0}")]
    Query(String),
    /// A problem with one file.
    #[error("{}: {reason}", .path.display())]
    File { path: PathBuf, reason: String },
    /// The files can't share one output.
    #[error("{0}")]
    Output(String),
    /// Writing results failed.
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    pub(crate) fn file(path: &std::path::Path, reason: impl std::fmt::Display) -> Self {
        Self::File {
            path: path.to_path_buf(),
            reason: reason.to_string(),
        }
    }
}

/// Result with [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;
