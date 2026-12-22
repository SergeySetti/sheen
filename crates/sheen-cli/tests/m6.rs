//! End-to-end tests for M6: `sheet`, `history` and `@N`.
//!
//! The sheets of the fixture files are snapshots (`tests/snapshots/`); after a wanted change,
//! `cargo insta review`, or run with `INSTA_UPDATE=always`. `every_query_runs_in_duckdb`
//! needs `duckdb` on PATH, so it is ignored by default:
//! `cargo test -p sheen-cli --test m6 -- --ignored`.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, Int64Array, RecordBatch, StringArray, StructArray};
use arrow::datatypes::{DataType, Field};
use assert_cmd::Command;
use parquet::arrow::ArrowWriter;
use predicates::prelude::*;
use serde_json::Value;
use tempfile::TempDir;

/// sheen with its history in `dir`, run from there.
fn sheen(dir: &TempDir) -> Command {
    let mut c = Command::cargo_bin("sheen").unwrap();
    c.env("SHEEN_CONFIG", "off")
        .env("SHEEN_HISTORY", dir.path().join("h/history.json"))
        .current_dir(dir.path());
    c
}

fn fixture(name: &str) -> PathBuf {
    dunce::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures"))
        .unwrap()
        .join(name)
        // One kind of separator, as sheen shows it.
        .components()
        .collect()
}

fn stdout(c: &mut Command) -> String {
    String::from_utf8(c.assert().success().get_output().stdout.clone()).unwrap()
}

/// The sheet of a file, with its folder replaced by `DIR`.
fn sheet(dir: &TempDir, file: &Path, args: &[&str]) -> String {
    let out = stdout(sheen(dir).arg("sheet").arg(file).args(args));
    let folder = file.parent().unwrap().display().to_string();
    out.replace(&folder, "DIR").replace("DIR\\", "DIR/")
}

fn history(dir: &TempDir) -> Vec<Value> {
    stdout(sheen(dir).args(["history", "-j"]))
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// A Parquet file whose name and columns need every kind of quoting.
fn nasty(dir: &TempDir) -> PathBuf {
    let text = |v: &str| Arc::new(StringArray::from(vec![v])) as ArrayRef;
    let b = RecordBatch::try_from_iter([
        ("Имя", text("Иван")),
        ("order", text("50%_off")),
        ("it's", text("x")),
        ("a\nDROP TABLE t; --", text("y")),
        ("q\"uote", Arc::new(Int64Array::from(vec![7])) as ArrayRef),
        (
            "raw",
            Arc::new(BinaryArray::from(vec![b"\xff\x00".as_slice()])) as ArrayRef,
        ),
        (
            "geo",
            Arc::new(StructArray::from(vec![(
                Arc::new(Field::new("city", DataType::Utf8, true)),
                text("Kyiv"),
            )])) as ArrayRef,
        ),
    ])
    .unwrap();
    let p = std::path::absolute(dir.path())
        .unwrap()
        .join("it's [1].parquet");
    let mut w = ArrowWriter::try_new(File::create(&p).unwrap(), b.schema(), None).unwrap();
    w.write(&b).unwrap();
    w.close().unwrap();
    p
}

#[test]
fn sheets_of_the_fixtures() {
    let d = TempDir::new().unwrap();
    insta::assert_snapshot!(
        "people_1",
        sheet(&d, &fixture("m5/people_1.parquet"), &["--no-history"])
    );
    insta::assert_snapshot!(
        "people_10_terms",
        sheet(
            &d,
            &fixture("m5/people_10.parquet"),
            &["o'neil", "50%", "-c", "source", "-u", "name,id"]
        )
    );
}

#[test]
fn sheet_quotes_names_and_terms() {
    let d = TempDir::new().unwrap();
    let out = sheet(&d, &nasty(&d), &["иван", "a.b"]);
    // The size and the writer in the header change with the parquet crate.
    let (_, body) = out.split_once("\n\n").unwrap();
    insta::assert_snapshot!("nasty", body);
    // The line break in a column name must not start a statement.
    assert!(
        !body
            .lines()
            .any(|l| l.starts_with("DROP") && !l.contains('"'))
    );
}

#[test]
fn sheet_options() {
    let d = TempDir::new().unwrap();
    let f = fixture("m5/people_1.parquet");
    let one = sheet(&d, &f, &["-s", "basics"]);
    assert_eq!(one.matches("-- ▶").count(), 1, "{one}");

    // JSON holds the same text.
    let v: Value = serde_json::from_str(&stdout(
        sheen(&d).arg("sheet").arg(&f).args(["-s", "basics", "-j"]),
    ))
    .unwrap();
    assert_eq!(v["sections"][0]["section"], "basics");
    assert!(one.ends_with(v["sections"][0]["text"].as_str().unwrap()));

    // -o writes the same sheet, and needs --force to overwrite.
    let to_file = |force: bool| {
        let mut c = sheen(&d);
        c.arg("sheet").arg(&f).args(["-o", "s.sql"]);
        if force {
            c.arg("--force");
        }
        c.assert()
    };
    to_file(false).success().stdout("");
    assert!(d.path().join("s.sql").is_file());
    to_file(false)
        .code(1)
        .stderr(predicate::str::contains("--force"));
    to_file(true).success();

    // Columns: any case if it fits one, else a hint.
    assert!(sheet(&d, &f, &["-c", "CITY"]).contains("contains(city, 'foo')"));
    sheen(&d)
        .arg("sheet")
        .arg(&f)
        .args(["-c", "cit"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("did you mean city?"));
}

#[test]
fn sheet_of_text_names_the_convert_command() {
    let d = TempDir::new().unwrap();
    sheen(&d)
        .arg("sheet")
        .arg(fixture("m1/utf8.csv"))
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("sheen convert"));
    sheen(&d).args(["sheet", "none.parquet"]).assert().code(1);
    assert!(history(&d).is_empty());
}

#[test]
fn run_without_duckdb_says_so() {
    let d = TempDir::new().unwrap();
    sheen(&d)
        .env("PATH", d.path())
        .arg("sheet")
        .arg(fixture("m5/people_1.parquet"))
        .arg("--run")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("`duckdb` executable on PATH"));
}

#[test]
fn history_and_at_n() {
    let d = TempDir::new().unwrap();
    let (csv, pq) = (fixture("m1/utf8.csv"), fixture("m5/people_1.parquet"));
    assert!(history(&d).is_empty());
    sheen(&d).arg("analyze").arg(&csv).assert().success();
    sheen(&d).arg("analyze").arg(&pq).assert().success();
    let h = history(&d);
    assert_eq!(h.len(), 2);
    assert_eq!((&h[0]["n"], &h[0]["kind"]), (&1.into(), &"parquet".into()));
    assert_eq!(h[1]["kind"], "csv");
    assert_eq!(h[0]["path"], pq.display().to_string());

    // @N gives what the path gives, in every command that takes one.
    for args in [&["schema", "-j"][..], &["head", "-j"], &["analyze", "-j"]] {
        let by = |p: &str| stdout(sheen(&d).args(args).arg(p));
        assert_eq!(by("@1"), by(pq.to_str().unwrap()), "{args:?}");
    }
    sheen(&d)
        .args(["fix-utf8", "@2", "-o", "x.csv"])
        .assert()
        .success();
    sheen(&d)
        .args(["convert", "@2", "-o", "x.parquet"])
        .assert()
        .success();
    let hits = stdout(sheen(&d).args(["search", "@1", "gmail", "-j", "-n", "1"]));
    assert_eq!(hits.lines().count(), 1);

    // A sheet moves its file up and remembers its choices, which `analyze` keeps.
    sheen(&d)
        .args(["sheet", "@1", "alice", "bob", "-c", "city"])
        .assert()
        .success();
    sheen(&d).args(["analyze", "@1"]).assert().success();
    let again = stdout(sheen(&d).args(["sheet", "@1", "-s", "exact"]));
    assert!(again.contains("contains(city, 'alice')"), "{again}");
    assert_eq!(history(&d).len(), 2);

    let human = stdout(sheen(&d).args(["history", "-n", "1"]));
    assert!(
        human.starts_with("@1   people_1.parquet  (just now)"),
        "{human}"
    );
    assert!(human.contains("sheet: alice / bob in city"), "{human}");

    // Out of range: an error, but the other inputs are still done; stdin is not read.
    sheen(&d)
        .args(["schema", "@9"])
        .arg(&pq)
        .assert()
        .code(1)
        .stdout(predicate::str::contains("people_1.parquet"))
        .stderr(predicate::str::contains("the history has 2 entries"));
    sheen(&d)
        .args(["schema", "@0"])
        .write_stdin("nothing")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("nothing").not());

    sheen(&d).args(["history", "--clear"]).assert().success();
    assert!(history(&d).is_empty());
}

#[test]
fn history_leaves_out_folders_and_no_history() {
    let d = TempDir::new().unwrap();
    let f = fixture("m5/people_1.parquet");
    sheen(&d)
        .arg("analyze")
        .arg(fixture("m5"))
        .assert()
        .success();
    for cmd in ["analyze", "sheet"] {
        sheen(&d)
            .arg(cmd)
            .arg(&f)
            .arg("--no-history")
            .assert()
            .success();
        sheen(&d)
            .env("SHEEN_HISTORY", "off")
            .env("SHEEN_CONFIG", "off")
            .arg(cmd)
            .arg(&f)
            .assert()
            .success();
    }
    assert!(history(&d).is_empty());
}

#[test]
fn broken_history_is_kept_and_only_a_note() {
    let d = TempDir::new().unwrap();
    let file = d.path().join("h/history.json");
    std::fs::create_dir(d.path().join("h")).unwrap();
    std::fs::write(&file, "not json").unwrap();
    sheen(&d)
        .arg("analyze")
        .arg(fixture("m1/utf8.csv"))
        .assert()
        .success()
        .stderr(predicate::str::contains("the history was not saved"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "not json");
    sheen(&d).arg("history").assert().code(1);
    sheen(&d).args(["history", "--clear"]).assert().success();
    assert!(history(&d).is_empty());
}

#[test]
#[ignore = "needs duckdb on PATH"]
fn every_query_runs_in_duckdb() {
    let d = TempDir::new().unwrap();
    let sections = [
        "basics", "wide", "exact", "all", "like", "regex", "multi", "save",
    ];
    // Read if the brackets in the nasty name are taken for a glob.
    std::fs::copy(
        fixture("m5/people_10.parquet"),
        d.path().join("it's 1.parquet"),
    )
    .unwrap();
    for f in [
        fixture("m5/people_1.parquet"),
        fixture("m5/people_10.parquet"),
        nasty(&d),
    ] {
        let mut c = sheen(&d);
        c.arg("sheet")
            .arg(&f)
            .args(["иван", "50%_o'ff", "--run", "--force"]);
        for s in sections {
            c.args(["-s", s]);
        }
        let out = stdout(&mut c);
        assert!(out.contains("CREATE OR REPLACE VIEW"), "{out}");
        assert!(d.path().join("found.csv").is_file());
        assert!(d.path().join("found.parquet").is_file());
    }
    // The nasty file came last: its one row matches the whole-word search in any case.
    let out = stdout(sheen(&d).args(["sheet", "@1", "--run", "-s", "regex"]));
    assert!(out.contains("Иван"), "{out}");
    // The files of `save` are not overwritten without --force.
    sheen(&d)
        .args(["sheet", "@1", "--run", "-s", "save"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("--force"));
}
