//! End-to-end tests for M2: `schema`, `head` and `analyze` on Parquet and SQLite files.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

fn sheen() -> Command {
    let mut c = Command::cargo_bin("sheen").unwrap();
    c.env("SHEEN_HISTORY", "off").env("SHEEN_CONFIG", "off");
    c
}

fn parquet(dir: &Path, rows: usize) -> PathBuf {
    let p = dir.join("data.parquet");
    sheen_formats::test_util::write_parquet(&p, rows);
    p
}

fn sqlite(dir: &Path) -> PathBuf {
    let p = dir.join("app.db");
    let c = rusqlite::Connection::open(&p).unwrap();
    c.execute_batch(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email VARCHAR(80));
         INSERT INTO users VALUES (1, 'Олена', 'o@x.test'), (2, NULL, 'b@x.test'), (3, 'Ivan', 'i@x.test');
         CREATE TABLE logins (user_id INTEGER, at TEXT);
         INSERT INTO logins VALUES (1, '2024-01-01');
         CREATE VIEW v_names AS SELECT name FROM users;",
    )
    .unwrap();
    p
}

fn json_lines(out: &[u8]) -> Vec<Value> {
    String::from_utf8(out.to_vec())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn schema_of_parquet() {
    let d = tempfile::tempdir().unwrap();
    let p = parquet(d.path(), 1000);
    sheen()
        .arg("schema")
        .arg(&p)
        .assert()
        .success()
        .stdout(predicate::str::contains("1,000 rows · 9 columns"))
        .stdout(predicate::str::contains("id      BIGINT  NOT NULL"))
        .stdout(predicate::str::contains(
            "emails  STRUCT(email VARCHAR, \"is primary\" BOOLEAN)[]",
        ));
    let out = sheen()
        .args(["schema", "--filter", "VARCHAR", "-j"])
        .arg(&p)
        .output()
        .unwrap();
    let v = &json_lines(&out.stdout)[0];
    assert_eq!(v["kind"], "parquet");
    assert_eq!(v["num_rows"], 1000);
    let names: Vec<&str> = v["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["name", "emails", "tags"]);
}

#[test]
fn schema_of_sqlite_and_of_many_files() {
    let d = tempfile::tempdir().unwrap();
    let db = sqlite(d.path());
    let p = parquet(d.path(), 10);
    sheen()
        .arg("schema")
        .arg(&db)
        .assert()
        .success()
        .stdout(predicate::str::contains("SQLite · 2 tables · 1 view"))
        .stdout(predicate::str::contains("email  VARCHAR(80)"));
    // A folder: both files, one JSON line each.
    let out = sheen()
        .args(["schema", "-j"])
        .arg(d.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let kinds: Vec<String> = json_lines(&out.stdout)
        .iter()
        .map(|v| v["kind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["sqlite", "parquet"]);
    assert!(p.exists());
}

#[test]
fn schema_of_text_is_an_error() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("x.csv");
    std::fs::write(&t, "a,b\n1,2\n").unwrap();
    sheen()
        .arg("schema")
        .arg(&t)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("try `sheen analyze`"));
}

#[test]
fn head_of_parquet() {
    let d = tempfile::tempdir().unwrap();
    let p = parquet(d.path(), 250_000);
    let out = sheen()
        .args(["head", "-n", "3", "-j"])
        .arg(&p)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let rows = json_lines(&out.stdout);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["id"], 0);
    assert_eq!(rows[2]["emails"][0]["email"], "u2@mail.test");
    // Not a terminal: always the table.
    sheen()
        .args(["head", "-n", "2"])
        .arg(&p)
        .assert()
        .success()
        .stdout(predicate::str::contains("| id |"))
        .stdout(predicate::str::contains("u1@mail.test"));
}

#[test]
fn head_of_sqlite() {
    let d = tempfile::tempdir().unwrap();
    let db = sqlite(d.path());
    sheen()
        .args(["head", "-n", "2"])
        .arg(&db)
        .assert()
        .success()
        .stdout(predicate::str::contains("-- users"))
        .stdout(predicate::str::contains("Олена"))
        .stdout(predicate::str::contains("NULL"))
        .stdout(predicate::str::contains("-- v_names"));
    let out = sheen()
        .args(["head", "-j", "--table", "users"])
        .arg(&db)
        .output()
        .unwrap();
    let rows = json_lines(&out.stdout);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["_table"], "users");
    assert_eq!(rows[0]["name"], "Олена");
    sheen()
        .args(["head", "--table", "nope"])
        .arg(&db)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no such table"));
}

#[test]
fn analyze_parquet_reads_the_footer_only() {
    let d = tempfile::tempdir().unwrap();
    let p = parquet(d.path(), 300_000);
    let size = std::fs::metadata(&p).unwrap().len();
    let out = sheen().arg("analyze").arg(&p).arg("-j").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let v = &json_lines(&out.stdout)[0];
    assert_eq!(v["kind"], "parquet");
    assert_eq!(v["num_rows"], 300_000);
    assert_eq!(v["codecs"][0], "zstd");
    assert_eq!(v["encoding"]["blob_columns"][0], "raw");
    let read = v["bytes_read"].as_u64().unwrap();
    assert!(read < 64 << 10 && read * 50 < size, "read {read} of {size}");
    sheen()
        .arg("analyze")
        .arg(&p)
        .assert()
        .success()
        .stdout(predicate::str::contains("300,000 in 3 row groups"))
        .stdout(predicate::str::contains("(the footer only)"))
        .stdout(predicate::str::contains("1 BLOB column holds raw bytes"));
}

#[test]
fn analyze_sqlite() {
    let d = tempfile::tempdir().unwrap();
    let db = sqlite(d.path());
    let out = sheen().arg("analyze").arg(&db).arg("-j").output().unwrap();
    let v = &json_lines(&out.stdout)[0];
    assert_eq!(v["kind"], "sqlite");
    assert_eq!(v["encoding"]["name"], "UTF-8");
    assert_eq!(v["tables"].as_array().unwrap().len(), 3);
    assert!(v["commands"][0].as_str().unwrap().contains("app_parquet"));
    sheen()
        .arg("analyze")
        .arg(&db)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "users: id INTEGER, name TEXT, email VARCHAR(80)",
        ))
        .stdout(predicate::str::contains("v_names (view): name"));
}

#[test]
fn compressed_parquet_must_be_unpacked() {
    use std::io::Write;
    let d = tempfile::tempdir().unwrap();
    let p = parquet(d.path(), 10);
    let gz = d.path().join("data.parquet.gz");
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(&std::fs::read(&p).unwrap()).unwrap();
    std::fs::write(&gz, e.finish().unwrap()).unwrap();
    sheen()
        .arg("schema")
        .arg(&gz)
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "compressed with gzip; unpack it first",
        ));
}

#[test]
fn fix_utf8_refuses_parquet() {
    let d = tempfile::tempdir().unwrap();
    let p = parquet(d.path(), 10);
    sheen()
        .arg("fix-utf8")
        .arg(&p)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("works on text files"));
}
