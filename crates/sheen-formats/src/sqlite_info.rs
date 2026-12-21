//! SQLite: tables, views and declared column types (schema only, fast on huge files), and the
//! first rows of a table. The database is opened read-only.

use std::path::Path;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use sheen_core::{Error, Result};

/// A column as declared in `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqliteColumn {
    /// Column name.
    pub name: String,
    /// Declared type, e.g. `INTEGER`, `TEXT`; empty when none was declared.
    pub declared_type: String,
}

/// A table or view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqliteTable {
    /// Name.
    pub name: String,
    /// `table` or `view`.
    pub kind: String,
    /// Columns in order.
    pub columns: Vec<SqliteColumn>,
}

/// The schema of a SQLite database.
#[derive(Debug, Clone, Serialize)]
pub struct SqliteInfo {
    /// File size in bytes.
    pub size_bytes: u64,
    /// `PRAGMA encoding`: `UTF-8`, `UTF-16le` or `UTF-16be`.
    pub encoding: String,
    /// Tables first, then views, each sorted by name.
    pub tables: Vec<SqliteTable>,
}

/// Rows of a table: column names and values as text (`None` for NULL).
#[derive(Debug, Clone)]
pub struct SqliteRows {
    /// Column names.
    pub columns: Vec<String>,
    /// Values as text; blobs are shown as `<blob N bytes>`.
    pub rows: Vec<Vec<Option<String>>>,
}

fn open(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| sql_err(path, &e))
}

fn sql_err(path: &Path, e: &rusqlite::Error) -> Error {
    Error::Invalid {
        path: path.to_path_buf(),
        reason: format!("SQLite: {e}"),
    }
}

/// Quotes a SQLite identifier.
pub fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Reads tables, views and declared column types.
pub fn read_schema(path: &Path) -> Result<SqliteInfo> {
    let size_bytes = std::fs::metadata(path)
        .map_err(|e| Error::io(path, e))?
        .len();
    let con = open(path)?;
    let err = |e: rusqlite::Error| sql_err(path, &e);
    let encoding: String = con
        .query_row("PRAGMA encoding", [], |r| r.get(0))
        .map_err(err)?;
    let mut stmt = con
        .prepare(
            "SELECT name, type FROM sqlite_master WHERE type IN ('table', 'view') \
             AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY type, name",
        )
        .map_err(err)?;
    let names: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(err)?;
    let mut tables = Vec::new();
    for (name, kind) in names {
        let mut st = con
            .prepare(&format!("PRAGMA table_info({})", ident(&name)))
            .map_err(err)?;
        let columns = st
            .query_map([], |r| {
                Ok(SqliteColumn {
                    name: r.get(1)?,
                    declared_type: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                })
            })
            .map_err(err)?
            .collect::<rusqlite::Result<_>>()
            .map_err(err)?;
        tables.push(SqliteTable {
            name,
            kind,
            columns,
        });
    }
    Ok(SqliteInfo {
        size_bytes,
        encoding,
        tables,
    })
}

/// The first `n` rows of `table`.
pub fn head(path: &Path, table: &str, n: usize) -> Result<SqliteRows> {
    let con = open(path)?;
    let err = |e: rusqlite::Error| sql_err(path, &e);
    let mut stmt = con
        .prepare(&format!("SELECT * FROM {} LIMIT ?1", ident(table)))
        .map_err(err)?;
    let columns: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let ncol = columns.len();
    let rows = stmt
        .query_map([n as i64], |r| {
            (0..ncol)
                .map(|i| {
                    Ok(match r.get_ref(i)? {
                        ValueRef::Null => None,
                        ValueRef::Integer(v) => Some(v.to_string()),
                        ValueRef::Real(v) => Some(v.to_string()),
                        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
                        ValueRef::Blob(b) => Some(format!("<blob {} bytes>", b.len())),
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(err)?;
    Ok(SqliteRows { columns, rows })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(dir: &Path) -> std::path::PathBuf {
        let p = dir.join("app.db");
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, \"e mail\" VARCHAR(80), blob_col);
             INSERT INTO users VALUES (1, 'Олена', 'o@x.test', x'00ff'), (2, NULL, 'b@x.test', NULL),
                                      (3, 'Ivan', 'i@x.test', 42);
             CREATE TABLE \"order\" (n REAL);
             CREATE VIEW v_names AS SELECT name FROM users;",
        )
        .unwrap();
        p
    }

    #[test]
    fn schema() {
        let d = tempfile::tempdir().unwrap();
        let info = read_schema(&db(d.path())).unwrap();
        assert_eq!(info.encoding, "UTF-8");
        let names: Vec<(&str, &str)> = info
            .tables
            .iter()
            .map(|t| (t.name.as_str(), t.kind.as_str()))
            .collect();
        assert_eq!(
            names,
            [("order", "table"), ("users", "table"), ("v_names", "view")]
        );
        let users = &info.tables[1];
        assert_eq!(users.columns[2].name, "e mail");
        assert_eq!(users.columns[2].declared_type, "VARCHAR(80)");
        assert_eq!(users.columns[3].declared_type, "");
    }

    #[test]
    fn first_rows() {
        let d = tempfile::tempdir().unwrap();
        let r = head(&db(d.path()), "users", 2).unwrap();
        assert_eq!(r.columns, ["id", "name", "e mail", "blob_col"]);
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0][1].as_deref(), Some("Олена"));
        assert_eq!(r.rows[0][3].as_deref(), Some("<blob 2 bytes>"));
        assert_eq!(r.rows[1][1], None);
    }

    #[test]
    fn not_a_database() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.db");
        std::fs::write(&p, b"this is not sqlite, just text that is long enough").unwrap();
        assert!(read_schema(&p).is_err());
    }
}
