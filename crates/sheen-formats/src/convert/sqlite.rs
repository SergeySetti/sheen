//! SQLite tables (or a query) to Parquet, as the `sqlite_to_parquet.py` draft does it.
//!
//! SQLite is loosely typed: one column can hold integers, text and blobs side by side. So one
//! pass first checks the values each column really holds, and the Parquet type is the one
//! that fits every value: only integers → Int64; integers and reals → Float64 if all the
//! integers are exactly representable, otherwise Utf8 to preserve their digits; only
//! blobs → Binary; any text or a mix → Utf8 (numbers as text, blobs that aren't UTF-8 as
//! `\x<hex>`); only NULLs → by the declared type. `--all-text` skips the pass. Text that
//! isn't valid UTF-8 gets U+FFFD. The database is opened read-only.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use sheen_core::{Error, Result};

use super::columns::{self, Cell, ColType, Rows};
use super::output::{Output, Reject};
use super::resume;
use super::{ConvertOptions, Progress, Summary, Timings};

/// What to convert from a database.
#[derive(Debug, Clone)]
pub enum SqliteSource {
    /// A table or view, by name.
    Table(String),
    /// The rows of a `SELECT`.
    Query(String),
}

/// A table or view, for `--list-tables`.
#[derive(Debug, Clone, Serialize)]
pub struct TableInfo {
    /// Name.
    pub name: String,
    /// `table` or `view`.
    pub kind: String,
    /// Rows (`count(*)`).
    pub rows: u64,
    /// Columns.
    pub columns: usize,
}

fn open(db: &Path) -> Result<Connection> {
    Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| sql_err(db, &e))
}

fn sql_err(db: &Path, e: &rusqlite::Error) -> Error {
    Error::Invalid {
        path: db.to_path_buf(),
        reason: e.to_string(),
    }
}

/// `name` as an SQL identifier.
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Tables and views (`sqlite_*` internals left out), by name, with rows and columns.
pub fn list_tables(db: &Path) -> Result<Vec<TableInfo>> {
    let con = open(db)?;
    let err = |e: rusqlite::Error| sql_err(db, &e);
    let found: Vec<(String, String)> = {
        let mut st = con
            .prepare(
                "SELECT name, type FROM sqlite_master WHERE type IN ('table', 'view') \
                 AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
            )
            .map_err(err)?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(err)?
    };
    found
        .into_iter()
        .map(|(name, kind)| {
            let sql = format!("SELECT * FROM {}", ident(&name));
            let rows: i64 = con
                .query_row(&format!("SELECT count(*) FROM ({sql})"), [], |r| r.get(0))
                .map_err(err)?;
            let columns = column_names(&con, &sql).map_err(err)?.len();
            Ok(TableInfo {
                name,
                kind,
                rows: rows.max(0) as u64,
                columns,
            })
        })
        .collect()
}

/// The tables to convert: `names` (tables or views; each must exist), or every table.
pub fn tables_to_convert(db: &Path, names: &[String]) -> Result<Vec<String>> {
    let all = list_kinds(db)?;
    if names.is_empty() {
        return Ok(all
            .into_iter()
            .filter(|(_, k)| k == "table")
            .map(|(n, _)| n)
            .collect());
    }
    for n in names {
        if !all.iter().any(|(a, _)| a == n) {
            return Err(Error::Invalid {
                path: db.to_path_buf(),
                reason: format!("no table or view {n:?} (see --list-tables)"),
            });
        }
    }
    Ok(names.to_vec())
}

fn list_kinds(db: &Path) -> Result<Vec<(String, String)>> {
    let con = open(db)?;
    let err = |e: rusqlite::Error| sql_err(db, &e);
    let mut st = con
        .prepare(
            "SELECT name, type FROM sqlite_master WHERE type IN ('table', 'view') \
             AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        )
        .map_err(err)?;
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(err)?
        .collect::<std::result::Result<_, _>>()
        .map_err(err)
}

fn column_names(con: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    let st = con.prepare(&format!("SELECT * FROM ({sql}) LIMIT 0"))?;
    Ok(st.column_names().map(|s| s.to_string()).collect())
}

/// The Parquet type for a declared type, by SQLite's affinity rules.
fn affinity(declared: &str) -> ColType {
    let d = declared.to_ascii_uppercase();
    if d.contains("INT") {
        ColType::Int64
    } else if ["CHAR", "CLOB", "TEXT"].iter().any(|k| d.contains(k)) {
        ColType::Utf8
    } else if d.contains("BLOB") {
        ColType::Binary
    } else if ["REAL", "FLOA", "DOUB"].iter().any(|k| d.contains(k)) {
        ColType::Float64
    } else {
        ColType::Utf8 // NUMERIC affinity (DATE, DECIMAL, ...) or none: text is safe
    }
}

fn exact_float(i: i64) -> bool {
    // Casting back to i64 would saturate 2^63 to i64::MAX and miss its rounding.
    (i as f64) as i128 == i128::from(i)
}

#[derive(Clone, Default)]
struct Seen {
    integer: bool,
    inexact_integer: bool,
    real: bool,
    text: bool,
    blob: bool,
}

impl Seen {
    fn observe(&mut self, value: ValueRef<'_>) {
        match value {
            ValueRef::Integer(i) => {
                self.integer = true;
                self.inexact_integer |= !exact_float(i);
            }
            ValueRef::Real(_) => self.real = true,
            ValueRef::Text(_) => self.text = true,
            ValueRef::Blob(_) => self.blob = true,
            ValueRef::Null => {}
        }
    }

    fn pick(&self, declared: Option<&str>) -> ColType {
        if self.blob && !self.integer && !self.real && !self.text {
            ColType::Binary
        } else if self.text || self.blob || (self.real && self.inexact_integer) {
            ColType::Utf8
        } else if self.real {
            ColType::Float64
        } else if self.integer {
            ColType::Int64
        } else {
            affinity(declared.unwrap_or(""))
        }
    }
}

/// One pass: the type of each column, and the row count.
fn scan(
    con: &Connection,
    sql: &str,
    names: &[String],
    declared: &HashMap<String, String>,
) -> rusqlite::Result<(Vec<ColType>, u64)> {
    // Inspect borrowed values without multiplying the result width by the number
    // of storage classes: a valid wide table can exceed SQLite's column limit that way.
    let mut st = con.prepare(&format!("SELECT * FROM ({sql})"))?;
    let mut rows = st.query([])?;
    let mut seen = vec![Seen::default(); names.len()];
    let mut total = 0;
    while let Some(row) = rows.next()? {
        total += 1;
        for (i, column) in seen.iter_mut().enumerate() {
            column.observe(row.get_ref(i)?);
        }
    }
    let types = seen
        .iter()
        .zip(names)
        .map(|(column, name)| column.pick(declared.get(name).map(String::as_str)))
        .collect();
    Ok((types, total))
}

/// A real as Python's `str` shows it: `1.0`, `2.5`, `1e+20`.
fn real_text(f: f64) -> String {
    let s = format!("{f:?}");
    match s.split_once('e') {
        Some((m, e)) => {
            let (sign, digits) = e.strip_prefix('-').map_or(("+", e), |d| ("-", d));
            format!("{m}e{sign}{digits:0>2}")
        }
        None => s,
    }
}

fn blob_text(b: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(b) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => {
            let mut s = String::with_capacity(2 + 2 * b.len());
            s.push_str("\\x");
            for x in b {
                s.push_str(&format!("{x:02x}"));
            }
            Cow::Owned(s)
        }
    }
}

/// A value for a column of type `t`; `None` if it doesn't fit (only possible when the types
/// were not scanned from these rows: a resumed run, or only NULLs at scan time).
fn cell<'a>(v: ValueRef<'a>, t: ColType) -> Option<Cell<'a>> {
    Some(match (v, t) {
        (ValueRef::Null, _) => Cell::Null,
        (ValueRef::Integer(i), ColType::Int64) => Cell::Int(i),
        (ValueRef::Integer(i), ColType::Float64) if exact_float(i) => Cell::Float(i as f64),
        (ValueRef::Integer(i), ColType::Utf8) => Cell::Str(Cow::Owned(i.to_string())),
        (ValueRef::Real(f), ColType::Float64) => Cell::Float(f),
        (ValueRef::Real(f), ColType::Utf8) => Cell::Str(Cow::Owned(real_text(f))),
        (ValueRef::Text(b), ColType::Utf8) => Cell::Str(String::from_utf8_lossy(b)),
        (ValueRef::Text(b) | ValueRef::Blob(b), ColType::Binary) => Cell::Bytes(Cow::Borrowed(b)),
        (ValueRef::Blob(b), ColType::Utf8) => Cell::Str(blob_text(b)),
        _ => return None,
    })
}

fn value_text(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => "NULL".into(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => real_text(f),
        ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
        ValueRef::Blob(b) => blob_text(b).into_owned(),
    }
}

/// Converts a table or query of database `db` into `output` (or its parts).
pub fn run_sqlite(
    db: &Path,
    source: &SqliteSource,
    output: &Path,
    opts: &ConvertOptions,
    progress: &mut dyn FnMut(Progress),
) -> Result<Summary> {
    let started = Instant::now();
    let con = open(db)?;
    let err = |e: rusqlite::Error| sql_err(db, &e);
    let (sql, meta) = match source {
        SqliteSource::Table(t) => (
            format!("SELECT * FROM {}", ident(t)),
            ("sheen.table".to_string(), t.clone()),
        ),
        SqliteSource::Query(q) => {
            let q = q.trim().trim_end_matches(';').trim().to_string();
            (q.clone(), ("sheen.query".to_string(), q))
        }
    };
    let names = column_names(&con, &sql).map_err(err)?;
    let declared: HashMap<String, String> = match source {
        SqliteSource::Table(t) => {
            let mut st = con
                .prepare(&format!("PRAGMA table_info({})", ident(t)))
                .map_err(err)?;
            st.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
                .map_err(err)?
                .collect::<std::result::Result<_, _>>()
                .map_err(err)?
        }
        SqliteSource::Query(_) => HashMap::new(),
    };
    let size = std::fs::metadata(db).map_or(0, |m| m.len());
    let modified = std::fs::metadata(db)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let what = format!(
        "sqlite|{}|{size}|{modified}|{sql}|{}|{}|{:?}|{:?}",
        db.display(),
        opts.row_group_rows,
        opts.all_text,
        opts.codec,
        opts.partitions
    );
    let start = resume::start(output, opts, &what)?;
    let (types, total) = match &start.checkpoint {
        Some(c) => (
            resume::columns(c, output)?
                .into_iter()
                .map(|c| c.1)
                .collect(),
            None,
        ),
        None if opts.all_text => (vec![ColType::Utf8; names.len()], None),
        None => {
            let (t, n) = scan(&con, &sql, &names, &declared).map_err(err)?;
            (t, Some(n))
        }
    };
    let cols: Vec<(String, ColType)> = names.iter().cloned().zip(types.iter().copied()).collect();
    let schema = columns::schema(&cols);
    let skip = start
        .checkpoint
        .as_ref()
        .map_or(0, |c| c.at.saturating_sub(1));
    let resumed_rows = start.checkpoint.as_ref().map(|c| c.rows);
    let mut out = Output::new(
        output,
        schema.clone(),
        opts.codec,
        opts.row_group_rows,
        vec![("sheen.source".into(), "sqlite".into()), meta],
        Some(opts.partitions),
        start.tracking(&cols, opts),
        start.checkpoint.as_ref(),
        start.lock,
    )?;

    let chunk = opts.row_group_rows.clamp(1, 8192);
    let mut st = con
        .prepare(&format!("SELECT * FROM ({sql}) LIMIT -1 OFFSET {skip}"))
        .map_err(err)?;
    let mut rows = st.query([]).map_err(err)?;
    let mut key = skip + 1;
    let (mut batch, mut keys, mut rejects) =
        (Rows::new(schema.clone(), chunk), Vec::new(), Vec::new());
    let (mut read_secs, mut write_secs) = (0.0, 0.0);
    let mut last_tick = Instant::now();
    let flush = |out: &mut Output,
                 batch: &mut Rows,
                 keys: &mut Vec<u64>,
                 rejects: &mut Vec<Reject>,
                 end: u64|
     -> Result<f64> {
        let t = Instant::now();
        let full = std::mem::replace(batch, Rows::new(schema.clone(), chunk));
        out.push(0, &full.finish(), keys, end, rejects)?;
        keys.clear();
        rejects.clear();
        Ok(t.elapsed().as_secs_f64())
    };
    loop {
        let t = Instant::now();
        let Some(r) = rows.next().map_err(err)? else {
            break;
        };
        let mut cells: Vec<Cell<'_>> = Vec::with_capacity(types.len());
        let mut bad = None;
        for (i, t) in types.iter().enumerate() {
            let v = r.get_ref(i).map_err(err)?;
            match cell(v, *t) {
                Some(c) => cells.push(c),
                None => {
                    bad = Some(format!(
                        "column {}: {:?} is not {}",
                        names[i],
                        value_text(v),
                        t.arrow()
                    ));
                    break;
                }
            }
        }
        match bad {
            None => {
                batch.push(&cells);
                keys.push(key);
            }
            Some(reason) => {
                let raw: Vec<String> = (0..types.len())
                    .map(|i| r.get_ref(i).map_or_else(|_| String::new(), value_text))
                    .collect();
                rejects.push(Reject {
                    key,
                    at: key.to_string(),
                    reason,
                    raw: raw.join("\t"),
                });
            }
        }
        drop(cells);
        key += 1;
        read_secs += t.elapsed().as_secs_f64();
        if batch.len() >= chunk || rejects.len() >= chunk {
            write_secs += flush(&mut out, &mut batch, &mut keys, &mut rejects, key)?;
        }
        if last_tick.elapsed().as_millis() >= 250 {
            last_tick = Instant::now();
            progress(Progress {
                bytes_read: 0,
                bytes_total: 0,
                rows: out.rows + batch.len() as u64,
                rows_total: total,
                rejects: out.rejects.count,
            });
        }
    }
    write_secs += flush(&mut out, &mut batch, &mut keys, &mut rejects, key)?;
    let (rows_done, rejects_count) = (out.rows, out.rejects.count);
    let (files, rejects_file) = out.finish()?;
    progress(Progress {
        bytes_read: 0,
        bytes_total: 0,
        rows: rows_done,
        rows_total: total,
        rejects: rejects_count,
    });
    Ok(Summary {
        output: output.to_path_buf(),
        files,
        resumed_rows,
        rejects_file,
        rows: rows_done,
        columns: cols.len(),
        schema: schema
            .fields()
            .iter()
            .map(|f| (f.name().clone(), f.data_type().to_string()))
            .collect(),
        rejects: rejects_count,
        repeated_headers: 0,
        comments: 0,
        extra_values: 0,
        error_cells: 0,
        replacements: 0,
        forced_cuts: 0,
        bytes_read: size,
        timings: Timings {
            read: read_secs,
            parse: 0.0,
            write: write_secs,
            total: started.elapsed().as_secs_f64(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_float_schema_rejects_lossy_integers() {
        for i in [i64::MAX, (1 << 53) + 1, -(1 << 53) - 1] {
            assert!(cell(ValueRef::Integer(i), ColType::Float64).is_none());
        }
        for i in [i64::MIN, (1 << 53) + 2, -(1 << 53)] {
            assert!(cell(ValueRef::Integer(i), ColType::Float64).is_some());
        }
    }

    #[test]
    fn types_and_text() {
        use ValueRef::*;
        let pick = |values: &[ValueRef<'_>], declared| {
            let mut seen = Seen::default();
            for &v in values {
                seen.observe(v);
            }
            seen.pick(declared)
        };
        assert_eq!(pick(&[Integer(3)], None), ColType::Int64);
        assert_eq!(pick(&[Integer(3), Real(0.5)], None), ColType::Float64);
        assert_eq!(pick(&[Integer(3), Text(b"x")], None), ColType::Utf8);
        assert_eq!(pick(&[Blob(b"x")], None), ColType::Binary);
        assert_eq!(pick(&[Null], Some("varchar(10)")), ColType::Utf8);
        assert_eq!(pick(&[Null], Some("BIGINT")), ColType::Int64);
        assert_eq!(pick(&[Null], Some("DOUBLE")), ColType::Float64);
        assert_eq!(pick(&[Null], Some("DATE")), ColType::Utf8);
        assert_eq!(real_text(1.0), "1.0");
        assert_eq!(real_text(2.5), "2.5");
        assert_eq!(real_text(1e20), "1e+20");
        assert_eq!(real_text(1e-7), "1e-07");
        assert_eq!(blob_text(b"ok"), "ok");
        assert_eq!(blob_text(&[0xff, 0x01]), "\\xff01");
    }
}
