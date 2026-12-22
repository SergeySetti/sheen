//! Parity with the Python drafts on the M1 fixtures (docs/PLAN.md §5, M1).
//!
//! `tests/gen/parity_m1.py` recorded what `parquet_guru.py analyze` / `to-utf8` and
//! `Show-Head.ps1` say about each fixture; this test checks that sheen says the same.

use std::path::PathBuf;

use assert_cmd::Command;
use serde_json::Value;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/m1")
}

fn parity() -> serde_json::Map<String, Value> {
    let s = std::fs::read_to_string(fixtures().join("parity.json")).unwrap();
    serde_json::from_str::<Value>(&s)
        .unwrap()
        .as_object()
        .unwrap()
        .clone()
}

fn sheen() -> Command {
    let mut c = Command::cargo_bin("sheen").unwrap();
    c.env("SHEEN_HISTORY", "off").env("SHEEN_CONFIG", "off");
    c
}

/// Python codec name → the sheen encoding names that mean the same for this text.
fn same_encoding(python: &str) -> &'static [&'static str] {
    match python {
        "ascii" | "utf-8" | "utf-8-sig" => &["utf-8"],
        "utf-16-le" => &["utf-16le"],
        "utf-16-be" => &["utf-16be"],
        "utf-32-le" => &["utf-32le"],
        "cp1251" => &["windows-1251"],
        // KOI8-U only differs from KOI8-R in 8 letters Russian doesn't use.
        "koi8-r" => &["koi8-r", "koi8-u"],
        // cp1125 is cp866 with Ukrainian letters; the fixture is Russian.
        "cp866" | "cp1125" => &["ibm866"],
        other => panic!("no mapping for Python codec {other}"),
    }
}

fn bom_name(python: &str) -> &'static str {
    match python {
        "utf-8-sig" => "utf-8",
        "utf-16-le" => "utf-16le",
        "utf-16-be" => "utf-16be",
        "utf-32-le" => "utf-32le",
        other => panic!("no mapping for BOM {other}"),
    }
}

#[test]
fn analyze_matches_parquet_guru() {
    let mut checked = 0;
    for (name, want) in parity() {
        if want.get("python_error").is_some() {
            continue;
        }
        let out = sheen()
            .arg("analyze")
            .arg(fixtures().join(&name))
            .arg("-j")
            .output()
            .unwrap();
        assert!(out.status.success(), "{name}: {out:?}");
        let got: Value = serde_json::from_slice(&out.stdout).unwrap();
        let e = &got["encoding"];
        let ctx = format!("{name}: sheen {e} vs python {want}");
        assert_eq!(got["format"], want["kind"], "{ctx}");
        let codec = want["codec"].as_str().unwrap();
        assert!(
            same_encoding(codec).contains(&e["name"].as_str().unwrap()),
            "{ctx}"
        );
        let bom = want["bom"].as_str().map(bom_name);
        assert_eq!(e["bom"].as_str(), bom, "{ctx}");
        assert_eq!(e["invalid_sequences"], want["invalid_sequences"], "{ctx}");
        assert_eq!(
            e["first_invalid_offset"], want["first_invalid_offset"],
            "{ctx}"
        );
        assert_eq!(e["line_endings"], want["line_endings"], "{ctx}");
        checked += 1;
    }
    assert!(checked >= 20, "only {checked} fixtures checked");
}

#[test]
fn fix_utf8_matches_to_utf8_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    for (name, want) in parity() {
        let expected = fixtures()
            .join("expected")
            .join(want["to_utf8"].as_str().unwrap());
        let out = dir.path().join(format!("{name}.out"));
        sheen()
            .arg("fix-utf8")
            .arg(fixtures().join(&name))
            .arg("-o")
            .arg(&out)
            .arg("--silent")
            .assert()
            .success();
        let got = std::fs::read(&out).unwrap();
        let exp = std::fs::read(&expected).unwrap();
        assert!(got == exp, "{name}: fix-utf8 output differs from to-utf8");
    }
}

#[test]
fn head_matches_show_head() {
    let mut checked = 0;
    for (name, want) in parity() {
        let Some(lines) = want.get("show_head").and_then(Value::as_array) else {
            continue;
        };
        let out = sheen()
            .args(["head", "-n", "5", "--silent"])
            .arg(fixtures().join(&name))
            .output()
            .unwrap();
        assert!(out.status.success(), "{name}");
        let got: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let exp: Vec<String> = lines
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(got, exp, "{name}");
        checked += 1;
    }
    assert!(checked >= 15, "only {checked} fixtures checked");
}
