//! End-to-end tests for M4: `convert` of JSON (arrays and concatenated values), `--source-key`,
//! `--flatten`, SQLite, partitions and resume.
//!
//! Fixtures come from `tests/gen/gen_m4.py` (manifest.json) and `tests/gen/parity_m4.py`
//! (parity.json: what the Python drafts and pandas produce). The milestone is done when a run
//! that is killed and run again with `--resume` writes the same bytes as one that is not.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::file::reader::{FileReader, SerializedFileReader};
use predicates::prelude::*;
use serde_json::{Map, Value};

fn sheen() -> Command {
    let mut c = Command::cargo_bin("sheen").unwrap();
    c.env("SHEEN_HISTORY", "off").env("SHEEN_CONFIG", "off");
    c
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/m4")
}

fn load(name: &str) -> Map<String, Value> {
    let p = fixtures().join(name);
    serde_json::from_str::<Value>(&std::fs::read_to_string(p).unwrap())
        .unwrap()
        .as_object()
        .unwrap()
        .clone()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_string())
        .collect()
}

/// Converts `input` with `extra` arguments, returns the JSON summary.
fn convert(input: &Path, extra: &[&str]) -> Value {
    let o = sheen()
        .arg("convert")
        .arg(input)
        .args(extra)
        .args(["-j", "--silent"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "{}: {}",
        input.display(),
        String::from_utf8_lossy(&o.stderr)
    );
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    v["convert"].clone()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// Every row of a Parquet file as a JSON object (nulls left out).
fn read_rows(p: &Path) -> (Vec<String>, Vec<Map<String, Value>>) {
    let r = ParquetRecordBatchReaderBuilder::try_new(File::open(p).unwrap())
        .unwrap()
        .build()
        .unwrap();
    let cols = arrow::array::RecordBatchReader::schema(&r)
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    let mut buf = Vec::new();
    {
        let mut w = arrow::json::LineDelimitedWriter::new(&mut buf);
        for b in r {
            w.write(&b.unwrap()).unwrap();
        }
        w.finish().unwrap();
    }
    let rows = String::from_utf8(buf)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Map<String, Value>>(l).unwrap())
        .collect();
    (cols, rows)
}

/// Same value, allowing for nested JSON text (ours) against structs and lists (pyarrow), and
/// blobs (hex, as Arrow writes them) against `{"hex": ...}`.
fn same(want: &Value, got: &Value) -> bool {
    match (want, got) {
        (Value::Number(w), Value::Number(g)) => w.as_f64() == g.as_f64(),
        (Value::Object(o), Value::String(g)) if o.contains_key("hex") => {
            o["hex"].as_str() == Some(g.as_str())
        }
        (Value::Object(_) | Value::Array(_), Value::String(g)) => {
            serde_json::from_str::<Value>(g).is_ok_and(|g| &g == want)
        }
        _ => want == got,
    }
}

fn check_values(name: &str, p: &Value, out: &Path, any_order: bool) {
    let (cols, rows) = read_rows(out);
    let want_cols = strings(&p["columns"]);
    let ours: Vec<&String> = cols.iter().filter(|c| *c != "_extra").collect();
    if any_order {
        let mut a: Vec<&String> = ours.clone();
        let mut b: Vec<&String> = want_cols.iter().collect();
        a.sort();
        b.sort();
        assert_eq!(a, b, "{name}: columns");
    } else {
        assert_eq!(
            ours,
            want_cols.iter().collect::<Vec<_>>(),
            "{name}: columns"
        );
    }
    assert_eq!(
        rows.len() as u64,
        p["rows"].as_u64().unwrap(),
        "{name}: rows"
    );
    for (i, (want, got)) in p["values"]
        .as_array()
        .unwrap()
        .iter()
        .zip(&rows)
        .enumerate()
    {
        for (k, c) in want_cols.iter().enumerate() {
            let g = got.get(c).unwrap_or(&Value::Null);
            assert!(
                same(&want[k], g),
                "{name} row {i} column {c}: want {} got {g}",
                want[k]
            );
        }
        assert!(
            got.get("_extra").is_none(),
            "{name} row {i}: _extra {got:?}"
        );
    }
}

#[test]
fn parity_with_python_drafts_and_pandas() {
    let manifest = load("manifest.json");
    let parity = load("parity.json");
    let d = tempfile::tempdir().unwrap();
    let mut checked = 0;
    for (name, e) in &manifest {
        let Some(p) = parity.get(name) else { continue };
        let out = d.path().join(format!("{name}.parquet"));
        let mut a = vec!["-o", s(&out)];
        let extra = strings(&e["args"]);
        a.extend(extra.iter().map(String::as_str));
        let sum = convert(&fixtures().join(name), &a);
        assert_eq!(sum["rows"], e["rows"], "{name}: rows");
        assert_eq!(sum["rejects"], e["rejects"], "{name}: rejects");
        check_values(name, p, &out, e.get("parity").is_some());
        checked += 1;
    }
    assert_eq!(checked, 5);

    // SQLite: every table, into a folder, as the draft does.
    let dir = d.path().join("db");
    let o = sheen()
        .arg("convert")
        .arg(fixtures().join("people.db"))
        .arg("-o")
        .arg(format!("{}/", dir.display()))
        .arg("--silent")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let mut tables = 0;
    for (name, p) in &parity {
        let Some(t) = name.strip_prefix("people.db/") else {
            continue;
        };
        check_values(name, p, &dir.join(format!("{t}.parquet")), false);
        tables += 1;
    }
    assert_eq!(tables, 3);
    assert!(
        !dir.join("adults.parquet").exists(),
        "views only on request"
    );
}

#[test]
fn json_rejects_and_extra() {
    let d = tempfile::tempdir().unwrap();
    let manifest = load("manifest.json");
    let out = d.path().join("r.parquet");
    convert(&fixtures().join("records.json"), &["-o", s(&out)]);
    let rejects = std::fs::read_to_string(d.path().join("r.parquet.rejects")).unwrap();
    let line = manifest["records.json"]["reject_line"].as_u64().unwrap();
    assert!(
        rejects.starts_with(&format!("{line}\t")),
        "rejects name the line the record starts on: {rejects}"
    );
    assert!(rejects.contains("expected a JSON object"), "{rejects}");

    // A key that the first records lack goes to _extra; so does a value of another type.
    let src = d.path().join("late.json");
    let mut recs: Vec<String> = (0..10).map(|i| format!("{{\"a\": {i}}}")).collect();
    recs.push(r#"{"a": "text", "b": [1]}"#.into());
    std::fs::write(&src, format!("[{}]", recs.join(",\n"))).unwrap();
    let out = d.path().join("late.parquet");
    let sum = convert(&src, &["-o", s(&out), "--infer-rows", "5"]);
    assert_eq!(sum["rows"], 11);
    assert_eq!(sum["extra_values"], 2);
    let (_, rows) = read_rows(&out);
    assert_eq!(rows[10]["_extra"], r#"{"a":"text","b":[1]}"#);
}

#[test]
fn sqlite_mixed_numbers_keep_distinct_large_integers() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("samples.db");
    let out = d.path().join("samples.parquet");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE samples (mixed NUMERIC, exact NUMERIC, pure INTEGER);
             INSERT INTO samples VALUES
               (9007199254740992, 9007199254740994, 9223372036854775807),
               (9007199254740993, 0.5, NULL),
               (0.5, NULL, NULL),
               (NULL, NULL, NULL);",
        )
        .unwrap();
    let sum = convert(&db, &["--table", "samples", "-o", s(&out)]);
    assert_eq!(sum["schema"][0][1], "Utf8");
    assert_eq!(sum["schema"][1][1], "Float64");
    assert_eq!(sum["schema"][2][1], "Int64");
    let (_, rows) = read_rows(&out);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["mixed"], "9007199254740992");
    assert_eq!(rows[1]["mixed"], "9007199254740993");
    assert_eq!(rows[2]["mixed"], "0.5");
    assert!(!rows[3].contains_key("mixed"));
    assert_eq!(rows[0]["pure"], i64::MAX);
}

#[test]
fn sqlite_wide_query_keeps_every_column() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("wide.db");
    let out = d.path().join("wide.parquet");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (0)")
        .unwrap();
    let fields = (0..512)
        .map(|i| format!("x + {i} AS band{i}"))
        .collect::<Vec<_>>()
        .join(",");
    convert(
        &db,
        &["-q", &format!("SELECT {fields} FROM t"), "-o", s(&out)],
    );
    let (names, rows) = read_rows(&out);
    assert_eq!(names.len(), 512);
    for (i, name) in names.iter().enumerate() {
        assert_eq!(rows[0][name], i);
    }
}

#[test]
fn sqlite_tables_views_queries_and_listing() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("people.db");
    std::fs::copy(fixtures().join("people.db"), &db).unwrap();

    sheen()
        .arg("convert")
        .arg(&db)
        .arg("--list-tables")
        .assert()
        .success()
        .stdout(predicate::str::contains("adults").and(predicate::str::contains("view")))
        .stdout(predicate::str::is_match(r"person\s+table\s+60 rows\s+8 columns").unwrap());

    // No -o: one file per table in people_parquet/ next to the database.
    sheen()
        .arg("convert")
        .arg(&db)
        .arg("--silent")
        .assert()
        .success();
    for t in ["person", "phone", "odd_name"] {
        assert!(
            d.path()
                .join("people_parquet")
                .join(format!("{t}.parquet"))
                .exists()
        );
    }

    let v = d.path().join("adults.parquet");
    let sum = convert(&db, &["--table", "adults", "-o", s(&v)]);
    let (cols, rows) = read_rows(&v);
    assert_eq!(cols, ["id", "name", "age"]);
    // In SQLite text sorts after numbers, so `'unknown' >= 18` holds too.
    assert!(rows.iter().all(|r| {
        let a = r["age"].as_str().unwrap();
        a.parse::<i64>().map_or(a == "unknown", |n| n >= 18)
    }));
    assert_eq!(sum["rows"].as_u64().unwrap(), rows.len() as u64);

    let q = d.path().join("q.parquet");
    let sum = convert(
        &db,
        &[
            "-q",
            "SELECT person_id, number FROM phone WHERE person_id < 5;",
            "-o",
            s(&q),
        ],
    );
    assert_eq!(sum["rows"], 4);
    assert_eq!(sum["schema"][1][0], "number");

    sheen()
        .arg("convert")
        .arg(&db)
        .args(["-q", "SELECT 1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("-q needs -o FILE.parquet"));
    sheen()
        .arg("convert")
        .arg(&db)
        .arg("-o")
        .arg(d.path().join("one.parquet"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("takes one table, but there are 3"));
    sheen()
        .arg("convert")
        .arg(&db)
        .args(["--table", "nope", "-o"])
        .arg(d.path().join("x/"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("no table or view \"nope\""));
    sheen()
        .arg("convert")
        .arg(fixtures().join("records.json"))
        .args(["--table", "x"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("are for SQLite databases"));
}

/// A CSV with quoted line breaks, bad rows and a preamble: `rows` records.
fn big_csv(dir: &Path, rows: usize) -> PathBuf {
    let p = dir.join("in.csv");
    let mut t = String::from("dump of example.test\n\nid,name,score,note\n");
    for i in 0..rows {
        match i % 97 {
            0 => t += &format!("{i},broken\n"),
            1..=7 => t += &format!("{i},\"two\nlines {i}\",{}.5,\"q \"\"{i}\"\"\"\n", i % 9),
            _ => t += &format!("{i},name {i},{},n{}\n", i % 100, i * 7 % 1000),
        }
    }
    std::fs::write(&p, t).unwrap();
    p
}

/// A JSON array of `rows` pretty-printed records, one of them bad.
fn big_json(dir: &Path, rows: usize) -> PathBuf {
    let p = dir.join("in.json");
    let mut recs: Vec<String> = (0..rows)
        .map(|i| {
            format!(
                "{{\n  \"id\": {i},\n  \"user\": {{\"name\": \"u{i}\", \"geo\": {{\"x\": {}}}}},\n  \"tags\": [{}]\n}}",
                i % 50,
                i % 4
            )
        })
        .collect();
    recs[rows / 2] = "\"not an object\"".into();
    std::fs::write(&p, format!("[\n{}\n]\n", recs.join(",\n"))).unwrap();
    p
}

/// A SQLite database with one table of `rows` rows.
fn big_db(dir: &Path, rows: usize) -> PathBuf {
    let p = dir.join("in.db");
    let c = rusqlite::Connection::open(&p).unwrap();
    c.execute_batch("CREATE TABLE t (id INTEGER, name TEXT, v REAL, b BLOB); BEGIN;")
        .unwrap();
    for i in 0..rows {
        c.execute(
            "INSERT INTO t VALUES (?, ?, ?, ?)",
            rusqlite::params![i as i64, format!("n{i}"), i as f64 / 3.0, vec![i as u8; 3]],
        )
        .unwrap();
    }
    c.execute_batch("COMMIT;").unwrap();
    p
}

/// The files of a folder and their bytes, sorted by name.
fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

fn assert_same_dirs(want: &Path, got: &Path, what: &str) {
    let (a, b) = (contents(want), contents(got));
    let names = |v: &[(String, Vec<u8>)]| v.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
    assert_eq!(names(&a), names(&b), "{what}: files");
    for ((n, x), (_, y)) in a.iter().zip(&b) {
        assert!(x == y, "{what}: {n} differs");
    }
}

/// Runs `sheen convert input -o dir/out.parquet args`, with the abort hook if `abort` is set.
fn run(input: &Path, dir: &Path, args: &[&str], abort: Option<usize>) -> bool {
    std::fs::create_dir_all(dir).unwrap();
    let mut c = sheen();
    c.arg("convert")
        .arg(input)
        .arg("-o")
        .arg(dir.join("out.parquet"))
        .args(args)
        .arg("--silent");
    if let Some(n) = abort {
        c.env("SHEEN_TEST_ABORT_AFTER_PARTS", n.to_string());
    }
    c.output().unwrap().status.success()
}

/// `docs/PLAN.md` M4, done when: a run that is killed and run again gives the same output as
/// one that is not. Killed at several places, for text, JSON and SQLite, with resumed runs
/// on another thread count.
#[test]
fn kill_and_rerun_gives_identical_output() {
    let d = tempfile::tempdir().unwrap();
    let cases: Vec<(&str, PathBuf, Vec<&str>)> = vec![
        (
            "csv",
            big_csv(d.path(), 20_000),
            vec!["--partition-rows", "3000", "--batch", "1000"],
        ),
        (
            "json",
            big_json(d.path(), 6_000),
            vec!["--partition-mem", "40K", "--batch", "500", "--flatten"],
        ),
        (
            "sqlite",
            big_db(d.path(), 9_000),
            vec!["--partition-rows", "2000", "--batch", "700"],
        ),
    ];
    for (what, input, args) in &cases {
        let clean = d.path().join(format!("{what}-clean"));
        assert!(run(
            input,
            &clean,
            &[args.as_slice(), &["-t", "3"]].concat(),
            None
        ));
        let parts = contents(&clean)
            .iter()
            .filter(|(n, _)| n.ends_with(".parquet"))
            .count();
        assert!(parts >= 4, "{what}: {parts} parts");
        for abort in [0, 1, parts - 2] {
            let dir = d.path().join(format!("{what}-killed-{abort}"));
            assert!(
                !run(input, &dir, args, Some(abort)),
                "{what}: the abort hook ran"
            );
            assert!(dir.join("out.parquet.progress.json").exists() || abort == 0);
            let resumed = [args.as_slice(), &["--resume", "-t", "2"]].concat();
            assert!(
                run(input, &dir, &resumed, None),
                "{what}: resume after {abort}"
            );
            assert_same_dirs(&clean, &dir, &format!("{what}, killed after {abort} parts"));
        }
    }
}

/// The same with a real kill, wherever it lands.
#[test]
fn real_kill_then_resume_gives_identical_output() {
    let d = tempfile::tempdir().unwrap();
    let input = big_csv(d.path(), 300_000);
    let args = ["--partition-rows", "20000", "--batch", "5000", "-t", "2"];
    let clean = d.path().join("clean");
    assert!(run(&input, &clean, &args, None));
    let dir = d.path().join("killed");
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("sheen"))
        .arg("convert")
        .arg(&input)
        .arg("-o")
        .arg(dir.join("out.parquet"))
        .args(args)
        .arg("--silent")
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !dir.join("out.parquet.progress.json").exists()
        && started.elapsed() < Duration::from_secs(60)
        && child.try_wait().unwrap().is_none()
    {
        std::thread::sleep(Duration::from_millis(2));
    }
    let _ = child.kill();
    let _ = child.wait();
    let resumed = [&args[..], &["--resume", "--force"]].concat();
    assert!(run(&input, &dir, &resumed, None));
    assert_same_dirs(&clean, &dir, "killed for real");
}

#[test]
fn partitions_by_rows_and_by_memory() {
    let d = tempfile::tempdir().unwrap();
    let input = big_csv(d.path(), 10_000);
    let out = d.path().join("p.parquet");
    let sum = convert(
        &input,
        &["-o", s(&out), "--partition-rows", "3000", "--batch", "1000"],
    );
    let files = strings(&sum["files"]);
    assert_eq!(files.len(), 4);
    let mut total = 0;
    for (k, f) in files.iter().enumerate() {
        assert!(f.ends_with(&format!("p_{k}.parquet")), "{f}");
        let r = SerializedFileReader::new(File::open(f).unwrap()).unwrap();
        let m = r.metadata();
        let rows = m.file_metadata().num_rows();
        total += rows;
        if k < 3 {
            assert_eq!(rows, 3000);
            let groups: Vec<i64> = m.row_groups().iter().map(|g| g.num_rows()).collect();
            assert_eq!(groups, [1000, 1000, 1000]);
        }
    }
    assert_eq!(total as u64, sum["rows"].as_u64().unwrap());
    assert!(!out.exists(), "parts only");
    assert!(!d.path().join("p.parquet.progress.json").exists());
    assert!(!d.path().join("p.parquet.lock").exists());

    let out = d.path().join("m.parquet");
    let sum = convert(
        &input,
        &["-o", s(&out), "--partition-mem", "64K", "--batch", "500"],
    );
    assert!(strings(&sum["files"]).len() > 2);
    assert_eq!(sum["rows"], 9896);
}

#[test]
fn resume_guards() {
    let d = tempfile::tempdir().unwrap();
    let input = big_csv(d.path(), 5_000);
    let out = d.path().join("g.parquet");
    let parts = ["--partition-rows", "1000"];
    let go = |extra: &[&str]| {
        let mut c = sheen();
        c.arg("convert")
            .arg(&input)
            .arg("-o")
            .arg(&out)
            .args(parts)
            .args(extra);
        c
    };
    go(&[]).assert().success();
    go(&[])
        .assert()
        .failure()
        .stderr(predicate::str::contains("g_0.parquet exists; add --force"));
    go(&["--resume"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no ").and(predicate::str::contains("that run finished")));
    go(&["--force"])
        .env("SHEEN_TEST_ABORT_AFTER_PARTS", "2")
        .assert()
        .failure();
    go(&[])
        .assert()
        .failure()
        .stderr(predicate::str::contains("add --resume to continue it"));
    go(&["--resume", "--batch", "10"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "changed since the interrupted run",
        ));
    go(&["--resume"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "continued an interrupted run: 2,000 rows",
        ));
    sheen()
        .arg("convert")
        .arg(&input)
        .args(["--resume", "-o"])
        .arg(d.path().join("single.parquet"))
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--resume continues a partitioned run",
        ));
}
