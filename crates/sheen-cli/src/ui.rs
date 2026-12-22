//! Output rules: stdout carries results only; logs and progress go to stderr.

use std::io::IsTerminal;
use std::path::Path;

use crate::cli::GlobalOpts;

/// How to talk to the user.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ui {
    pub(crate) silent: bool,
    pub(crate) jsonl: bool,
}

impl Ui {
    pub(crate) fn new(g: &GlobalOpts) -> Self {
        Self {
            silent: g.silent,
            jsonl: g.jsonl,
        }
    }

    /// A log line on stderr, unless `--silent`.
    pub(crate) fn info(&self, msg: impl std::fmt::Display) {
        if !self.silent {
            eprintln!("{msg}");
        }
    }

    /// An error about one input; the command goes on with the others.
    pub(crate) fn error(&self, msg: impl std::fmt::Display) {
        eprintln!("error: {msg}");
    }

    /// Live progress on stderr: only when stderr is a terminal and not `--silent`.
    pub(crate) fn progress(&self, msg: impl std::fmt::Display) {
        if !self.silent && std::io::stderr().is_terminal() {
            eprint!("\r{msg}\x1b[K");
        }
    }

    pub(crate) fn progress_done(&self) {
        if !self.silent && std::io::stderr().is_terminal() {
            eprint!("\r\x1b[K");
        }
    }
}

/// A path as shown to the user (without the `\\?\` prefix on Windows).
pub(crate) fn show(p: &Path) -> String {
    dunce::simplified(p).display().to_string()
}

/// An error about `path`, which is named once even if the error names it too.
pub(crate) fn about(path: &Path, e: &anyhow::Error) -> String {
    let (e, p) = (format!("{e:#}"), show(path));
    if e.starts_with(&p) {
        e
    } else {
        format!("{p}: {e}")
    }
}

/// Quotes an argument for a command line if it needs it. Double quotes work in bash, zsh,
/// PowerShell and cmd for ordinary paths. With a `!` (an archive member) single quotes are
/// used, since bash and zsh expand it inside double ones.
pub(crate) fn quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || "_-./\\:@+=,".contains(c));
    if plain {
        s.to_string()
    } else if s.contains('!') && !s.contains('\'') {
        format!("'{s}'")
    } else {
        format!("\"{}\"", s.replace('"', "\\\""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote("data/x.csv"), "data/x.csv");
        assert_eq!(quote(r"C:\dumps\x.csv"), r"C:\dumps\x.csv");
        assert_eq!(quote("my dump.csv"), "\"my dump.csv\"");
        assert_eq!(quote("дамп.csv"), "дамп.csv");
        assert_eq!(quote("a.zip!/x.csv"), "'a.zip!/x.csv'");
    }
}
