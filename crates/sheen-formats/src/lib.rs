//! Sources and sinks of `sheen`: reading Parquet (footer and first rows) and SQLite (schema
//! and first rows), and converting CSV, TSV, JSON Lines and PostgreSQL COPY text, SQLite,
//! MySQL dumps and Excel workbooks to Parquet.
//! See `docs/PLAN.md` §3.

pub mod convert;
#[cfg(feature = "mongo")]
pub mod mongo;
pub mod parquet_info;
pub mod parquet_rows;
pub mod sqlite_info;
pub mod xlsx;

#[doc(hidden)]
pub mod test_util;
