//! End-to-end tests of the `sheen` binary: exit codes, stdout vs stderr.

use assert_cmd::Command;
use predicates::prelude::*;

const SUBCOMMANDS: [&str; 9] = [
    "analyze", "convert", "fix-utf8", "schema", "head", "search", "sheet", "torrent", "history",
];

fn sheen() -> Command {
    Command::cargo_bin("sheen").unwrap()
}

#[test]
fn help_lists_every_subcommand() {
    let mut assert = sheen().arg("--help").assert().success();
    for name in SUBCOMMANDS {
        assert = assert.stdout(predicate::str::contains(name));
    }
}

#[test]
fn version() {
    sheen()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::starts_with(concat!(
            "sheen ",
            env!("CARGO_PKG_VERSION")
        )));
}

#[test]
fn every_subcommand_has_help() {
    for name in SUBCOMMANDS {
        sheen().args([name, "--help"]).assert().success();
    }
}

#[test]
fn later_subcommands_are_not_implemented_yet() {
    for name in ["convert", "schema", "search", "sheet", "torrent", "history"] {
        let args: &[&str] = match name {
            "sheet" => &["x.parquet"],
            "search" => &["query"],
            _ => &[],
        };
        sheen()
            .arg(name)
            .args(args)
            .assert()
            .code(1)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains(format!(
                "`{name}` is not implemented yet"
            )));
    }
}

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/m1")
        .join(name)
}

fn analyze_json(path: &std::path::Path) -> serde_json::Value {
    let out = sheen().arg("analyze").arg(path).arg("-j").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn analyze_finds_the_header_after_a_preamble() {
    let r = analyze_json(&fixture("preamble_tab.txt"));
    let d = &r["dialect"];
    assert_eq!(d["delimiter"], "\t");
    assert_eq!(d["columns"], 5);
    assert_eq!(d["header"], true);
    assert_eq!(d["start_line"], 15);
    assert_eq!(d["names"][0], "user_id");
    assert_eq!(d["preamble"]["urls"], 7);
    let cmd = r["commands"][0].as_str().unwrap();
    assert!(cmd.contains("-f csv -d '\\t' --skip-lines 14 -o "), "{cmd}");
}

#[test]
fn analyze_human_report_and_next_command() {
    sheen()
        .arg("analyze")
        .arg(fixture("cp1251.csv"))
        .assert()
        .success()
        .stdout(predicate::str::contains("windows-1251 (best guess)"))
        .stdout(predicate::str::contains("--from windows-1251"))
        .stdout(predicate::str::contains("sheen fix-utf8"));
}

#[test]
fn analyze_from_overrides_detection() {
    let out = sheen()
        .arg("analyze")
        .arg(fixture("koi8r.csv"))
        .args(["--from", "koi8-r", "-j"])
        .output()
        .unwrap();
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["encoding"]["name"], "koi8-r");
    assert_eq!(r["encoding"]["sure"], true);
}

#[test]
fn analyze_unknown_encoding_is_an_error() {
    sheen()
        .arg("analyze")
        .arg(fixture("utf8.csv"))
        .args(["--from", "klingon"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("unknown encoding `klingon`"));
}

#[test]
fn analyze_reads_every_compression() {
    use std::io::Write;
    let text = std::fs::read(fixture("utf8.csv")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    bz.write_all(&text).unwrap();
    let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 6);
    xz.write_all(&text).unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&text).unwrap();
    let files = [
        ("a.csv.zst", zstd::encode_all(&text[..], 3).unwrap(), "zstd"),
        ("a.csv.bz2", bz.finish().unwrap(), "bzip2"),
        ("a.csv.xz", xz.finish().unwrap(), "xz"),
        // Wrong extension: detection goes by magic bytes.
        ("a.csv", gz.finish().unwrap(), "gzip"),
    ];
    for (name, bytes, comp) in files {
        let p = dir.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        let r = analyze_json(&p);
        assert_eq!(r["compression"], comp, "{name}");
        assert_eq!(r["encoding"]["full_scan"], true, "{name}");
        assert_eq!(r["dialect"]["columns"], 5, "{name}");
        assert!(
            r["target"].as_str().unwrap().ends_with("a.parquet"),
            "{name}"
        );
    }
}

#[test]
fn analyze_goes_on_after_a_bad_input() {
    sheen()
        .arg("analyze")
        .arg(fixture("nope.csv"))
        .arg(fixture("ascii.csv"))
        .arg("-j")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("\"format\":\"csv\""))
        .stderr(predicate::str::contains("no such file"));
}

#[test]
fn analyze_takes_paths_from_stdin_and_list() {
    let list = format!(
        "{}\n# a comment\n{}\n",
        fixture("ascii.csv").display(),
        fixture("utf8.csv").display()
    );
    let out = sheen()
        .args(["analyze", "-j"])
        .write_stdin(list.clone())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().lines().count(), 2);

    let dir = tempfile::tempdir().unwrap();
    let l = dir.path().join("list.txt");
    std::fs::write(&l, list).unwrap();
    let out = sheen()
        .args(["analyze", "-j", "-l"])
        .arg(&l)
        .write_stdin("")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap().lines().count(), 2);
}

#[test]
fn no_input_is_an_error() {
    sheen()
        .arg("analyze")
        .write_stdin("")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no input"));
}

#[test]
fn parquet_and_sqlite_wait_for_m2() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("x.bin");
    std::fs::write(&p, b"PAR1\x15\x04 rest").unwrap();
    sheen()
        .arg("analyze")
        .arg(&p)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Parquet file"));
}

#[test]
fn fix_utf8_default_name_force_and_summary() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("dump.csv");
    std::fs::copy(fixture("utf8_broken.csv"), &src).unwrap();
    let out = sheen()
        .arg("fix-utf8")
        .arg(&src)
        .arg("-j")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let s: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(s["replacements"], 3);
    let dst = dir.path().join("dump.utf8.csv");
    let text = std::fs::read_to_string(&dst).unwrap();
    assert_eq!(text.matches('\u{FFFD}').count(), 3);
    assert!(!dir.path().join("dump.utf8.csv.part").exists());

    sheen()
        .arg("fix-utf8")
        .arg(&src)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("--force"));
    sheen()
        .arg("fix-utf8")
        .arg(&src)
        .arg("--force")
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("U+FFFD put in for bad bytes: 3"));
    sheen()
        .arg("fix-utf8")
        .arg(&src)
        .arg("-o")
        .arg(&src)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("must differ"));
}

#[test]
fn head_of_utf16_and_jsonl_output() {
    sheen()
        .args(["head", "-n", "2", "--silent"])
        .arg(fixture("utf16le.csv"))
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "user_id,full_name,email,phone,city\n1000,",
        ));
    let out = sheen()
        .args(["head", "-n", "1", "-j"])
        .arg(fixture("utf8_bom.csv"))
        .output()
        .unwrap();
    let l: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(l["line"], 1);
    assert_eq!(l["text"], "user_id,full_name,email,phone,city");
}

#[test]
fn head_many_files_and_a_glob() {
    let pattern = fixture("utf8*.csv").display().to_string();
    let out = sheen()
        .args(["head", "-n", "1", "--silent", &pattern])
        .output()
        .unwrap();
    assert!(out.status.success());
    let s = String::from_utf8(out.stdout).unwrap();
    assert_eq!(s.matches("==> ").count(), 4, "{s}");
}

#[test]
fn no_subcommand_is_a_usage_error() {
    sheen().assert().code(2).stdout(predicate::str::is_empty());
}
