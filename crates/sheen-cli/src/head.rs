//! `sheen head`: the first N rows of a Parquet file or of SQLite tables, or the first N lines
//! of a text file (decoded from any encoding, compressed or not).

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use serde::Serialize;
use sheen_core::compress;
use sheen_core::decode::Lines;
use sheen_core::encoding::{self, ScanOptions};
use sheen_core::expand::Archives;
use sheen_core::sniff::FileKind;
use sheen_formats::{parquet_rows, sqlite_info};

use crate::cli::{GlobalOpts, HeadArgs};
use crate::inputs;
use crate::render;
use crate::text;
use crate::ui::{Ui, show};

#[derive(Debug, Serialize)]
struct Line<'a> {
    file: &'a str,
    line: usize,
    text: &'a str,
}

pub(crate) fn run(args: &HeadArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let inputs = inputs::collect(global, &args.inputs, None, Archives::Members, ui)?;
    let mut failed = inputs.failed;
    let many = inputs.files.len() > 1;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for (k, path) in inputs.files.iter().enumerate() {
        let r = (|| -> anyhow::Result<()> {
            let (kind, comp) = text::probe(path)?;
            text::require_plain(path, kind, comp)?;
            if many && !ui.jsonl {
                if k > 0 {
                    writeln!(out)?;
                }
                writeln!(out, "==> {} <==", show(path))?;
            }
            match kind {
                FileKind::Parquet => {
                    let batches = parquet_rows::head(path, args.rows)?;
                    render::print_batches(&mut out, &batches, ui.jsonl)
                }
                FileKind::Sqlite => sqlite(&mut out, path, args, ui),
                FileKind::Text => text_lines(&mut out, path, args.rows, ui),
            }
        })();
        if let Err(e) = r {
            // A closed pipe (`sheen head x | head -1`) is not an error.
            if e.chain().any(|c| {
                c.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
            }) {
                return Ok(ExitCode::SUCCESS);
            }
            ui.error(format!("{e:#}"));
            failed += 1;
        }
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn sqlite(out: &mut dyn Write, path: &Path, args: &HeadArgs, ui: Ui) -> anyhow::Result<()> {
    let tables: Vec<String> = match &args.table {
        Some(t) => vec![t.clone()],
        None => sqlite_info::read_schema(path)?
            .tables
            .into_iter()
            .map(|t| t.name)
            .collect(),
    };
    if tables.is_empty() {
        ui.info(format!("{}: no tables", show(path)));
    }
    for (i, t) in tables.iter().enumerate() {
        let rows = sqlite_info::head(path, t, args.rows)?;
        if ui.jsonl {
            // One JSON object per row, with the table it came from.
            let mut cols = vec!["_table".to_string()];
            cols.extend(rows.columns.iter().cloned());
            let data: Vec<Vec<Option<String>>> = rows
                .rows
                .into_iter()
                .map(|r| std::iter::once(Some(t.clone())).chain(r).collect())
                .collect();
            render::print_batches(out, &[render::text_batch(&cols, &data)?], true)?;
        } else {
            if i > 0 {
                writeln!(out)?;
            }
            writeln!(out, "-- {t}")?;
            render::print_batches(
                out,
                &[render::text_batch(&rows.columns, &rows.rows)?],
                false,
            )?;
        }
    }
    Ok(())
}

fn text_lines(out: &mut dyn Write, path: &Path, n: usize, ui: Ui) -> anyhow::Result<()> {
    let st = encoding::scan(
        path,
        &ScanOptions {
            sample: 1 << 20,
            ..Default::default()
        },
    )?;
    let name = show(path);
    if !ui.jsonl {
        ui.info(format!(
            "{name}: {}, lines end {}",
            st.label(),
            st.line_endings()
        ));
    }
    let opened = compress::open(path)?;
    for (i, line) in Lines::new(opened.reader, st.encoding).take(n).enumerate() {
        let line = line.map_err(|e| sheen_core::Error::io(path, e))?;
        if ui.jsonl {
            let l = Line {
                file: &name,
                line: i + 1,
                text: &line,
            };
            writeln!(out, "{}", serde_json::to_string(&l)?)?;
        } else {
            writeln!(out, "{line}")?;
        }
    }
    Ok(())
}
