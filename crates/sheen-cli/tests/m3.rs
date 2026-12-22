//! End-to-end tests for M3: `convert` of CSV, TSV, JSON Lines and PostgreSQL COPY text.
//!
//! Fixtures and their expectations come from `tests/gen/gen_m3.py` (manifest.json) and
//! `tests/gen/parity_m3.py` (parity.json: what the Python drafts and DuckDB produce).

use std::fs::File;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use predicates::prelude::*;
use serde_json::{Map, Value};

fn sheen() -> Command {
    let mut c = Command::cargo_bin("sheen").unwrap();
    c.env("SHEEN_HISTORY", "off").env("SHEEN_CONFIG", "off");
    c
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/m3")
}

fn load(name: &str) -> Map<String, Value> {
    let p = fixtures().join(name);
    serde_json::from_str::<Value>(&std::fs::read_to_string(p).unwrap())
        .unwrap()
        .as_object()
        .unwrap()
        .clone()
}

fn args(e: &Value) -> Vec<String> {
    e["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_string())
        .collect()
}

/// Converts `input`, returns the JSON summary.
fn convert(input: &Path, out: &Path, extra: &[String]) -> Value {
    let o = sheen()
        .arg("convert")
        .arg(input)
        .arg("-o")
        .arg(out)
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

/// Every row of a Parquet file as a JSON object (nulls left out).
fn read_rows(p: &Path) -> (Vec<String>, Vec<Map<String, Value>>) {
    let r = ParquetRecordBatchReaderBuilder::try_new(File::open(p).unwrap())
        .unwrap()
        .build()
        .unwrap();
    let mut cols = Vec::new();
    let mut buf = Vec::new();
    {
        let mut w = arrow::json::LineDelimitedWriter::new(&mut buf);
        for b in r {
            let b = b.unwrap();
            cols = b
                .schema()
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect();
            w.write(&b).unwrap();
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

/// Same value, allowing for typed (ours) against text (DuckDB `all_varchar`) and nested JSON
/// text (ours) against structs (pyarrow).
fn same(want: &Value, got: &Value) -> bool {
    match (want, got) {
        (Value::String(w), Value::Number(g)) => w.parse::<f64>().ok() == g.as_f64(),
        (Value::String(w), Value::Bool(g)) => w.eq_ignore_ascii_case(&g.to_string()),
        (Value::Number(w), Value::Number(g)) => w.as_f64() == g.as_f64(),
        (Value::Object(_) | Value::Array(_), Value::String(g)) => {
            serde_json::from_str::<Value>(g).is_ok_and(|g| &g == want)
        }
        _ => want == got,
    }
}

#[test]
fn parity_with_python_drafts_and_duckdb() {
    let manifest = load("manifest.json");
    let parity = load("parity.json");
    assert!(parity.len() >= 7);
    let d = tempfile::tempdir().unwrap();
    for (name, p) in &parity {
        let e = &manifest[name];
        let out = d.path().join(format!("{name}.parquet"));
        let s = convert(&fixtures().join(name), &out, &args(e));
        assert_eq!(s["rows"], p["rows"], "{name}: rows");
        assert_eq!(s["rejects"], e["rejects"], "{name}: rejects");
        if let Some(r) = p.get("rejects") {
            assert_eq!(&s["rejects"], r, "{name}: rejects of the draft");
        }
        let (cols, rows) = read_rows(&out);
        let want_cols: Vec<&str> = p["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect();
        // Ours may add `_extra` (JSON Lines) at the end; it must be empty here.
        assert_eq!(&cols[..want_cols.len()], want_cols, "{name}: columns");
        for (i, (want, got)) in p["values"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&rows)
            .enumerate()
        {
            for (k, c) in want_cols.iter().enumerate() {
                let g = got.get(*c).unwrap_or(&Value::Null);
                assert!(
                    same(&want[k], g),
                    "{name} row {i} column {c}: want {} got {g}",
                    want[k]
                );
            }
            assert!(got.get("_extra").is_none(), "{name} row {i}: _extra");
        }
    }
}

#[test]
fn every_preamble_fixture_finds_its_header_line() {
    let manifest = load("manifest.json");
    let mut checked = 0;
    for (name, e) in &manifest {
        let Some(line) = e.get("header_line") else {
            continue;
        };
        // analyze takes the text options (--comment), not the convert ones.
        let a: Vec<String> = args(e)
            .windows(2)
            .filter(|w| w[0] == "--comment")
            .flat_map(|w| w.to_vec())
            .collect();
        let o = sheen()
            .arg("analyze")
            .arg(fixtures().join(name))
            .args(&a)
            .arg("-j")
            .output()
            .unwrap();
        assert!(o.status.success(), "{name}");
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        let dia = &v["dialect"];
        assert_eq!(&dia["start_line"], line, "{name}: header line");
        assert_eq!(&dia["header"], &e["header"], "{name}: header");
        if let Some(Value::String(delim)) = e.get("delimiter") {
            assert_eq!(dia["delimiter"].as_str(), Some(delim.as_str()), "{name}");
        }
        checked += 1;
    }
    assert!(checked >= 9);
}

#[test]
fn rows_rejects_skipped_headers_and_types() {
    let manifest = load("manifest.json");
    let d = tempfile::tempdir().unwrap();
    for (name, e) in &manifest {
        let out = d.path().join(format!("{name}.parquet"));
        let s = convert(&fixtures().join(name), &out, &args(e));
        assert_eq!(s["rows"], e["rows"], "{name}: rows");
        assert_eq!(s["rejects"], e["rejects"], "{name}: rejects");
        assert_eq!(s["repeated_headers"], e["repeated_headers"], "{name}");
        assert_eq!(
            s["rejects_file"].is_null(),
            e["rejects"] == 0,
            "{name}: rejects file"
        );
        if let Some(types) = e.get("types").and_then(Value::as_object) {
            for pair in s["schema"].as_array().unwrap() {
                let (col, t) = (pair[0].as_str().unwrap(), &pair[1]);
                assert_eq!(&types[col], t, "{name}: type of {col}");
            }
        }
        assert!(!Path::new(&format!("{}.part", out.display())).exists());
    }
}

#[test]
fn rejects_file_names_the_line_and_reason() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("q.parquet");
    let s = convert(&fixtures().join("quoted.csv"), &out, &[]);
    let rej = PathBuf::from(s["rejects_file"].as_str().unwrap());
    assert_eq!(rej, d.path().join("q.parquet.rejects"));
    let text = std::fs::read_to_string(&rej).unwrap();
    let src = std::fs::read_to_string(fixtures().join("quoted.csv")).unwrap();
    let line = src.split('\n').position(|l| l.starts_with("999,")).unwrap() + 1;
    assert_eq!(
        text,
        format!("{line}\t6 fields, expected 5\t999,extra,field,1.0,true,oops\n")
    );

    let out = d.path().join("late.parquet");
    let s = convert(
        &fixtures().join("late_text.csv"),
        &out,
        &["--infer-rows".into(), "5".into()],
    );
    let text = std::fs::read_to_string(s["rejects_file"].as_str().unwrap()).unwrap();
    assert!(
        text.starts_with("22\tcolumn v: \"twenty\" is not Int64"),
        "{text}"
    );
    // With --all-text nothing is rejected.
    let out = d.path().join("late_text.parquet");
    let s = convert(
        &fixtures().join("late_text.csv"),
        &out,
        &["--infer-rows".into(), "5".into(), "--all-text".into()],
    );
    assert_eq!(s["rows"], 22);
    assert!(s["rejects_file"].is_null());
}

#[test]
fn preamble_is_kept_in_the_metadata() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("p.parquet");
    convert(&fixtures().join("pre_urls_banner.txt"), &out, &[]);
    let r = ParquetRecordBatchReaderBuilder::try_new(File::open(&out).unwrap()).unwrap();
    let kv = r.metadata().file_metadata().key_value_metadata().unwrap();
    let get = |k: &str| kv.iter().find(|e| e.key == k).and_then(|e| e.value.clone());
    assert_eq!(get("sheen.source").as_deref(), Some("csv"));
    let pre = get("sheen.preamble").unwrap();
    assert!(
        pre.starts_with("https://leaks0.example/dumps/2024\n"),
        "{pre}"
    );
    assert!(pre.contains("FRESH DUMPS DAILY"), "{pre}");
    assert_eq!(pre.split('\n').count(), 11);
}

#[test]
fn existing_output_needs_force() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("x.parquet");
    convert(&fixtures().join("typed.tsv"), &out, &[]);
    sheen()
        .arg("convert")
        .arg(fixtures().join("typed.tsv"))
        .arg("-o")
        .arg(&out)
        .assert()
        .failure()
        .stderr(predicate::str::contains("exists; add --force"));
    convert(&fixtures().join("typed.tsv"), &out, &["--force".into()]);
    let left: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["x.parquet"]);
}

#[test]
fn fail_on_rejects_exits_2() {
    let d = tempfile::tempdir().unwrap();
    sheen()
        .arg("convert")
        .arg(fixtures().join("pre_trailing_banner.csv"))
        .arg("-o")
        .arg(d.path().join("t.parquet"))
        .args(["--fail-on-rejects", "--silent"])
        .assert()
        .code(2);
}

#[test]
fn several_inputs_into_one_file_or_a_folder() {
    let d = tempfile::tempdir().unwrap();
    let a = fixtures().join("pre_banner_delim.csv");
    let b = fixtures().join("pre_repeated_header.csv");
    let one = d.path().join("all.parquet");
    sheen()
        .arg("convert")
        .args([&a, &b])
        .arg("-o")
        .arg(&one)
        .arg("--silent")
        .assert()
        .success();
    let (cols, rows) = read_rows(&one);
    assert_eq!(cols, ["user_id", "full_name", "email", "phone", "city"]);
    assert_eq!(rows.len(), 100);

    let dir = d.path().join("out");
    sheen()
        .arg("convert")
        .args([&a, &b])
        .arg("-o")
        .arg(format!("{}/", dir.display()))
        .arg("--silent")
        .assert()
        .success();
    assert!(dir.join("pre_banner_delim.parquet").exists());
    assert!(dir.join("pre_repeated_header.parquet").exists());

    // Different columns can't share one file.
    sheen()
        .arg("convert")
        .arg(&a)
        .arg(fixtures().join("typed.tsv"))
        .arg("-o")
        .arg(d.path().join("bad.parquet"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("different columns"));
}

#[test]
fn compressed_and_legacy_encoded_inputs() {
    let d = tempfile::tempdir().unwrap();
    let m1 = fixtures().join("../m1");
    for f in ["utf8.csv.gz", "cp1251.csv", "utf16le_bom.csv", "koi8r.csv"] {
        let out = d.path().join(format!("{f}.parquet"));
        let s = convert(&m1.join(f), &out, &[]);
        assert_eq!(s["rows"], 60, "{f}");
        let (_, rows) = read_rows(&out);
        let city = rows[0]["city"].as_str().unwrap();
        assert!(city.chars().all(|c| c.is_alphabetic()), "{f}: {city}");
        assert!(!city.contains('\u{FFFD}'), "{f}");
    }
}

#[test]
fn names_and_resume_needs_partitions() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("n.parquet");
    let s = convert(
        &fixtures().join("pre_noheader_pipe.txt"),
        &out,
        &["--names".into(), "id,name,email,phone,city".into()],
    );
    assert_eq!(s["schema"][1][0], "name");
    sheen()
        .arg("convert")
        .arg(fixtures().join("typed.tsv"))
        .args(["--names", "a,b"])
        .arg("-o")
        .arg(d.path().join("m.parquet"))
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "2 names, but the data has 5 columns",
        ));
    sheen()
        .arg("convert")
        .arg(fixtures().join("typed.tsv"))
        .arg("--resume")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--resume continues a partitioned run",
        ));
}

/// `docs/PLAN.md` M3: a 10 GB file converts in bounded memory. Slow, so not run by default:
/// `SHEEN_BIG_GB=10 cargo test --release -p sheen-cli --test m3 -- --ignored`. The input is
/// written gzipped (the decompressed stream is the size asked for). Peak memory is checked on
/// Linux (VmHWM); elsewhere the test only checks the row count.
#[test]
#[ignore = "large file; run nightly"]
fn big_file_converts_in_bounded_memory() {
    use std::io::Write;
    let gb: f64 = std::env::var("SHEEN_BIG_GB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10.0);
    let d = tempfile::tempdir().unwrap();
    let input = d.path().join("big.csv.gz");
    let mut w = flate2::write::GzEncoder::new(
        std::io::BufWriter::new(File::create(&input).unwrap()),
        flate2::Compression::fast(),
    );
    writeln!(w, "id,name,email,phone,city,note").unwrap();
    let target = (gb * 1e9) as u64;
    let (mut written, mut rows) = (0u64, 0u64);
    let mut line = String::new();
    while written < target {
        line.clear();
        use std::fmt::Write as _;
        let i = rows;
        writeln!(
            line,
            "{i},Шевченко Олена {i},user{i}@mail.test,+38050{:07},Київ,\"note, with comma {}\"",
            i % 10_000_000,
            i % 977
        )
        .unwrap();
        w.write_all(line.as_bytes()).unwrap();
        written += line.len() as u64;
        rows += 1;
    }
    w.finish().unwrap().flush().unwrap();

    let out = d.path().join("big.parquet");
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("sheen"))
        .arg("convert")
        .arg(&input)
        .arg("-o")
        .arg(&out)
        .args(["-j", "--silent"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut peak_kb = 0u64;
    let pid = child.id();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if let Ok(st) = std::fs::read_to_string(format!("/proc/{pid}/status"))
            && let Some(l) = st.lines().find(|l| l.starts_with("VmHWM:"))
        {
            let kb: u64 = l.split_whitespace().nth(1).unwrap().parse().unwrap();
            peak_kb = peak_kb.max(kb);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    assert!(status.success());
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut stdout).unwrap();
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["convert"]["rows"], rows);
    assert_eq!(v["convert"]["rejects"], 0);
    eprintln!(
        "{rows} rows, {written} bytes, peak RSS {} MiB",
        peak_kb / 1024
    );
    if cfg!(target_os = "linux") {
        assert!(peak_kb > 0);
        assert!(peak_kb < 1536 * 1024, "peak RSS {} MiB", peak_kb / 1024);
    }
}
