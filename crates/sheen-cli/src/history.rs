//! `sheen history`: files looked at with `analyze` or `sheet`, newest first, and `@N`, which
//! stands for entry N wherever an input path is expected.
//!
//! The history is a JSON file in the user's data folder (`~/.local/share/sheen/history.json`,
//! on Windows `%APPDATA%\sheen\history.json`). `SHEEN_HISTORY=FILE` puts it elsewhere;
//! `SHEEN_HISTORY=off` turns it off.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use etcetera::BaseStrategy;
use serde::{Deserialize, Serialize};
use sheen_core::fmt::{bytes, thousands};

use crate::cli::{GlobalOpts, HistoryArgs};
use crate::ui::{Ui, show};

/// Entries kept.
const MAX: usize = 40;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Entry {
    /// Absolute path.
    pub(crate) path: String,
    /// `parquet`, `sqlite`, or the text format (`csv`, `jsonl`, ...).
    pub(crate) kind: String,
    pub(crate) size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rows: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) columns: Option<usize>,
    /// What the last cheat sheet of this file was made for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sheet: Option<Picks>,
    /// Seconds since 1970, UTC.
    pub(crate) at: u64,
}

/// The choices a cheat sheet is made with; `sheen sheet @N` starts from the last ones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Picks {
    /// The main column.
    pub(crate) column: String,
    /// Columns of the several-columns examples.
    pub(crate) multi: Vec<String>,
    pub(crate) term1: String,
    pub(crate) term2: String,
}

/// The current time for [`Entry::at`].
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The absolute path an entry is stored under; `None` if it is not valid Unicode, since it
/// could not be opened again from JSON.
pub(crate) fn key(path: &Path) -> Option<String> {
    let abs = std::path::absolute(path).ok()?;
    abs.to_str()?;
    Some(show(&abs))
}

/// The history file, or `None` when the history is off.
fn file() -> anyhow::Result<Option<PathBuf>> {
    match std::env::var_os("SHEEN_HISTORY") {
        Some(v) if v == "off" => Ok(None),
        Some(v) if !v.is_empty() => Ok(Some(PathBuf::from(v))),
        _ => {
            let dirs = etcetera::choose_base_strategy().context("no home folder")?;
            Ok(Some(dirs.data_dir().join("sheen").join("history.json")))
        }
    }
}

fn load(file: &Path) -> anyhow::Result<Vec<Entry>> {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| show(file)),
    };
    serde_json::from_str(&text).with_context(|| {
        format!(
            "{}: not a sheen history (`sheen history --clear` starts a new one)",
            show(file)
        )
    })
}

fn save(file: &Path, items: &[Entry]) -> anyhow::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).with_context(|| show(dir))?;
    }
    let part = file.with_extension(format!("{}.part", std::process::id()));
    std::fs::write(&part, serde_json::to_vec_pretty(items)?)
        .and_then(|()| std::fs::rename(&part, file))
        .inspect_err(|_| {
            std::fs::remove_file(&part).ok();
        })
        .with_context(|| show(file))
}

/// `@N` → N.
fn index(arg: &str) -> Option<usize> {
    let d = arg.strip_prefix('@')?;
    if d.is_empty() || !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    d.parse().ok()
}

/// The history entry that `@N` stands for; `None` if `arg` is an ordinary path.
pub(crate) fn entry(arg: &str) -> anyhow::Result<Option<Entry>> {
    let Some(n) = index(arg) else {
        return Ok(None);
    };
    let Some(file) = file()? else {
        bail!("{arg}: the history is off (SHEEN_HISTORY=off)");
    };
    let mut items = load(&file)?;
    if n == 0 || n > items.len() {
        bail!(
            "{arg}: the history has {} entr{} (see `sheen history`; for a file with this name, \
             write ./{arg})",
            items.len(),
            if items.len() == 1 { "y" } else { "ies" }
        );
    }
    Ok(Some(items.swap_remove(n - 1)))
}

/// Replaces `@N` with the path of history entry N; other arguments stay as they are.
pub(crate) fn resolve(arg: &str) -> anyhow::Result<String> {
    Ok(entry(arg)?.map_or_else(|| arg.to_string(), |e| e.path))
}

/// Puts `new` at the top, the last one first. The history is a convenience: a failure to save
/// it is a note, not an error.
pub(crate) fn remember(new: Vec<Entry>, ui: Ui) {
    let result = file().and_then(|f| match f {
        Some(f) if !new.is_empty() => save(&f, &merge(load(&f)?, new)),
        _ => Ok(()),
    });
    if let Err(e) = result {
        ui.info(format!("note: the history was not saved: {e:#}"));
    }
}

fn merge(mut items: Vec<Entry>, new: Vec<Entry>) -> Vec<Entry> {
    for mut e in new {
        if let Some(i) = items.iter().position(|o| same_path(&o.path, &e.path)) {
            let old = items.remove(i);
            // Analyzing a file again keeps what its cheat sheet was made for.
            e.sheet = e.sheet.or(old.sheet);
        }
        items.insert(0, e);
    }
    items.truncate(MAX);
    items
}

fn same_path(a: &str, b: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

pub(crate) fn run(args: &HistoryArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let Some(file) = file()? else {
        bail!("the history is off (SHEEN_HISTORY=off)");
    };
    if args.clear {
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(e).with_context(|| show(&file));
            }
            _ => ui.info("history cleared"),
        }
        return Ok(ExitCode::SUCCESS);
    }
    let items = load(&file)?;
    if items.is_empty() {
        ui.info(format!("no history yet ({})", show(&file)));
    }
    let now = now();
    for (i, e) in items.iter().take(args.entries).enumerate() {
        if ui.jsonl {
            let mut v = serde_json::json!({ "n": i + 1 });
            if let (Some(o), serde_json::Value::Object(m)) =
                (v.as_object_mut(), serde_json::to_value(e)?)
            {
                o.extend(m);
            }
            println!("{v}");
        } else {
            print!("{}", render(i + 1, e, now));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn render(n: usize, e: &Entry, now: u64) -> String {
    let p = Path::new(&e.path);
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    let dir = p.parent().map(show).unwrap_or_default();
    let mut facts = vec![e.kind.clone()];
    if let Some(r) = e.rows {
        facts.push(format!("{} rows", thousands(r.max(0) as u64)));
    }
    if let Some(c) = e.columns {
        facts.push(format!("{c} column{}", if c == 1 { "" } else { "s" }));
    }
    facts.push(bytes(e.size_bytes));
    if let Some(s) = &e.sheet {
        facts.push(format!("sheet: {} / {} in {}", s.term1, s.term2, s.column));
    }
    format!(
        "{:<4} {name}  ({})\n     {dir}\n     {}\n",
        format!("@{n}"),
        ago(e.at, now),
        facts.join(" · ")
    )
}

fn ago(at: u64, now: u64) -> String {
    match now.saturating_sub(at) {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86400 => format!("{} h ago", s / 3600),
        s if s < 2 * 86400 => "1 day ago".into(),
        s => format!("{} days ago", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(path: &str) -> Entry {
        Entry {
            path: path.into(),
            kind: "csv".into(),
            size_bytes: 1,
            rows: None,
            columns: None,
            sheet: None,
            at: 0,
        }
    }

    #[test]
    fn at_numbers_only() {
        assert_eq!(index("@1"), Some(1));
        assert_eq!(index("@40"), Some(40));
        for a in ["@", "@x", "@1x", "1", "./@1", "@gmail.com", "@+1"] {
            assert_eq!(index(a), None, "{a}");
        }
    }

    #[test]
    fn newest_first_without_duplicates() {
        let mut old = e("a");
        let picks = Picks {
            column: "c".into(),
            multi: vec![],
            term1: "x".into(),
            term2: "y".into(),
        };
        old.sheet = Some(picks.clone());
        let got = merge(vec![e("b"), old], vec![e("c"), e("a")]);
        let paths: Vec<_> = got.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a", "c", "b"]);
        assert_eq!(got[0].sheet, Some(picks));

        let many = (0..100).map(|i| e(&i.to_string())).collect();
        let got = merge(vec![], many);
        assert_eq!((got.len(), got[0].path.as_str()), (MAX, "99"));
    }

    #[test]
    fn ages() {
        assert_eq!(ago(0, 5), "just now");
        assert_eq!(ago(0, 120), "2 min ago");
        assert_eq!(ago(0, 7300), "2 h ago");
        assert_eq!(ago(0, 100_000), "1 day ago");
        assert_eq!(ago(0, 900_000), "10 days ago");
    }
}
