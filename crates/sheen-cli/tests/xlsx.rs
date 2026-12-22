//! Excel workbooks. The fixtures come from `tests/gen/make_xlsx.py`.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/xlsx")
        .join(name)
}

fn folder() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    for f in ["messy.xlsx", "single.xlsx"] {
        std::fs::copy(fixture(f), d.path().join(f)).unwrap();
    }
    d
}

fn sheen(dir: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("sheen")
        .unwrap()
        .current_dir(dir)
        .env("SHEEN_HISTORY", "off")
        .env("SHEEN_CONFIG", "off")
        .args(args)
        .assert()
}

fn rows(dir: &Path, file: &str) -> Vec<Value> {
    let out = sheen(dir, &["head", file, "-n", "100", "-j"]).success();
    String::from_utf8(out.get_output().stdout.clone())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn every_sheet_with_data_is_converted() {
    let d = folder();
    sheen(d.path(), &["convert", "messy.xlsx"])
        .success()
        .stderr(predicate::str::contains("header on row 4 (2 rows above"))
        .stderr(predicate::str::contains("sheet \"empty\" is empty"));
    let r = rows(d.path(), "messy_parquet/Клієнти 2024.parquet");
    assert_eq!(r.len(), 4);
    assert_eq!(r[0]["Ім'я"], "Олена Ґудзь");
    assert_eq!(r[0]["Телефон"], 380_000_000_001_i64);
    assert_eq!(r[0]["Дата народження"], "1990-01-02");
    assert_eq!(r[1]["Сума, грн"], 20.0);
    assert_eq!(r[0]["Активний"], true);
    // Text and numbers in one column stay as they are, as text.
    assert_eq!((&r[0]["Код"], &r[1]["Код"]), (&"007".into(), &"42".into()));
    assert_eq!(r[0]["Час"], "09:30:00");
    assert_eq!(r[1]["col_9"], "примітка");
    assert_eq!(r[2]["Ім'я"], "'Лапка\" <&>");
    assert!(r[2].get("Сума, грн").is_none_or(Value::is_null)); // #N/A
    assert_eq!(r[3]["Ім'я"], "два\nрядки");

    let e = rows(d.path(), "messy_parquet/Events.parquet");
    assert_eq!(e.len(), 4); // the repeated header is not a row
    assert_eq!(e[1]["when"], "2024-01-02 12:00:00");
    assert_eq!(e[1]["took"], "30:01:00");
    assert_eq!(e[3]["col_1"], 3);
    assert_eq!(rows(d.path(), "messy_parquet/secret.parquet").len(), 3);
}

#[test]
fn targets_and_choice_of_sheets() {
    let d = folder();
    sheen(d.path(), &["convert", "single.xlsx"]).success();
    assert_eq!(rows(d.path(), "single.parquet")[2]["name"], "name 3");
    sheen(d.path(), &["convert", "messy.xlsx", "-o", "x.parquet"])
        .failure()
        .stderr(predicate::str::contains("give --sheet NAME"));
    let one = ["--sheet", "secret", "--names", "a,b", "-o", "x.parquet"];
    sheen(d.path(), &[&["convert", "messy.xlsx"], &one[..]].concat()).success();
    assert_eq!(rows(d.path(), "x.parquet")[1]["b"], 1.5);
    sheen(d.path(), &["convert", "messy.xlsx", "--sheet", "nope"])
        .failure()
        .stderr(predicate::str::contains("there are: Клієнти 2024, Events"));
    sheen(
        d.path(),
        &["convert", "single.xlsx", "messy.xlsx", "-o", "out/"],
    )
    .success();
    assert!(d.path().join("out/single.parquet").is_file());
    assert!(d.path().join("out/messy_parquet/Events.parquet").is_file());
}

#[test]
fn parts_and_resume_give_the_same_rows() {
    let d = folder();
    let base = ["convert", "single.xlsx", "--partition-rows", "1", "-o"];
    sheen(d.path(), &[&base[..], &["a.parquet"]].concat()).success();
    Command::cargo_bin("sheen")
        .unwrap()
        .current_dir(d.path())
        .env("SHEEN_HISTORY", "off")
        .env("SHEEN_CONFIG", "off")
        .env("SHEEN_TEST_ABORT_AFTER_PARTS", "1")
        .args([&base[..], &["b.parquet"]].concat())
        .assert()
        .failure();
    sheen(d.path(), &[&base[..], &["b.parquet", "--resume"]].concat())
        .success()
        .stderr(predicate::str::contains("continued an interrupted run"));
    for n in 0..3 {
        let read = |x: &str| rows(d.path(), &format!("{x}_{n}.parquet"));
        assert_eq!(read("a"), read("b"));
        assert_eq!(read("a").len(), 1);
    }
}

#[test]
fn reports() {
    let d = folder();
    let out = sheen(d.path(), &["analyze", "messy.xlsx", "-j"]).success();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["kind"], "xlsx");
    assert_eq!(v["sheets"].as_array().unwrap().len(), 3);
    assert_eq!(v["sheets"][0]["header_row"], 4);
    assert_eq!(v["sheets"][0]["error_cells"], 1);
    assert_eq!(v["sheets"][2]["hidden"], true);
    assert_eq!(v["empty_sheets"][0], "empty");
    sheen(d.path(), &["schema", "messy.xlsx", "--filter", "дата"])
        .success()
        .stdout(predicate::str::contains("4  Дата народження  Utf8"));
    sheen(
        d.path(),
        &["head", "messy.xlsx", "--sheet", "Events", "-n", "1"],
    )
    .success()
    .stdout(predicate::str::contains("30:00:00").and(predicate::str::contains("30:01").not()));
    sheen(d.path(), &["convert", "messy.xlsx", "--list-tables"])
        .success()
        .stdout(predicate::str::contains("hidden"));
}

#[test]
fn recognized_by_content_and_clear_errors() {
    let d = folder();
    let p = |n: &str| d.path().join(n);
    std::fs::copy(p("single.xlsx"), p("renamed.dat")).unwrap();
    sheen(d.path(), &["convert", "renamed.dat"]).success();
    assert_eq!(rows(d.path(), "renamed.parquet").len(), 3);
    let whole = std::fs::read(p("messy.xlsx")).unwrap();
    std::fs::write(p("cut.xlsx"), &whole[..3000]).unwrap();
    std::fs::write(p("old.xls"), b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1 and more").unwrap();
    for (file, says) in [
        ("cut.xlsx", "damaged or cut off"),
        ("old.xls", "save it as .xlsx"),
    ] {
        sheen(d.path(), &["convert", file])
            .failure()
            .stderr(predicate::str::contains(says));
    }
}
