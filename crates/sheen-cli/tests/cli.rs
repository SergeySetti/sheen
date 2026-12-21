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
fn subcommands_are_not_implemented_yet() {
    for name in SUBCOMMANDS {
        let args: &[&str] = match name {
            "fix-utf8" | "sheet" => &["x.txt"],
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

#[test]
fn no_subcommand_is_a_usage_error() {
    sheen().assert().code(2).stdout(predicate::str::is_empty());
}
