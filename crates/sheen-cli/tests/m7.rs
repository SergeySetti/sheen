//! End-to-end tests for M7: archive members as inputs, `ls`, `grep` and `torrent`.
//!
//! Fixtures come from `tests/gen/gen_m7.py`; `tests/gen/parity_m7.py` wrote parity.json, what
//! the drafts `search.py` and `torrent_files_to_csv.py` say about them.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};

use arrow::array::{Array, StringArray};
use assert_cmd::Command;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use predicates::prelude::*;
use serde_json::Value;

fn sheen() -> Command {
    let mut c = Command::cargo_bin("sheen").unwrap();
    c.env("SHEEN_HISTORY", "off").env("SHEEN_CONFIG", "off");
    c
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/m7")
        .join(name)
}

fn member(archive: &Path, name: &str) -> String {
    format!("{}!/{name}", archive.display())
}

fn parity() -> Value {
    serde_json::from_str(&std::fs::read_to_string(fixture("parity.json")).unwrap()).unwrap()
}

fn stdout(c: &mut Command) -> String {
    String::from_utf8(c.assert().success().get_output().stdout.clone()).unwrap()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect()
}

/// A temporary folder with copies of the fixtures.
fn copy(names: &[&str]) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    for n in names {
        std::fs::copy(fixture(n), d.path().join(n)).unwrap();
    }
    d
}

fn column(p: &Path, i: usize) -> Vec<String> {
    let r = ParquetRecordBatchReaderBuilder::try_new(File::open(p).unwrap())
        .unwrap()
        .build()
        .unwrap();
    let mut out = Vec::new();
    for b in r {
        let c = arrow::compute::cast(b.unwrap().column(i), &arrow::datatypes::DataType::Utf8);
        let c = c.unwrap();
        let c = c.as_any().downcast_ref::<StringArray>().unwrap();
        out.extend((0..c.len()).map(|k| c.value(k).to_string()));
    }
    out
}

/// Every file under `d`, with `/`.
fn tree(d: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut todo = vec![d.to_path_buf()];
    while let Some(p) = todo.pop() {
        for e in std::fs::read_dir(p).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
            } else {
                let r = p.strip_prefix(d).unwrap().to_string_lossy().into_owned();
                out.insert(r.replace('\\', "/"));
            }
        }
    }
    out
}

#[test]
fn ls_lists_what_the_draft_lists() {
    for (archive, want) in parity()["list"].as_object().unwrap() {
        let out = stdout(sheen().arg("ls").arg(fixture(archive)));
        let got: BTreeSet<String> = out
            .lines()
            .map(|l| l.split_once("!/").unwrap().1.to_string())
            .collect();
        assert_eq!(got, strings(want).into_iter().collect(), "{archive}");
    }
    let out = stdout(
        sheen()
            .args(["ls", "-j", "--glob", "*.csv"])
            .arg(fixture("plain.zip")),
    );
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert!(
        v["path"]
            .as_str()
            .unwrap()
            .ends_with("plain.zip!/notes.csv")
    );
    assert!(v["size_bytes"].as_u64().unwrap() > 0);
}

#[test]
fn grep_finds_what_the_draft_finds() {
    let d = tempfile::tempdir().unwrap();
    for (i, s) in parity()["search"].as_array().unwrap().iter().enumerate() {
        let archive = fixture(s["archive"].as_str().unwrap());
        let mut c = sheen();
        c.arg("grep");
        // The draft looks into *.txt unless told otherwise; `-f` names one member.
        match &strings(&s["opts"])[..] {
            [f, name] if f == "-f" => c.arg(member(&archive, name)),
            [g, glob] if g == "--glob" => c.arg(&archive).args(["--glob", glob]),
            _ => c.arg(&archive).args(["--glob", "*.txt"]),
        };
        let out = d.path().join(format!("{i}.txt"));
        c.arg(s["query"].as_str().unwrap()).arg("-o").arg(&out);
        let mut want = strings(&s["lines"]);
        c.assert().code(if want.is_empty() { 3 } else { 0 });
        let text = std::fs::read_to_string(&out).unwrap();
        let mut got: Vec<String> = text.lines().map(str::to_string).collect();
        got.sort();
        want.sort();
        assert_eq!(got, want, "{s}");
    }
}

#[test]
fn convert_of_a_member_matches_the_draft() {
    for (archive, want) in parity()["lines"].as_object().unwrap() {
        let d = copy(&[archive]);
        let input = member(&d.path().join(archive), "data/2.txt");
        let out = d.path().join("x.parquet");
        sheen()
            .arg("convert")
            .arg(input)
            .arg("-o")
            .arg(&out)
            .assert()
            .success();
        let cols: Vec<_> = (0..3).map(|i| column(&out, i)).collect();
        let got: Vec<String> = (0..cols[0].len())
            .map(|r| format!("{},{},{}", cols[0][r], cols[1][r], cols[2][r]))
            .collect();
        // The draft keeps the header as a row.
        assert_eq!(got, strings(want)[1..], "{archive}");
    }
}

#[test]
fn convert_keeps_the_folders_of_an_archive() {
    let d = copy(&["plain.tar.zst"]);
    let a = d.path().join("plain.tar.zst");
    let glob = ["--glob", "*/*.txt"];
    sheen().arg("convert").arg(&a).args(glob).assert().success();
    let files = ["data/1", "data/10", "data/2", "other/1"];
    let at = |dir: &str| -> BTreeSet<String> {
        files.iter().map(|f| format!("{dir}/{f}.parquet")).collect()
    };
    let mut want = at("plain_parquet");
    want.insert("plain.tar.zst".into());
    assert_eq!(tree(d.path()), want);

    let out = format!("{}/", d.path().join("out").display());
    sheen()
        .arg("convert")
        .arg(&a)
        .args(glob)
        .args(["-o", &out])
        .assert()
        .success();
    want.extend(at("out"));
    assert_eq!(tree(d.path()), want);
    // The same rows as from the plain file.
    let ids = column(&d.path().join("out/data/10.parquet"), 0);
    assert_eq!(ids.len(), 60);
}

#[test]
fn names_can_not_leave_the_output_folder() {
    let d = copy(&["mixed.zip"]);
    let sub = d.path().join("a/b/c");
    std::fs::create_dir_all(&sub).unwrap();
    let a = sub.join("mixed.zip");
    std::fs::rename(d.path().join("mixed.zip"), &a).unwrap();
    sheen()
        .arg("convert")
        .arg(&a)
        .args(["--glob", "*evil.csv"])
        .assert()
        .success();
    let want = ["a/b/c/mixed.zip", "a/b/c/mixed_parquet/evil.parquet"];
    assert_eq!(tree(d.path()), want.map(String::from).into());
}

#[test]
fn every_packing_and_encoding_is_read() {
    let a = fixture("mixed.zip");
    for name in [
        "stored.csv",
        "bzip2.csv",
        "zstd.csv",
        "utf16.csv",
        "inner.csv.gz",
        "дані/люди.csv",
        // A bare file name is enough when only one member has it.
        "люди.csv",
    ] {
        let out = stdout(sheen().args(["grep", &member(&a, name), "Олена"]));
        assert!(out.ends_with(":2:1;Олена Коваль\n"), "{name}: {out}");
    }
    let out = stdout(sheen().args(["grep", &member(&a, "cp1251.csv"), "ОЛЕНА", "-i"]));
    assert_eq!(out.lines().count(), 20);
    let out = stdout(sheen().args(["head", &member(&a, "utf16.csv"), "-n", "2"]));
    assert!(out.contains("1;Олена Коваль"), "{out}");
}

#[test]
fn what_can_not_be_read_is_an_error() {
    for (archive, name, why) in [
        ("encrypted.zip", "secret.txt", "encrypted"),
        ("damaged.zip", "secret.txt", "wrong checksum"),
        ("mixed.zip", "lzma.csv", "zip method 14"),
        ("mixed.zip", "table.parquet", "Parquet file"),
        ("mixed.zip", "nested.zip", "archive inside an archive"),
        ("mixed.zip", "no-such.csv", "no-such.csv"),
        ("plain.zip", "1.txt", "2 members are called 1.txt"),
    ] {
        sheen()
            .args(["grep", &member(&fixture(archive), name), "x"])
            .assert()
            .code(1)
            .stdout("")
            .stderr(predicate::str::contains(why));
    }
    // Named with its archive, such a member is skipped with a note, not an error.
    sheen()
        .args(["grep", "--glob", "[nt]*.[pz]*"])
        .arg(fixture("mixed.zip"))
        .arg("x")
        .assert()
        .code(3)
        .stderr(predicate::str::contains("skipped 2 files"));
    // A nested archive must not become a table of garbage.
    let d = copy(&["mixed.zip"]);
    sheen()
        .args([
            "convert",
            &member(&d.path().join("mixed.zip"), "nested.zip"),
        ])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("archive inside an archive"));
    assert_eq!(tree(d.path()).len(), 1);
}

#[test]
fn grep_formats_limits_and_order() {
    let a = fixture("plain.tar.gz");
    let d = tempfile::tempdir().unwrap();
    let csv = d.path().join("r.csv");
    let run = |extra: &[&str]| {
        let mut c = sheen();
        c.arg("grep").arg(&a).arg("ukr.net|i.ua").args(extra);
        c
    };
    run(&["-o", csv.to_str().unwrap()]).assert().success();
    let text = std::fs::read_to_string(&csv).unwrap();
    assert!(text.starts_with("file,line,text\n"));
    assert!(text.contains("plain.tar.gz!/data/1.txt,"));
    // An existing output is kept without --force.
    run(&["-o", csv.to_str().unwrap()]).assert().code(1);

    let lines = stdout(&mut run(&["-n", "5"]));
    assert_eq!(lines.lines().count(), 5);
    let all = stdout(&mut run(&["--ordered", "-j"]));
    let got: Vec<Value> = all
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(got.len(), text.lines().count() - 1);
    let last = got.last().unwrap();
    assert!(last["file"].as_str().unwrap().ends_with("!/notes.csv"));
    let one = stdout(&mut run(&["--regex", "--glob", "notes.csv"]));
    assert!(one.lines().count() > 0 && one.lines().all(|l| l.contains("!/notes.csv:")));
}

/// A file with an archive's name in a folder is looked into, and the archive is not listed
/// twice when it is named as well.
#[test]
fn folders_and_duplicates() {
    let d = copy(&["plain.zip"]);
    std::fs::write(d.path().join("loose.txt"), "user1 here\n").unwrap();
    std::fs::write(d.path().join("not-really.zip"), "user1 text\n").unwrap();
    let out = stdout(
        sheen()
            .arg("ls")
            .arg(d.path())
            .arg(d.path().join("plain.zip")),
    );
    assert_eq!(out.lines().count(), 8, "{out}");
    let out = stdout(sheen().arg("grep").arg(d.path()).arg("user1 "));
    assert_eq!(out.lines().count(), 2, "{out}");
}

#[test]
fn torrents_match_the_draft() {
    for (name, want) in parity()["torrent"].as_object().unwrap() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("t.jsonl");
        sheen()
            .arg("torrent")
            .arg(fixture(name))
            .arg("-o")
            .arg(&out)
            .assert()
            .success();
        let text = std::fs::read_to_string(&out).unwrap();
        let got: Vec<Vec<String>> = text
            .lines()
            .map(|l| {
                let v: Value = serde_json::from_str(l).unwrap();
                let s = |k: &str| match &v[k] {
                    Value::String(s) => s.clone(),
                    n => n.to_string(),
                };
                assert!(s("magnet").starts_with("magnet:?xt=urn:bt"));
                [
                    "torrent_name",
                    "info_hash",
                    "file_index",
                    "path",
                    "size_bytes",
                    "size_human",
                ]
                .map(s)
                .to_vec()
            })
            .collect();
        // Without the magnet column: the draft leaves it empty.
        let want: Vec<Vec<String>> = want.as_array().unwrap()[1..]
            .iter()
            .map(|r| strings(r)[..6].to_vec())
            .collect();
        assert_eq!(got, want, "{name}");
    }
}

#[test]
fn torrent_csv_padding_and_bad_files() {
    let csv = stdout(sheen().arg("torrent").arg(fixture("v1.torrent")));
    assert!(
        csv.starts_with("torrent_name,info_hash,file_index,path,size_bytes,size_human,magnet,")
    );
    assert!(csv.contains("\"Набір, \"\"даних\"\"/дані.csv\",5368709120,5.0 GiB,"));
    assert_eq!(csv.lines().count(), 4);
    let all = stdout(
        sheen()
            .args(["torrent", "--padding"])
            .arg(fixture("v1.torrent")),
    );
    assert_eq!(all.lines().count(), 5);
    // One bad file: the others are still listed, and the exit code says so.
    sheen()
        .arg("torrent")
        .arg(fixture(""))
        .assert()
        .code(1)
        .stdout(predicate::str::contains("solo.bin"))
        .stderr(predicate::str::contains(
            "broken.torrent: not a valid torrent",
        ));
}
