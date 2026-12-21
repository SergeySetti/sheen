//! Sources and sinks of `sheen`. M2: reading Parquet (footer and first rows) and SQLite
//! (schema and first rows). Converters arrive with M3 and M4. See `docs/PLAN.md` §3.

pub mod parquet_info;
pub mod parquet_rows;
pub mod sqlite_info;

#[doc(hidden)]
pub mod test_util;
