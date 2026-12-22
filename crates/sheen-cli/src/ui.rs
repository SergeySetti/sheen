//! Output rules: stdout carries results only; logs and progress go to stderr.

use std::io::IsTerminal;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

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
            above_bar(|| eprintln!("{msg}"));
        }
    }

    /// An error about one input; the command goes on with the others.
    pub(crate) fn error(&self, msg: impl std::fmt::Display) {
        above_bar(|| eprintln!("error: {msg}"));
    }

    /// Live progress on stderr: only when stderr is a terminal and not `--silent`. It is gone
    /// when the returned value is dropped.
    pub(crate) fn bar(&self) -> Bar {
        if self.silent || !std::io::stderr().is_terminal() {
            return Bar(None);
        }
        let bar = new_bar(ProgressDrawTarget::stderr());
        bar.enable_steady_tick(Duration::from_millis(120));
        *shown() = Some(bar.clone());
        Bar(Some(bar))
    }
}

/// The bar on the screen, if any: other lines are printed above it.
static SHOWN: Mutex<Option<ProgressBar>> = Mutex::new(None);

fn shown() -> std::sync::MutexGuard<'static, Option<ProgressBar>> {
    SHOWN.lock().unwrap_or_else(|e| e.into_inner())
}

fn above_bar(print: impl FnOnce()) {
    match &*shown() {
        Some(b) => b.suspend(print),
        None => print(),
    }
}

/// How far a command is.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Done {
    /// Bytes read, of all bytes.
    Bytes(u64, u64),
    /// Things done, of all of them.
    Count(u64, u64),
}

/// A progress bar, or nothing where none is wanted.
#[derive(Debug)]
pub(crate) struct Bar(Option<ProgressBar>);

impl Bar {
    pub(crate) fn none() -> Self {
        Self(None)
    }

    pub(crate) fn is_shown(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn update(&self, done: Done, msg: impl FnOnce() -> String) {
        if let Some(b) = &self.0 {
            set(b, done, msg());
        }
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        if let Some(b) = &self.0 {
            shown().take();
            b.finish_and_clear();
        }
    }
}

const SPINNER: &str = "{spinner:.cyan} {msg}  {elapsed}";
// The bar takes what the text leaves of the line, so the line fits 80 columns.
const BYTES: &str = "[{wide_bar:.cyan/blue}] {percent}% of {binary_total_bytes}  {msg}  \
                     {binary_bytes_per_sec}  {elapsed}, {eta} left";
const COUNT: &str =
    "[{wide_bar:.cyan/blue}] {percent}% of {human_len} {msg}  {elapsed}, {eta} left";

fn style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template)
        .expect("a valid template")
        .progress_chars("#>-")
}

fn new_bar(target: ProgressDrawTarget) -> ProgressBar {
    ProgressBar::with_draw_target(None, target).with_style(style(SPINNER))
}

fn set(b: &ProgressBar, done: Done, msg: String) {
    let (template, pos, len) = match done {
        // Inputs of size 0 don't exist or don't say: no bar of nothing.
        Done::Bytes(_, 0) | Done::Count(_, 0) => (SPINNER, 0, None),
        Done::Bytes(n, all) => (BYTES, n, Some(all)),
        Done::Count(n, all) => (COUNT, n, Some(all)),
    };
    if b.length() != len {
        b.set_style(style(template));
        if let Some(l) = len {
            b.set_length(l);
        }
    }
    b.set_message(msg);
    b.set_position(pos);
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
    fn bars() {
        let term = indicatif::InMemoryTerm::new(4, 80);
        let bar = || new_bar(ProgressDrawTarget::term_like(Box::new(term.clone())));
        let b = bar();
        let msg = "412,883,120 rows  1,234 rejected";
        set(&b, Done::Bytes(512 << 20, 1 << 30), msg.into());
        b.force_draw();
        let s = term.contents();
        assert!(
            s.starts_with('[') && s.contains("] 50% of 1.00 GiB  412,883,120 rows"),
            "{s}"
        );
        // One line, all of it, on a small terminal.
        assert!(s.ends_with(" left") && !s.contains('\n'), "{s}");
        b.finish_and_clear();
        assert_eq!(term.contents(), "");

        let b = bar();
        set(&b, Done::Bytes(5, 0), "3 rows".into());
        b.force_draw();
        assert!(
            term.contents().contains(" 3 rows  0s"),
            "{}",
            term.contents()
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("data/x.csv"), "data/x.csv");
        assert_eq!(quote(r"C:\dumps\x.csv"), r"C:\dumps\x.csv");
        assert_eq!(quote("my dump.csv"), "\"my dump.csv\"");
        assert_eq!(quote("дамп.csv"), "дамп.csv");
        assert_eq!(quote("a.zip!/x.csv"), "'a.zip!/x.csv'");
    }
}
