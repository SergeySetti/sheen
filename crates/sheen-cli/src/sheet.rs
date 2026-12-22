//! `sheen sheet`: a DuckDB SQL cheat sheet for one Parquet file.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, bail};
use sheen_core::path;
use sheen_core::sniff::FileKind;
use sheen_formats::parquet_info::{self, ParquetInfo};

use crate::cli::{GlobalOpts, Section, SheetArgs};
use crate::history::{self, Entry, Picks};
use crate::sheet_sql::{self, Line, Part};
use crate::ui::{Ui, quote, show};
use crate::{clipboard, text};

pub(crate) fn run(args: &SheetArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let past = history::entry(&args.input)?;
    let input = match &past {
        Some(e) => PathBuf::from(&e.path),
        None => path::normalize(&args.input)?,
    };
    if !input.is_file() {
        bail!("{}: no such file", show(&input));
    }
    let info = read(&input)?;
    if info.columns.is_empty() {
        bail!("{}: the file has no columns", show(&input));
    }
    let picks = picks(args, &info, past.and_then(|e| e.sheet))
        .with_context(|| format!("{} (see `sheen schema`)", show(&input)))?;

    // Absolute, so the sheet works from any folder.
    let full = show(&std::path::absolute(&input)?);
    let name = input.file_name().unwrap_or_default().to_string_lossy();
    let mut parts = sheet_sql::parts(&full, &info, &picks);
    if !args.sections.is_empty() {
        parts.retain(|p| args.sections.contains(&p.section));
    }
    let mut sheet = sheet_sql::header(&full, &name, &info);
    for p in &parts {
        // Column names can hold line breaks; a title is one comment line.
        let title: String = p
            .title
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        sheet += &format!("\n-- ▶ {title}\n{}", p.body());
    }

    if let Some(out) = &args.output {
        let out = path::normalize(&out.to_string_lossy())?;
        if out.exists() && !args.force {
            bail!("{} exists (use --force to overwrite)", show(&out));
        }
        if let (Ok(a), Ok(b)) = (dunce::canonicalize(&out), dunce::canonicalize(&input))
            && a == b
        {
            bail!("the output must differ from the input");
        }
        std::fs::write(&out, &sheet).with_context(|| show(&out))?;
        ui.info(format!("sheet written to {}", show(&out)));
    }
    if ui.jsonl {
        let sections: Vec<_> = parts
            .iter()
            .map(|p| {
                serde_json::json!({
                    "section": sheet_sql::key(p.section), "title": p.title, "text": p.body(),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({ "path": full, "picks": picks, "sections": sections })
        );
    } else if args.output.is_none() && !args.run {
        print!("{sheet}");
    }
    if args.copy {
        match clipboard::copy(&sheet) {
            Ok(()) => ui.info("copied to the clipboard"),
            Err(e) => ui.error(format!("not copied to the clipboard: {e:#}")),
        }
    }
    if !args.no_history
        && let Some(path) = history::key(&input)
    {
        let entry = Entry {
            path,
            kind: "parquet".into(),
            size_bytes: info.size_bytes,
            rows: Some(info.num_rows),
            columns: Some(info.columns.len()),
            sheet: Some(picks),
            at: history::now(),
        };
        history::remember(vec![entry], ui);
    }
    if args.run {
        return run_duckdb(&full, &parts, args);
    }
    Ok(ExitCode::SUCCESS)
}

fn read(input: &Path) -> anyhow::Result<ParquetInfo> {
    let (kind, comp) = text::probe(input)?;
    text::require_plain(input, kind, comp)?;
    match kind {
        FileKind::Parquet => Ok(parquet_info::read_footer(input)?),
        FileKind::Text => {
            let out = text::parquet_target(input);
            let (i, o) = (quote(&show(input)), quote(&show(&out)));
            bail!(
                "{}: a text file; `sheet` needs Parquet. Convert it first:\n  \
                 sheen convert {i} -o {o}\n  sheen sheet {o}",
                show(input)
            )
        }
        FileKind::Sqlite => bail!(
            "{}: an SQLite database; `sheet` needs Parquet. Convert it first:\n  \
             sheen convert {}",
            show(input),
            quote(&show(input))
        ),
    }
}

/// What the examples are about: options, else what the last sheet from the history used, else
/// the defaults.
fn picks(args: &SheetArgs, info: &ParquetInfo, past: Option<Picks>) -> anyhow::Result<Picks> {
    let has = |n: &str| info.columns.iter().any(|c| c.name == n);
    let (mut column, mut multi) = sheet_sql::default_columns(info);
    let (mut term1, mut term2) = ("foo".to_string(), "bar".to_string());
    if let Some(p) = past {
        if has(&p.column) {
            column = p.column;
        }
        let known: Vec<String> = p.multi.into_iter().filter(|n| has(n)).collect();
        if !known.is_empty() {
            multi = known;
        }
        (term1, term2) = (p.term1, p.term2);
    }
    if let Some(c) = &args.column {
        column = find_column(info, c)?;
    }
    if !args.multi.is_empty() {
        multi.clear();
        for m in &args.multi {
            // A name may hold a comma itself.
            let names = if has(m) {
                vec![m.as_str()]
            } else {
                m.split(',').map(str::trim).collect()
            };
            for n in names.into_iter().filter(|n| !n.is_empty()) {
                let n = find_column(info, n)?;
                if !multi.contains(&n) {
                    multi.push(n);
                }
            }
        }
    }
    if args.terms.iter().any(String::is_empty) {
        bail!("a search word is empty");
    }
    if let Some(t) = args.terms.first() {
        term1.clone_from(t);
    }
    if let Some(t) = args.terms.get(1) {
        term2.clone_from(t);
    }
    Ok(Picks {
        column,
        multi,
        term1,
        term2,
    })
}

/// The column called `name`; in another case only if that fits exactly one.
fn find_column(info: &ParquetInfo, name: &str) -> anyhow::Result<String> {
    let names = || info.columns.iter().map(|c| c.name.as_str());
    if names().any(|n| n == name) {
        return Ok(name.to_string());
    }
    let low = name.to_lowercase();
    let same: Vec<&str> = names().filter(|n| n.to_lowercase() == low).collect();
    if let [one] = same[..] {
        return Ok(one.to_string());
    }
    let close: Vec<&str> = names()
        .filter(|n| {
            let n = n.to_lowercase();
            n.contains(&low) || (!n.is_empty() && low.contains(&n))
        })
        .take(3)
        .collect();
    if close.is_empty() {
        bail!("no column {name:?}");
    }
    bail!("no column {name:?}; did you mean {}?", close.join(", "));
}

/// Runs the queries of `parts` in DuckDB; its output goes straight to the terminal. Without
/// `-s` that is `basics` only: a whole sheet scans the file dozens of times.
fn run_duckdb(path: &str, parts: &[Part], args: &SheetArgs) -> anyhow::Result<ExitCode> {
    let queries: Vec<&str> = parts
        .iter()
        .filter(|p| !args.sections.is_empty() || p.section == Section::Basics)
        .filter(|p| p.section != Section::Start)
        .flat_map(|p| &p.lines)
        .filter_map(|l| match l {
            Line::Sql(q, _) => Some(q.as_str()),
            _ => None,
        })
        .collect();
    if queries.is_empty() {
        bail!("--run: the chosen sections have no queries");
    }
    if args.sections.contains(&Section::Save) && !args.force {
        for f in sheet_sql::SAVED {
            if Path::new(f).exists() {
                bail!("{f} exists (use --force to overwrite)");
            }
        }
    }
    let mut script = sheet_sql::view(path) + ";\n";
    for q in queries {
        script += q;
        script += ";\n";
    }
    // No init file: a .mode or .output in it would change what the user sees here.
    let mut child = Command::new("duckdb")
        .args(["-no-init", "-bail", "-echo"])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => anyhow::anyhow!(
                "--run needs the `duckdb` executable on PATH (https://duckdb.org/install)"
            ),
            _ => anyhow::Error::new(e).context("duckdb"),
        })?;
    let written = child
        .stdin
        .take()
        .expect("piped")
        .write_all(script.as_bytes());
    let status = child.wait()?;
    if !status.success() {
        bail!("duckdb failed ({status})");
    }
    written.context("duckdb")?;
    Ok(ExitCode::SUCCESS)
}
