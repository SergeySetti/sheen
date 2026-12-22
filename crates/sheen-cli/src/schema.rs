//! `sheen schema`: columns and types of Parquet files (footer only) and SQLite databases.

use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use serde_json::json;
use sheen_core::expand::Archives;
use sheen_core::fmt::{bytes, thousands};
use sheen_core::sniff::FileKind;
use sheen_formats::parquet_info::{self, Column};
use sheen_formats::sqlite_info::{self, SqliteTable};

use crate::cli::{GlobalOpts, SchemaArgs};
use crate::inputs;
use crate::text;
use crate::ui::{Ui, show};

pub(crate) fn run(args: &SchemaArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let inputs = inputs::collect(global, &args.inputs, None, Archives::Keep, ui)?;
    let mut failed = inputs.failed;
    let mut shown = 0;
    for path in &inputs.files {
        match schema(path, args.filter.as_deref()) {
            Ok((human, value)) => {
                if ui.jsonl {
                    println!("{}", serde_json::to_string(&value)?);
                } else {
                    if shown > 0 {
                        println!();
                    }
                    print!("{human}");
                }
                shown += 1;
            }
            Err(e) => {
                ui.error(format!("{e:#}"));
                failed += 1;
            }
        }
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// Does `filter` match the column name or type (any case)?
pub(crate) fn matches(filter: Option<&str>, name: &str, ty: &str) -> bool {
    filter.is_none_or(|f| {
        let f = f.to_lowercase();
        name.to_lowercase().contains(&f) || ty.to_lowercase().contains(&f)
    })
}

fn schema(path: &Path, filter: Option<&str>) -> anyhow::Result<(String, serde_json::Value)> {
    let (kind, comp) = text::probe(path)?;
    text::require_plain(path, kind, comp)?;
    match kind {
        FileKind::Parquet => parquet(path, filter),
        FileKind::Sqlite => sqlite(path, filter),
        FileKind::Text => anyhow::bail!(
            "{}: a text file; `schema` reads Parquet and SQLite (try `sheen analyze`)",
            show(path)
        ),
    }
}

/// Numbered `name  TYPE` lines, names padded to one width.
pub(crate) fn column_lines(cols: &[(usize, &str, &str, bool)], indent: &str) -> String {
    let w = cols.iter().map(|c| c.1.chars().count()).max().unwrap_or(0);
    let mut s = String::new();
    for &(i, name, ty, nullable) in cols {
        let pad = w - name.chars().count();
        let nn = if nullable { "" } else { "  NOT NULL" };
        writeln!(s, "{indent}{i:>4}  {name}{}  {ty}{nn}", " ".repeat(pad)).ok();
    }
    s
}

fn parquet(path: &Path, filter: Option<&str>) -> anyhow::Result<(String, serde_json::Value)> {
    let info = parquet_info::read_footer(path)?;
    let cols: Vec<(usize, &Column)> = info
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| matches(filter, &c.name, &c.type_name))
        .map(|(i, c)| (i + 1, c))
        .collect();
    let mut s = format!(
        "{}: {} rows · {} columns · {}",
        show(path),
        thousands(info.num_rows.max(0) as u64),
        info.columns.len(),
        bytes(info.size_bytes)
    );
    if filter.is_some() {
        write!(s, " · {} match", cols.len()).ok();
    }
    s.push('\n');
    let lines: Vec<(usize, &str, &str, bool)> = cols
        .iter()
        .map(|(i, c)| (*i, c.name.as_str(), c.type_name.as_str(), c.nullable))
        .collect();
    s += &column_lines(&lines, "");
    let value = json!({
        "path": show(path),
        "kind": "parquet",
        "size_bytes": info.size_bytes,
        "num_rows": info.num_rows,
        "row_groups": info.row_groups,
        "codecs": info.codecs,
        "created_by": info.created_by,
        "columns": cols.iter().map(|(_, c)| c).collect::<Vec<_>>(),
    });
    Ok((s, value))
}

fn sqlite(path: &Path, filter: Option<&str>) -> anyhow::Result<(String, serde_json::Value)> {
    let info = sqlite_info::read_schema(path)?;
    let tables: Vec<SqliteTable> = info
        .tables
        .iter()
        .map(|t| SqliteTable {
            columns: t
                .columns
                .iter()
                .filter(|c| matches(filter, &c.name, &c.declared_type))
                .cloned()
                .collect(),
            ..t.clone()
        })
        .filter(|t| filter.is_none() || !t.columns.is_empty())
        .collect();
    let n_tables = info.tables.iter().filter(|t| t.kind == "table").count();
    let n_views = info.tables.len() - n_tables;
    let mut s = format!(
        "{}: SQLite · {n_tables} table{} · {n_views} view{} · {}\n",
        show(path),
        if n_tables == 1 { "" } else { "s" },
        if n_views == 1 { "" } else { "s" },
        bytes(info.size_bytes)
    );
    for t in &tables {
        let view = if t.kind == "view" { " (view)" } else { "" };
        writeln!(s, "  {}{view}", t.name).ok();
        let lines: Vec<(usize, &str, &str, bool)> = t
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| (i + 1, c.name.as_str(), c.declared_type.as_str(), true))
            .collect();
        s += &column_lines(&lines, "  ");
    }
    let value = json!({
        "path": show(path),
        "kind": "sqlite",
        "size_bytes": info.size_bytes,
        "encoding": info.encoding,
        "tables": tables,
    });
    Ok((s, value))
}
