//! End-to-end tests for M8: MySQL dumps, the config file and the MongoDB sink.
//!
//! Fixtures come from `tests/gen/gen_m8.py`; `tests/gen/parity_m8.py` wrote parity.json, what
//! the draft `mysqldump_person_to_sqlite.py` makes of `person.sql`.

use std::fs::File;
use std::path::{Path, PathBuf};

use arrow::array::{Array, ArrayRef};
use arrow::util::display::array_value_to_string;
use assert_cmd::Command;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use predicates::prelude::*;
use predicates::str::contains;
use serde_json::{Value, json};

fn sheen() -> Command {
    let mut c = Command::cargo_bin("sheen").unwrap();
    c.env("SHEEN_HISTORY", "off").env("SHEEN_CONFIG", "off");
    c
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/m8")
        .join(name)
}

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// Column types and rows; every value as text, NULL as `None`.
fn read(p: &Path) -> (Vec<String>, Vec<Vec<Option<String>>>) {
    let b = ParquetRecordBatchReaderBuilder::try_new(File::open(p).unwrap()).unwrap();
    let types = b
        .schema()
        .fields()
        .iter()
        .map(|f| format!("{}:{}", f.name(), f.data_type()))
        .collect();
    let value =
        |c: &ArrayRef, r: usize| (!c.is_null(r)).then(|| array_value_to_string(c, r).unwrap());
    let mut rows = Vec::new();
    for b in b.build().unwrap() {
        let b = b.unwrap();
        for r in 0..b.num_rows() {
            rows.push(b.columns().iter().map(|c| value(c, r)).collect());
        }
    }
    (types, rows)
}

fn row(values: &[&str]) -> Vec<Option<String>> {
    values
        .iter()
        .map(|v| (*v != "NULL").then(|| v.to_string()))
        .collect()
}

fn names(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

// ------------------------------------------------------------------------------- MySQL

#[test]
fn mysql_matches_the_draft() {
    let want: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture("parity.json")).unwrap()).unwrap();
    let want: Vec<Vec<Option<String>>> = want["person"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let r = r.as_array().unwrap().iter();
            r.map(|v| match v {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                v => Some(v.to_string()),
            })
            .collect()
        })
        .collect();
    assert_eq!(want.len(), 298);
    let d = dir();
    for threads in ["1", "6"] {
        let out = d.path().join(format!("{threads}.parquet"));
        sheen()
            .args(["convert", "-t", threads, "-o"])
            .args([&out, &fixture("person.sql")])
            .assert()
            .success()
            .stderr(contains("298 rows, 8 columns, 2 rejected rows"));
        let (types, rows) = read(&out);
        assert_eq!(types[0], "col_1:Int64");
        assert_eq!(types[5], "col_6:Utf8");
        assert_eq!(rows, want);
    }
}

#[test]
fn mysql_every_table_with_its_declared_types() {
    let d = dir();
    let out = d.path().join("shop/");
    sheen()
        .args(["convert", "-o"])
        .args([&out, &fixture("shop.sql")])
        .assert()
        .success();
    assert_eq!(
        names(&out),
        [
            "archive.orders.parquet",
            "empty.parquet",
            "orders.parquet",
            "users.parquet",
            "users.parquet.rejects"
        ]
    );
    let (types, rows) = read(&out.join("users.parquet"));
    assert_eq!(
        types,
        [
            "id:UInt64",
            "name:Utf8",
            "age:Int64",
            "balance:Float64",
            "exact:Utf8",
            "zip:Utf8",
            "active:Int64",
            "avatar:Binary",
            "kind:Utf8",
            "created:Utf8"
        ]
    );
    assert_eq!(
        rows,
        [
            row(&[
                "1",
                "Олена 'О'",
                "30",
                "10.5",
                "12345678901234567890.0123456789",
                "00042",
                "1",
                "89504e47",
                "a",
                "2024-01-02 03:04:05"
            ]),
            row(&[
                "18446744073709551615",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "b;",
                "NULL"
            ]),
            row(&["3", "old", "300", "1.0", "1", "1", "0", "", "a", "NULL"]),
            row(&[
                "5", "by name", "NULL", "NULL", "NULL", "NULL", "NULL", "NULL", "NULL", "NULL"
            ]),
        ]
    );
    let rejects = std::fs::read_to_string(out.join("users.parquet.rejects")).unwrap();
    assert!(rejects.starts_with("27\tcolumn age: "), "{rejects}");
    assert!(read(&out.join("empty.parquet")).1.is_empty());
    assert_eq!(read(&out.join("orders.parquet")).1.len(), 3);
    assert_eq!(read(&out.join("archive.orders.parquet")).1, [row(&["7"])]);

    // `--all-text` has room for every value.
    let text = d.path().join("text/");
    sheen()
        .args(["convert", "--all-text", "-o"])
        .args([&text, &fixture("shop.sql")])
        .assert()
        .success();
    let rows = read(&text.join("users.parquet")).1;
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[3][2].as_deref(), Some("x"));
}

#[test]
fn mysql_tables_are_listed_and_chosen() {
    let d = dir();
    sheen()
        .args(["convert", "-j", "--list-tables"])
        .arg(fixture("shop.sql"))
        .assert()
        .success()
        .stdout(contains("archive.orders").and(contains("\"rows\":5")));
    let one = d.path().join("one.parquet");
    let convert = |table: &str| {
        let mut c = sheen();
        c.args(["convert", "--force", "--table", table, "-o"])
            .args([&one, &fixture("shop.sql")]);
        c.assert()
    };
    convert("ARCHIVE.orders").success();
    assert_eq!(read(&one).1, [row(&["7"])]);
    convert("nope")
        .failure()
        .stderr(contains("no table nope; the dump has users, empty, orders"));
    convert("orders").failure().stderr(contains("one table"));
    // A failed run leaves the file of the run before, and nothing half-written.
    assert_eq!(names(d.path()), ["one.parquet"]);
    assert_eq!(read(&one).1, [row(&["7"])]);
}

#[test]
fn mysql_schema() {
    let d = dir();
    let sql = "-- MySQL dump 10.13\n\
        CREATE TABLE `users` (\n  `id` int(11) unsigned NOT NULL,\n  \
        `kind` enum('a','b') DEFAULT 'a',\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB;\n\
        INSERT INTO `users` VALUES (1,'a'),(2,'b');\n\
        INSERT INTO `named` (`k`, `v`) VALUES (1,'x');\n\
        INSERT INTO `bare` VALUES (1);\n";
    std::fs::write(d.path().join("a.sql"), sql).unwrap();
    let mut gz = flate2::write::GzEncoder::new(
        File::create(d.path().join("b.sql.gz")).unwrap(),
        flate2::Compression::fast(),
    );
    std::io::Write::write_all(&mut gz, sql.as_bytes()).unwrap();
    gz.finish().unwrap();
    let run = |args: &[&str]| {
        let out = sheen().current_dir(&d).arg("schema").args(args).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    let human = run(&["a.sql"]);
    let (first, rest) = human.split_once('\n').unwrap();
    assert!(first.contains("MySQL dump · 3 tables"), "{first}");
    assert_eq!(
        rest,
        "  users · 2 rows\n\
         \x20    1  id    int(11) unsigned  NOT NULL\n\
         \x20    2  kind  enum('a','b')\n\
         \x20 named · 1 row\n\
         \x20    1  k  ?\n\
         \x20    2  v  ?\n\
         \x20 bare · 1 row\n\
         \x20       (the dump doesn't name its columns)\n"
    );

    let v: Value = serde_json::from_str(&run(&["b.sql.gz", "-j", "--filter", "ENUM"])).unwrap();
    assert_eq!(v["kind"], "mysql");
    assert_eq!(
        v["tables"],
        json!([{"name": "users", "rows": 2, "columns": [
            {"name": "kind", "declared_type": "enum('a','b')", "nullable": true}
        ]}])
    );
}

#[test]
fn mysql_gz_code_page_parts_and_the_suggested_command() {
    let d = dir();
    std::fs::copy(fixture("cp1251.sql"), d.path().join("old.sql")).unwrap();
    // `analyze` says what to run; running it works.
    let out = sheen()
        .current_dir(&d)
        .args(["analyze", "old.sql"])
        .assert()
        .success()
        .stdout(contains("MySQL dump").and(contains("t: 40 rows")))
        .get_output()
        .stdout
        .clone();
    let out = String::from_utf8(out).unwrap();
    let cmd = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("sheen "))
        .unwrap();
    sheen()
        .current_dir(&d)
        .args(cmd.split_whitespace())
        .assert()
        .success();
    let (_, rows) = read(&d.path().join("old_parquet/t.parquet"));
    assert_eq!(rows.len(), 40);
    assert_eq!(rows[0], row(&["1", "Привет, мир"]));

    // Compressed and in parts, next to the input.
    let mut gz = flate2::write::GzEncoder::new(
        File::create(d.path().join("new.sql.gz")).unwrap(),
        flate2::Compression::fast(),
    );
    std::io::copy(&mut File::open(fixture("cp1251.sql")).unwrap(), &mut gz).unwrap();
    gz.finish().unwrap();
    let mut c = sheen();
    c.current_dir(&d)
        .args(["convert", "new.sql.gz", "--partition-rows", "15"]);
    c.assert().success();
    assert_eq!(
        names(&d.path().join("new_parquet")),
        ["t_0.parquet", "t_1.parquet", "t_2.parquet"]
    );
    c.assert().failure().stderr(contains("--force"));
    c.arg("--resume")
        .assert()
        .failure()
        .stderr(contains("--resume"));
}

#[test]
fn mysql_several_dumps_of_one_table() {
    let d = dir();
    let create = "CREATE TABLE `t` (`id` int);\n";
    for (n, text) in [
        ("a.sql", format!("{create}INSERT INTO `t` VALUES (1);\n")),
        (
            "b.sql",
            format!("{create}INSERT INTO `t` VALUES (2),('x');\n"),
        ),
        ("c.sql", "CREATE TABLE `t` (`id` text);\n".to_string()),
    ] {
        std::fs::write(d.path().join(n), text).unwrap();
    }
    let run = |files: &[&str]| {
        let mut c = sheen();
        c.current_dir(&d)
            .args(["convert", "--force", "-o", "out/"])
            .args(files);
        c.assert()
    };
    run(&["a.sql", "b.sql"]).success();
    let out = d.path().join("out");
    assert_eq!(read(&out.join("t.parquet")).1, [row(&["1"]), row(&["2"])]);
    let rejects = std::fs::read_to_string(out.join("t.parquet.rejects")).unwrap();
    assert!(rejects.starts_with("b.sql:2\t"), "{rejects}");
    run(&["a.sql", "c.sql"])
        .failure()
        .stderr(contains("defined twice"));
}

// ------------------------------------------------------------------------------ config

#[test]
fn config_file() {
    let d = dir();
    let config = d.path().join("config.yaml");
    std::fs::write(d.path().join("a.csv"), "id,n\n1,2\n").unwrap();
    std::fs::write(
        &config,
        "silent: true\nconvert:\n  all_text: true\n  force: true\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let mut c = sheen();
        c.current_dir(&d)
            .env("SHEEN_CONFIG", &config)
            .args(["convert", "a.csv"])
            .args(args);
        c.assert()
    };
    let types = || read(&d.path().join("a.parquet")).0;
    run(&[]).success().stderr("");
    assert_eq!(types(), ["id:Utf8", "n:Utf8"]);
    // Also over an existing file: `force`.
    run(&[]).success();
    run(&["--no-config"]).failure().stderr(contains("--force"));
    run(&["--no-config", "--force"]).success();
    assert_eq!(types(), ["id:Int64", "n:Int64"]);

    std::fs::write(&config, "convert:\n  colour: red\n").unwrap();
    run(&[])
        .failure()
        .stderr(contains("config.yaml").and(contains("convert.colour: no such setting")));
    std::fs::remove_file(&config).unwrap();
    run(&[]).failure().stderr(contains("no such file"));
}

// ----------------------------------------------------------------------------- MongoDB

/// Needs a server: `SHEEN_TEST_MONGO_URI`. Writes to a database of its own.
#[cfg(feature = "mongo")]
#[test]
#[ignore = "needs a MongoDB server"]
fn mongo_upserts() {
    use sheen_formats::mongo::Mongo;
    use sheen_formats::mongo::bson::doc;

    let uri = std::env::var("SHEEN_TEST_MONGO_URI").expect("SHEEN_TEST_MONGO_URI");
    let db = format!("sheen_test_{}", std::process::id());
    let m7 = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/m7");
    let d = dir();
    let run = |args: &[&str], file: &Path| {
        let mut c = sheen();
        // The address comes from `.env`.
        c.current_dir(&d)
            .env_remove("MONGO_URI")
            .args(args)
            .args(["--mongo-db", &db])
            .arg(file);
        c.assert().success()
    };
    std::fs::write(d.path().join(".env"), format!("MONGO_URI=\"{uri}\"\n")).unwrap();

    let torrent = m7.join("v1.torrent");
    let listing = run(&["torrent", "-j"], &torrent)
        .get_output()
        .stdout
        .clone();
    let files: Vec<Value> = String::from_utf8(listing)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let n = files.len();
    assert!(n > 0);
    run(&["torrent"], &torrent).stderr(contains(format!(
        "{db}.torrent_files: 0 inserted, {n} already there"
    )));
    let coll = Mongo::open(&uri, &db, "torrent_files", &[]).unwrap();
    for f in &files {
        let filter = doc! {
            "info_hash": f["info_hash"].as_str(),
            "path": f["path"].as_str(),
            "size_bytes": f["size_bytes"].as_i64(),
            "magnet": f["magnet"].as_str(),
        };
        let found = coll.update_all(filter, doc! { "$set": { "seen": true } });
        assert_eq!(found.unwrap(), 1, "{f}");
    }

    let csv = d.path().join("a.csv");
    std::fs::write(&csv, "id,name\n1,x\n2,y\n").unwrap();
    sheen().arg("convert").arg(&csv).assert().success();
    let parquet = d.path().join("a.parquet");
    run(&["analyze"], &parquet).stderr(contains("parquet_files: 1 inserted, 0 already there"));
    run(&["analyze"], &parquet).stderr(contains("parquet_files: 0 inserted, 1 already there"));
    let coll = Mongo::open(&uri, &db, "parquet_files", &[]).unwrap();
    let filter = doc! { "columns.name": "name", "num_rows": 2, "file_name": "a.parquet" };
    let found = coll.update_all(filter, doc! { "$set": { "seen": true } });
    assert_eq!(found.unwrap(), 1);
}

/// The address may hold a password, so no message shows it.
#[cfg(feature = "mongo")]
#[test]
fn mongo_address_stays_out_of_messages() {
    let m7 = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/m7");
    sheen()
        .args(["torrent", "--mongo-db", "x", "--mongo-uri"])
        .arg("mongodb://user:hunter2@localhost:notaport")
        .arg(m7.join("v1.torrent"))
        .assert()
        .failure()
        .stderr(contains("MongoDB").and(contains("hunter2").not()));
}

#[test]
fn json_of_analyze_names_the_tables() {
    let out = sheen()
        .args(["analyze", "-j"])
        .arg(fixture("shop.sql"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["tables"][0]["name"], json!("users"));
    assert_eq!(v["tables"][0]["columns"], json!(10));
}
