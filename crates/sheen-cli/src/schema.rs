//! `sheen schema`: columns and types of Parquet files (footer only), SQLite databases,
//! MySQL dumps and Excel workbooks.

use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use serde_json::json;
use sheen_core::container;
use sheen_core::expand::Archives;
use sheen_core::fmt::{bytes, thousands};
use sheen_core::sniff::FileKind;
use sheen_formats::convert::{self, MysqlTable, TextInput};
use sheen_formats::parquet_info::{self, Column};
use sheen_formats::sqlite_info::{self, SqliteTable};
use sheen_formats::xlsx::{SheetInfo, SheetOptions, Workbook};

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
        FileKind::Xlsx => xlsx(path, filter),
        FileKind::Text => match text::mysql_input(path, false, None)? {
            Some(input) => mysql(&input, filter),
            None => anyhow::bail!(
                "{}: a text file; `schema` reads Parquet, SQLite, MySQL dumps and Excel (try \
                 `sheen analyze`)",
                show(path)
            ),
        },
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

/// A MySQL dump, read to its end: tables can come anywhere in it.
fn mysql(input: &TextInput, filter: Option<&str>) -> anyhow::Result<(String, serde_json::Value)> {
    let path = &input.path;
    let size = std::fs::metadata(container::physical(path))?.len();
    let all = convert::mysql_schema(input)?;
    let mut s = format!(
        "{}: MySQL dump · {} table{} · {}\n",
        show(path),
        all.len(),
        if all.len() == 1 { "" } else { "s" },
        bytes(size)
    );
    let mut tables = Vec::new();
    for t in all {
        // Numbered before the filter: the place in the table.
        let cols: Vec<(usize, &convert::MysqlColumn)> = t
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| matches(filter, &c.name, c.declared_type.as_deref().unwrap_or("")))
            .map(|(i, c)| (i + 1, c))
            .collect();
        if filter.is_some() && cols.is_empty() {
            continue;
        }
        let rows = if t.rows == 1 { "row" } else { "rows" };
        writeln!(s, "  {} · {} {rows}", t.name, thousands(t.rows)).ok();
        if t.columns.is_empty() {
            writeln!(s, "        (the dump doesn't name its columns)").ok();
        }
        let lines: Vec<(usize, &str, &str, bool)> = cols
            .iter()
            .map(|(i, c)| {
                let ty = c.declared_type.as_deref().unwrap_or("?");
                (*i, c.name.as_str(), ty, c.nullable != Some(false))
            })
            .collect();
        s += &column_lines(&lines, "  ");
        let columns = cols.into_iter().map(|(_, c)| c.clone()).collect();
        tables.push(MysqlTable { columns, ..t });
    }
    let value = json!({
        "path": show(path),
        "kind": "mysql",
        "size_bytes": size,
        "tables": tables,
    });
    Ok((s, value))
}

/// The tables on the sheets of a workbook, and the names of its empty sheets.
pub(crate) fn sheets(
    path: &Path,
    opts: &SheetOptions,
) -> anyhow::Result<(Vec<SheetInfo>, Vec<String>)> {
    let mut book = Workbook::open(path)?;
    let (mut found, mut empty) = (Vec::new(), Vec::new());
    for name in book.sheets() {
        match book.survey(&name, opts, 0, None)? {
            Some(i) => found.push(i),
            None => empty.push(name),
        }
    }
    Ok((found, empty))
}

fn xlsx(path: &Path, filter: Option<&str>) -> anyhow::Result<(String, serde_json::Value)> {
    let size = std::fs::metadata(path)?.len();
    let (mut all, empty) = sheets(path, &SheetOptions::default())?;
    let mut s = format!(
        "{}: Excel · {} sheet{} · {}\n",
        show(path),
        all.len() + empty.len(),
        if all.len() + empty.len() == 1 {
            ""
        } else {
            "s"
        },
        bytes(size)
    );
    for t in &mut all {
        let cols: Vec<(usize, &str, &str, bool)> = t
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| matches(filter, &c.name, &c.type_name))
            .map(|(i, c)| (i + 1, c.name.as_str(), c.type_name.as_str(), true))
            .collect();
        if filter.is_none() || !cols.is_empty() {
            let hidden = if t.hidden { " (hidden)" } else { "" };
            writeln!(s, "  {}{hidden}: {} rows", t.name, thousands(t.rows)).ok();
            s += &column_lines(&cols, "  ");
        }
        t.columns.retain(|c| matches(filter, &c.name, &c.type_name));
    }
    all.retain(|t| filter.is_none() || !t.columns.is_empty());
    if filter.is_none() {
        for name in &empty {
            writeln!(s, "  {name}: empty").ok();
        }
    }
    let value = json!({
        "path": show(path),
        "kind": "xlsx",
        "size_bytes": size,
        "sheets": all,
        "empty_sheets": empty,
    });
    Ok((s, value))
}
