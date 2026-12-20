//! Parallel search over Parquet files for `sheen`: one unit of work per (file, row group),
//! matchers on raw string buffers, access to nested columns such as `emails.email`.
//!
//! M0: empty. Search arrives in M5, see `docs/PLAN.md` §5.
