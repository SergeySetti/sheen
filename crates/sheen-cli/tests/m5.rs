//! End-to-end tests for M5: `search` over Parquet files, nested columns, outputs, limits and
//! row-group pruning for `--exact` / `--prefix`.
//!
//! Fixtures come from `tests/gen/gen_m5.py`; `tests/gen/parity_m5.py` wrote parity.json, the
//! rows DuckDB (the engine of the `linkedin.py` draft) finds for each query.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use assert_cmd::Command;
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::file::properties::WriterProperties;
use predicates::prelude::*;
use serde_json::Value;

fn sheen() -> Command {
    let mut c = Command::cargo_bin("sheen").unwrap();
    c.env("SHEEN_HISTORY", "off").env("SHEEN_CONFIG", "off");
    c
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/m5")
}

fn base(p: &str) -> String {
    Path::new(p)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// A matching row: file name, row number in the file, `id`.
type Hit = (String, i64, i64);

/// (file name, row, id) of each JSON Lines result.
fn hits(stdout: &[u8]) -> Vec<Hit> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (
                base(v["_file"].as_str().unwrap()),
                v["_row"].as_i64().unwrap(),
                v["id"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn parity() -> Vec<(Vec<String>, Vec<Hit>)> {
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(fixtures().join("parity.json")).unwrap())
            .unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let args = c["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_string())
                .collect();
            let hits = c["hits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| {
                    (
                        h[0].as_str().unwrap().to_string(),
                        h[1].as_i64().unwrap(),
                        h[2].as_i64().unwrap(),
                    )
                })
                .collect();
            (args, hits)
        })
        .collect()
}

#[test]
fn parity_with_duckdb() {
    for (args, want) in parity() {
        for threads in ["1", "5"] {
            let o = sheen()
                .arg("search")
                .arg(fixtures())
                .args(&args)
                .args(["--ordered", "-j", "--silent", "-t", threads])
                .output()
                .unwrap();
            let code = o.status.code().unwrap();
            assert_eq!(
                code,
                if want.is_empty() { 3 } else { 0 },
                "{args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            assert_eq!(hits(&o.stdout), want, "{args:?} with -t {threads}");
        }
        // Unordered, the same rows come back in some order.
        let o = sheen()
            .arg("search")
            .arg(fixtures())
            .args(&args)
            .args(["-j", "--silent"])
            .output()
            .unwrap();
        let mut got = hits(&o.stdout);
        got.sort_by_key(|h| (h.0 != "people_1.parquet", h.0 != "people_2.parquet", h.1));
        assert_eq!(got, want, "{args:?} unordered");
    }
}

#[test]
fn outputs_csv_jsonl_and_parquet() {
    let want = &parity()[0];
    assert_eq!(want.0, ["gmail"]);
    let rows: Vec<i64> = want.1.iter().map(|h| h.1).collect();
    let dir = tempfile::tempdir().unwrap();

    let csv = dir.path().join("hits.csv");
    sheen()
        .arg("search")
        .arg(fixtures())
        .args(["gmail", "--ordered", "-o"])
        .arg(&csv)
        .assert()
        .success()
        .stderr(predicate::str::contains("993 matches in 3 of 3 files"))
        .stderr(predicate::str::contains(
            "skipped 2 files that are not Parquet",
        ));
    let text = std::fs::read_to_string(&csv).unwrap();
    let mut lines = text.lines();
    assert_eq!(
        lines.next().unwrap(),
        "_file,_row,id,name,city,note,emails,phones,attrs,score,source"
    );
    // Nested values are JSON, quoted for CSV.
    let first = lines.next().unwrap();
    assert!(first.contains(",\"[{\"\"email\"\":"), "{first}");
    assert_eq!(text.lines().count(), 994);
    assert!(!dir.path().join("hits.csv.part").exists());

    let jsonl = dir.path().join("hits.jsonl");
    sheen()
        .arg("search")
        .arg(fixtures())
        .args(["gmail", "--ordered", "--silent", "-o"])
        .arg(&jsonl)
        .assert()
        .success();
    let got = hits(&std::fs::read(&jsonl).unwrap());
    assert_eq!(got, want.1);

    let pq = dir.path().join("hits.parquet");
    sheen()
        .arg("search")
        .arg(fixtures())
        .args(["gmail", "--ordered", "--silent", "-o"])
        .arg(&pq)
        .assert()
        .success();
    let r = ParquetRecordBatchReaderBuilder::try_new(File::open(&pq).unwrap())
        .unwrap()
        .build()
        .unwrap();
    let batches: Vec<RecordBatch> = r.map(|b| b.unwrap()).collect();
    let schema = batches[0].schema();
    let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
    assert_eq!(
        names,
        [
            "_file", "_row", "id", "name", "city", "note", "emails", "phones", "attrs", "score",
            "source"
        ]
    );
    let got: Vec<i64> = batches
        .iter()
        .flat_map(|b| {
            b.column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values()
                .to_vec()
        })
        .collect();
    assert_eq!(got, rows);
    // The nested column keeps its type.
    assert!(matches!(
        schema.field_with_name("emails").unwrap().data_type(),
        arrow::datatypes::DataType::List(_)
    ));
}

#[test]
fn table_on_stdout() {
    sheen()
        .arg("search")
        .arg(fixtures().join("people_2.parquet"))
        .args(["Jürgen 1", "-c", "name", "--ordered"])
        .assert()
        .success()
        .stdout(predicate::str::contains("| _file"))
        .stdout(predicate::str::contains("people_2.parquet"))
        .stderr(predicate::str::contains(
            "searching 1 file (1,500 rows, 4 row groups)",
        ));
}

#[test]
fn limit_and_order() {
    let want = &parity()[0].1;
    let o = sheen()
        .arg("search")
        .arg(fixtures())
        .args(["gmail", "-n", "7", "--ordered", "-j", "-t", "3"])
        .output()
        .unwrap();
    assert!(o.status.success());
    assert_eq!(hits(&o.stdout), want[..7]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("stopped at the limit (-n)"));

    let o = sheen()
        .arg("search")
        .arg(fixtures())
        .args(["gmail", "-n", "7", "-j", "--silent"])
        .output()
        .unwrap();
    let got = hits(&o.stdout);
    assert_eq!(got.len(), 7);
    assert!(got.iter().all(|h| want.contains(h)), "{got:?}");
}

/// A file whose row groups hold sorted, disjoint values, with bloom filters.
fn sorted_file(path: &Path) {
    let schema = Arc::new(arrow::datatypes::Schema::new(vec![
        arrow::datatypes::Field::new("id", arrow::datatypes::DataType::Int64, false),
        arrow::datatypes::Field::new("email", arrow::datatypes::DataType::Utf8, false),
    ]));
    let props = WriterProperties::builder()
        .set_max_row_group_row_count(Some(1000))
        .set_bloom_filter_enabled(true)
        .set_bloom_filter_fpp(0.01)
        .build();
    let mut w =
        ArrowWriter::try_new(File::create(path).unwrap(), schema.clone(), Some(props)).unwrap();
    for k in 0..10 {
        let ids: ArrayRef = Arc::new(Int64Array::from_iter_values(
            (0..1000).map(|i| (k * 1000 + i) as i64),
        ));
        let emails: ArrayRef = Arc::new(StringArray::from_iter_values(
            (0..1000).map(|i| format!("k{k:02}_{i:04}@x.com")),
        ));
        w.write(&RecordBatch::try_new(schema.clone(), vec![ids, emails]).unwrap())
            .unwrap();
    }
    w.close().unwrap();
}

fn search_sorted(path: &Path, args: &[&str]) -> (Vec<Hit>, String) {
    let o = sheen()
        .arg("search")
        .arg(path)
        .args(args)
        .args(["-j", "--ordered"])
        .output()
        .unwrap();
    (
        hits(&o.stdout),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
fn pruning_by_statistics_and_bloom_filters() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("sorted.parquet");
    sorted_file(&p);

    let (h, err) = search_sorted(&p, &["k03_0500@x.com", "--exact"]);
    assert_eq!(h, [("sorted.parquet".into(), 3500, 3500)]);
    assert!(
        err.contains("9 of 10 row groups skipped (9 by statistics, 0 by bloom filters)"),
        "{err}"
    );
    assert!(err.contains("searched 1,000 rows"), "{err}");

    // Inside the range of row group 3, but not in it: its bloom filter says so.
    let (h, err) = search_sorted(&p, &["k03_0500x@x.com", "--exact"]);
    assert!(h.is_empty());
    assert!(
        err.contains("10 of 10 row groups skipped (9 by statistics, 1 by bloom filters)"),
        "{err}"
    );
    assert!(err.contains("searched 0 rows"), "{err}");

    let (h, err) = search_sorted(&p, &["k07_|k09_099", "--prefix"]);
    assert_eq!(h.len(), 1010);
    assert!(
        err.contains("8 of 10 row groups skipped (8 by statistics"),
        "{err}"
    );

    // -i can't use byte-order statistics; a substring search scans everything.
    let (h, err) = search_sorted(&p, &["K03_0500@X.COM", "--exact", "-i"]);
    assert_eq!(h.len(), 1);
    assert!(
        err.contains("-i can't skip row groups by statistics"),
        "{err}"
    );
    let (h, err) = search_sorted(&p, &["03_0500"]);
    assert_eq!(h.len(), 1);
    assert!(err.contains("searched 10,000 rows"), "{err}");

    // A number column is searched as text, and never pruned.
    let (h, _) = search_sorted(&p, &["9999", "-c", "id", "--exact"]);
    assert_eq!(h, [("sorted.parquet".into(), 9999, 9999)]);
}

#[test]
fn errors_skips_and_exit_codes() {
    let f = fixtures();
    // Nothing matched: 3, as grep does.
    sheen()
        .arg("search")
        .arg(&f)
        .arg("no such text anywhere")
        .assert()
        .code(3);
    // A file without the column named is skipped; none having it is an error.
    sheen()
        .arg("search")
        .arg(&f)
        .args(["shop", "-c", "source"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "skipped 2 files without the columns to search",
        ));
    sheen()
        .arg("search")
        .arg(f.join("people_1.parquet"))
        .args(["x", "-c", "nope"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "people_1.parquet: no column nope; columns: id, name, city, note, emails.email",
        ));
    // A text file named directly is an error; found in a folder it is skipped.
    sheen()
        .arg("search")
        .arg(f.join("notes.txt"))
        .arg(f.join("people_10.parquet"))
        .arg("forum")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("notes.txt: not a Parquet file"));
    sheen()
        .arg("search")
        .arg(&f)
        .args(["(", "--regex"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("bad regular expression"));
    sheen()
        .arg("search")
        .arg(&f)
        .args(["x", "-o", "hits.xlsx"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "must end in .csv, .jsonl or .parquet",
        ));
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("p.parquet");
    std::fs::copy(f.join("people_10.parquet"), &copy).unwrap();
    sheen()
        .arg("search")
        .arg(&copy)
        .arg("forum")
        .arg("-o")
        .arg(&copy)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("the output is one of the inputs"));
    sheen()
        .arg("search")
        .arg(&f)
        .arg("|")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("empty query"));
}

#[test]
fn paths_from_stdin() {
    let f = fixtures();
    let list = format!(
        "{}\n{}\n",
        f.join("people_10.parquet").display(),
        f.join("people_2.parquet").display()
    );
    let o = sheen()
        .args(["search", "forum|Jürgen", "-j", "--silent", "--ordered"])
        .write_stdin(list)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let h = hits(&o.stdout);
    assert!(h.iter().any(|x| x.0 == "people_10.parquet"));
    assert!(h.iter().any(|x| x.0 == "people_2.parquet"));
    assert!(h.iter().all(|x| x.0 != "people_1.parquet"));
}

#[test]
fn conflicting_types_need_text_output() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures().join("people_10.parquet"),
        dir.path().join("a.parquet"),
    )
    .unwrap();
    // The same column names, `id` as text.
    let schema = Arc::new(arrow::datatypes::Schema::new(vec![
        arrow::datatypes::Field::new("id", arrow::datatypes::DataType::Utf8, false),
        arrow::datatypes::Field::new("name", arrow::datatypes::DataType::Utf8, false),
    ]));
    let mut w = ArrowWriter::try_new(
        File::create(dir.path().join("b.parquet")).unwrap(),
        schema.clone(),
        None,
    )
    .unwrap();
    let ids: ArrayRef = Arc::new(StringArray::from(vec!["A-1", "A-2"]));
    let names: ArrayRef = Arc::new(StringArray::from(vec!["Ivan 1", "forum"]));
    w.write(&RecordBatch::try_new(schema, vec![ids, names]).unwrap())
        .unwrap();
    w.close().unwrap();

    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    sheen()
        .arg("search")
        .arg(dir.path().join("a.parquet"))
        .arg(dir.path().join("b.parquet"))
        .args(["forum", "-o"])
        .arg(out.join("hits.parquet"))
        .assert()
        .code(1)
        .stderr(predicate::str::contains("column id is Int64 in"))
        .stderr(predicate::str::contains("write CSV or JSON Lines instead"));
    assert!(!out.join("hits.parquet").exists());
    sheen()
        .arg("search")
        .arg(dir.path().join("a.parquet"))
        .arg(dir.path().join("b.parquet"))
        .args(["forum", "--silent", "-o"])
        .arg(out.join("hits.csv"))
        .assert()
        .success();
    let text = std::fs::read_to_string(out.join("hits.csv")).unwrap();
    assert!(text.contains(",A-2,forum,\n"), "{text}");
}
