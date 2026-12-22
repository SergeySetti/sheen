//! `sheen analyze`: per file, the encoding, format, dialect, preamble and header, and the
//! exact command to run next.

use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use serde::Serialize;
use serde_json::json;
use sheen_core::compress::Compression;
use sheen_core::dialect::{self, Dialect};
use sheen_core::encoding::{self, ScanOptions, TextEncoding, TextScan};
use sheen_core::expand::Archives;
use sheen_core::fmt::{bytes, thousands};
use sheen_core::sniff::{self, FileKind, TextFormat};
use sheen_formats::convert::{self, TableInfo};
use sheen_formats::{parquet_info, sqlite_info};

use crate::cli::{AnalyzeArgs, Format, GlobalOpts};
use crate::history::{self, Entry};
use crate::inputs;
use crate::text;
use crate::ui::{Ui, quote, show};

#[derive(Debug, Serialize)]
struct Report {
    path: String,
    kind: &'static str,
    format: TextFormat,
    size_bytes: u64,
    compression: Compression,
    encoding: EncodingReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    dialect: Option<Dialect>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<LinesReport>,
    /// MySQL dump: the tables in the sample.
    #[serde(skip_serializing_if = "Option::is_none")]
    tables: Option<Vec<TableInfo>>,
    target: String,
    commands: Vec<String>,
    notes: Vec<String>,
}

#[derive(Debug, Serialize)]
struct EncodingReport {
    name: TextEncoding,
    label: String,
    sure: bool,
    bom: Option<encoding::Bom>,
    invalid_sequences: u64,
    first_invalid_offset: Option<u64>,
    invalid_context: Option<String>,
    line_endings: String,
    scanned_bytes: u64,
    full_scan: bool,
    nul_bytes: u64,
    non_ascii_bytes: u64,
}

#[derive(Debug, Serialize)]
struct LinesReport {
    count: u64,
    estimated: bool,
}

pub(crate) fn run(args: &AnalyzeArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let inputs = inputs::collect(global, &args.inputs, None, Archives::Members, ui)?;
    let mut failed = inputs.failed;
    let mut shown = 0;
    let mut seen = Vec::new();
    #[cfg(feature = "mongo")]
    let mut reports = Vec::new();
    for path in &inputs.files {
        match analyze_any(path, args) {
            Ok((human, value)) => {
                // Only files named one by one: a folder would push everything else out.
                if !args.no_history && inputs.named.contains(path) {
                    seen.extend(history_entry(path, &value));
                }
                if ui.jsonl {
                    println!("{}", serde_json::to_string(&value)?);
                } else {
                    if shown > 0 {
                        println!();
                    }
                    print!("{human}");
                }
                shown += 1;
                #[cfg(feature = "mongo")]
                reports.push(value);
            }
            Err(e) => {
                ui.error(format!("{e:#}"));
                failed += 1;
            }
        }
    }
    history::remember(seen, ui);
    #[cfg(feature = "mongo")]
    crate::mongo::parquet_files(&args.mongo, &reports, ui)?;
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn history_entry(path: &Path, report: &serde_json::Value) -> Option<Entry> {
    let kind = match report["kind"].as_str()? {
        "text" => report["format"].as_str()?,
        k => k,
    };
    Some(Entry {
        path: history::key(path)?,
        kind: kind.to_string(),
        size_bytes: report["size_bytes"].as_u64()?,
        rows: report["num_rows"].as_i64(),
        columns: report["columns"].as_array().map(Vec::len),
        sheet: None,
        at: history::now(),
    })
}

/// The report for one file: text for people, and the same as JSON.
fn analyze_any(path: &Path, args: &AnalyzeArgs) -> anyhow::Result<(String, serde_json::Value)> {
    let (kind, comp) = text::probe(path)?;
    text::require_plain(path, kind, comp)?;
    match kind {
        FileKind::Parquet => parquet(path),
        FileKind::Sqlite => sqlite(path),
        FileKind::Xlsx => xlsx(path, args),
        FileKind::Text => {
            let r = analyze(path, args)?;
            Ok((render(&r), serde_json::to_value(&r)?))
        }
    }
}

fn parquet(path: &Path) -> anyhow::Result<(String, serde_json::Value)> {
    let info = parquet_info::read_footer(path)?;
    let blobs: Vec<&str> = info
        .columns
        .iter()
        .filter(|c| c.is_blob())
        .map(|c| c.name.as_str())
        .collect();
    let mut notes = Vec::new();
    if !blobs.is_empty() {
        let mut list = blobs.iter().take(8).copied().collect::<Vec<_>>().join(", ");
        if blobs.len() > 8 {
            list += ", ...";
        }
        notes.push(format!(
            "{} BLOB column{} raw bytes, maybe text in another encoding: {list}",
            blobs.len(),
            if blobs.len() == 1 { " holds" } else { "s hold" }
        ));
    }
    let keys: Vec<&str> = info.key_value.iter().map(|(k, _)| k.as_str()).collect();
    if !keys.is_empty() {
        notes.push(format!("key-value metadata: {}", keys.join(", ")));
    }
    let p = quote(&show(path));
    let commands = vec![format!("sheen head {p}"), format!("sheen sheet {p}")];

    let mut s = String::new();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    writeln!(s, "{name}  (Parquet)").ok();
    writeln!(s, "  path       {}", show(path)).ok();
    writeln!(s, "  size       {}", bytes(info.size_bytes)).ok();
    writeln!(
        s,
        "  rows       {} in {} row group{}",
        thousands(info.num_rows.max(0) as u64),
        info.row_groups,
        if info.row_groups == 1 { "" } else { "s" }
    )
    .ok();
    let codecs = if info.codecs.is_empty() {
        "none".to_string()
    } else {
        info.codecs.join(", ")
    };
    writeln!(s, "  codec      {codecs}").ok();
    if let Some(w) = &info.created_by {
        writeln!(s, "  writer     {w}").ok();
    }
    writeln!(
        s,
        "  read       {} (the footer only)",
        bytes(info.bytes_read)
    )
    .ok();
    writeln!(s, "Columns ({})", info.columns.len()).ok();
    let lines: Vec<(usize, &str, &str, bool)> = info
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| (i + 1, c.name.as_str(), c.type_name.as_str(), c.nullable))
        .collect();
    s += &crate::schema::column_lines(&lines, "");
    for n in &notes {
        writeln!(s, "  note       {n}").ok();
    }
    writeln!(s, "Next").ok();
    for c in &commands {
        writeln!(s, "  {c}").ok();
    }
    let value = json!({
        "path": show(path),
        "kind": "parquet",
        "size_bytes": info.size_bytes,
        "num_rows": info.num_rows,
        "row_groups": info.row_groups,
        "codecs": info.codecs,
        "created_by": info.created_by,
        "bytes_read": info.bytes_read,
        "encoding": {"name": "utf-8", "label": "UTF-8 (Parquet spec)", "blob_columns": blobs},
        "columns": info.columns,
        "key_value": info.key_value.iter().map(|(k, v)| json!({"key": k, "value": v})).collect::<Vec<_>>(),
        "commands": commands,
        "notes": notes,
    });
    Ok((s, value))
}

fn sqlite(path: &Path) -> anyhow::Result<(String, serde_json::Value)> {
    let info = sqlite_info::read_schema(path)?;
    let p = quote(&show(path));
    let mut out_dir = path.to_path_buf();
    let stem = path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out".into());
    out_dir.set_file_name(format!("{stem}_parquet"));
    let commands = vec![
        format!("sheen convert {p} -o {}", quote(&show(&out_dir))),
        format!("sheen convert {p} --list-tables"),
        format!("sheen head {p} -n 5"),
    ];
    let notes = vec![
        "declared types are hints only: SQLite lets any column hold any value; convert picks \
         types from the values really stored"
            .to_string(),
    ];
    let n_tables = info.tables.iter().filter(|t| t.kind == "table").count();
    let n_views = info.tables.len() - n_tables;

    let mut s = String::new();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    writeln!(s, "{name}  (SQLite database)").ok();
    writeln!(s, "  path       {}", show(path)).ok();
    writeln!(s, "  size       {}", bytes(info.size_bytes)).ok();
    writeln!(s, "  encoding   {} (PRAGMA encoding)", info.encoding).ok();
    writeln!(s, "Tables ({n_tables}) and views ({n_views})").ok();
    for t in &info.tables {
        let view = if t.kind == "view" { " (view)" } else { "" };
        let cols: Vec<String> = t
            .columns
            .iter()
            .map(|c| {
                if c.declared_type.is_empty() {
                    c.name.clone()
                } else {
                    format!("{} {}", c.name, c.declared_type)
                }
            })
            .collect();
        writeln!(s, "  {}{view}: {}", t.name, cols.join(", ")).ok();
    }
    for n in &notes {
        writeln!(s, "  note       {n}").ok();
    }
    writeln!(s, "Next").ok();
    for c in &commands {
        writeln!(s, "  {c}").ok();
    }
    let value = json!({
        "path": show(path),
        "kind": "sqlite",
        "size_bytes": info.size_bytes,
        "encoding": {"name": info.encoding},
        "tables": info.tables,
        "commands": commands,
        "notes": notes,
    });
    Ok((s, value))
}

fn xlsx(path: &Path, args: &AnalyzeArgs) -> anyhow::Result<(String, serde_json::Value)> {
    let size = std::fs::metadata(path)?.len();
    let (sheets, empty) = crate::schema::sheets(path, &text::sheet_options(&args.text, &[]))?;
    let p = quote(&show(path));
    let mut commands = vec![format!("sheen convert {p}")];
    if let [_, second, ..] = sheets.as_slice() {
        commands.push(format!("sheen convert {p} --sheet {}", quote(&second.name)));
    }
    commands.push(format!("sheen head {p} -n 5"));
    let mut notes = Vec::new();
    let errors: u64 = sheets.iter().map(|s| s.error_cells).sum();
    if errors > 0 {
        notes.push(format!(
            "{} cell{} with an error such as #N/A: NULL after convert",
            thousands(errors),
            if errors == 1 { "" } else { "s" }
        ));
    }

    let mut s = String::new();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    writeln!(s, "{name}  (Excel workbook)").ok();
    writeln!(s, "  path       {}", show(path)).ok();
    writeln!(s, "  size       {}", bytes(size)).ok();
    writeln!(s, "Sheets ({})", sheets.len() + empty.len()).ok();
    for t in &sheets {
        let hidden = if t.hidden { " (hidden)" } else { "" };
        let header = match t.header_row {
            Some(r) => format!("header on row {r}"),
            None => format!("no header, data from row {}", t.first_row),
        };
        let above = match t.preamble.len() {
            0 => String::new(),
            1 => ", 1 row above the table".into(),
            n => format!(", {n} rows above the table"),
        };
        writeln!(
            s,
            "  {}{hidden}: {} rows, {} columns, {header}{above}",
            t.name,
            thousands(t.rows),
            t.columns.len()
        )
        .ok();
        let cols: Vec<String> = t
            .columns
            .iter()
            .map(|c| format!("{} {}", c.name, c.type_name))
            .collect();
        writeln!(s, "    {}", cols.join(", ")).ok();
    }
    for e in &empty {
        writeln!(s, "  {e}: empty").ok();
    }
    for n in &notes {
        writeln!(s, "  note       {n}").ok();
    }
    writeln!(s, "Next").ok();
    for c in &commands {
        writeln!(s, "  {c}").ok();
    }
    let value = json!({
        "path": show(path),
        "kind": "xlsx",
        "size_bytes": size,
        "sheets": sheets,
        "empty_sheets": empty,
        "commands": commands,
        "notes": notes,
    });
    Ok((s, value))
}

fn analyze(path: &Path, args: &AnalyzeArgs) -> anyhow::Result<Report> {
    let forced = text::encoding(args.text.from.as_deref())?;
    let st = encoding::scan(
        path,
        &ScanOptions {
            full: args.full,
            forced,
            ..Default::default()
        },
    )?;
    let format = match args.format {
        None => sniff::text_format(path, &st.head, st.head_is_all),
        Some(Format::Csv | Format::Tsv) => TextFormat::Csv,
        Some(Format::Jsonl) => TextFormat::Jsonl,
        Some(Format::Json) => TextFormat::Json,
        Some(Format::Pgcopy) => TextFormat::Pgcopy,
        Some(Format::Xlsx) => anyhow::bail!("-f xlsx: {} is not an Excel workbook", show(path)),
        Some(Format::Sqlite) => anyhow::bail!("-f sqlite: {} is not a SQLite database", show(path)),
        Some(Format::Mysql) => TextFormat::Mysql,
    };
    let dialect = if format == TextFormat::Csv {
        let opts = text::dialect_options(&args.text, args.format == Some(Format::Tsv))?;
        Some(dialect::detect(&st.head, st.head_is_all, &opts))
    } else {
        None
    };
    let mysql = format == TextFormat::Mysql;
    let tables = mysql.then(|| convert::mysql_tables_in(&st.head));
    let target = if mysql {
        text::tables_target(path)
    } else {
        text::parquet_target(path)
    };
    let (commands, notes) = next_steps(path, &st, format, dialect.as_ref(), &target, args);
    Ok(Report {
        path: show(path),
        kind: "text",
        format,
        size_bytes: st.size,
        compression: st.compression,
        encoding: EncodingReport {
            name: st.encoding,
            label: st.label(),
            sure: st.sure,
            bom: st.bom,
            invalid_sequences: st.invalid,
            first_invalid_offset: st.first_invalid,
            invalid_context: st.invalid_context.clone(),
            line_endings: st.line_endings(),
            scanned_bytes: st.scanned,
            full_scan: st.full,
            nul_bytes: st.nul,
            non_ascii_bytes: st.non_ascii,
        },
        lines: st
            .lines()
            .map(|(count, estimated)| LinesReport { count, estimated }),
        dialect,
        tables,
        target: show(&target),
        commands,
        notes,
    })
}

fn next_steps(
    path: &Path,
    st: &TextScan,
    format: TextFormat,
    d: Option<&Dialect>,
    target: &Path,
    args: &AnalyzeArgs,
) -> (Vec<String>, Vec<String>) {
    let mut notes = Vec::new();
    let mut cmd = format!("sheen convert {} -f {}", quote(&show(path)), format.flag());
    if let Some(d) = d {
        write!(cmd, " -d {}", dialect::delimiter_arg(d.delimiter)).ok();
        write!(cmd, " --skip-lines {}", d.skip_lines()).ok();
        if !d.header {
            cmd += " --no-header";
        }
        if let Some(c) = &args.text.comment {
            write!(cmd, " --comment {}", quote(c)).ok();
        }
        if !d.null_tokens.is_empty() {
            let flags: Vec<String> = d
                .null_tokens
                .iter()
                .map(|t| format!("--null '{t}'"))
                .collect();
            notes.push(format!(
                "columns hold {} as markers: add {} to read them as NULL",
                d.null_tokens.join(", "),
                flags.join(" ")
            ));
        }
        if d.split_rows > 0 {
            notes.push(format!(
                "{} row{} broken over two lines by a line break inside a field",
                thousands(d.split_rows),
                if d.split_rows == 1 {
                    " looks"
                } else {
                    "s look"
                }
            ));
        }
        if d.deviating > 0 {
            notes.push(format!(
                "{} sample line{} with another field count: convert puts such rows in a .rejects file",
                thousands(d.deviating),
                if d.deviating == 1 { "" } else { "s" }
            ));
        }
    }
    if st.encoding != TextEncoding::Utf8 {
        write!(cmd, " --from {}", st.encoding.name()).ok();
    }
    // Only the slash says that it is a folder.
    let slash = if format == TextFormat::Mysql { "/" } else { "" };
    write!(cmd, " -o {}", quote(&(show(target) + slash))).ok();

    if st.encoding == TextEncoding::Utf8 && st.invalid > 0 {
        notes.push(
            "convert turns invalid bytes into U+FFFD and keeps every row; for a clean UTF-8 text \
             copy run the fix-utf8 command below"
                .into(),
        );
    }
    if st.nul > 0 && st.encoding.unit() == 1 {
        notes.push(format!(
            "{} NUL bytes: binary junk inside text",
            thousands(st.nul)
        ));
    }
    if st.is_clean_utf8() && !st.full {
        notes.push(
            "only a sample was checked: stray bad bytes can hide deeper (`sheen analyze --full` \
             checks every byte)"
                .into(),
        );
    }
    let mut commands = vec![cmd];
    if format == TextFormat::Mysql {
        commands.push(format!(
            "sheen convert {} --list-tables",
            quote(&show(path))
        ));
    }
    if !st.is_clean_utf8() {
        let mut fix = format!("sheen fix-utf8 {}", quote(&show(path)));
        if st.encoding != TextEncoding::Utf8 {
            write!(fix, " --from {}", st.encoding.name()).ok();
        }
        commands.push(fix);
    }
    (commands, notes)
}

fn render(r: &Report) -> String {
    let e = &r.encoding;
    let mut s = String::new();
    let name = Path::new(&r.path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let comp = if r.compression == Compression::None {
        String::new()
    } else {
        format!(", {}", r.compression.name())
    };
    writeln!(s, "{name}  ({}{comp})", r.format.describe()).ok();
    writeln!(s, "  path       {}", r.path).ok();
    writeln!(s, "  size       {}", bytes(r.size_bytes)).ok();
    writeln!(s, "Encoding").ok();
    writeln!(s, "  encoding   {}", e.label).ok();
    writeln!(s, "  BOM        {}", e.bom.map_or("none", |b| b.name())).ok();
    writeln!(s, "  lines end  {}", e.line_endings).ok();
    let scanned = if e.full_scan {
        if r.compression == Compression::None {
            "all of it".to_string()
        } else {
            format!("all of it, {} decompressed", bytes(e.scanned_bytes))
        }
    } else if r.compression == Compression::None {
        format!(
            "{} sampled from the start and 8 spots spread over it",
            bytes(e.scanned_bytes)
        )
    } else {
        format!("first {} decompressed", bytes(e.scanned_bytes))
    };
    writeln!(s, "  scanned    {scanned}").ok();
    if let (Some(off), Some(ctx)) = (e.first_invalid_offset, &e.invalid_context) {
        writeln!(s, "  first bad  offset {}: {ctx}", thousands(off)).ok();
    }
    writeln!(s, "Format").ok();
    if let Some(d) = &r.dialect {
        if d.single_column {
            writeln!(s, "  columns    1 (one value per line)").ok();
        } else {
            writeln!(s, "  delimiter  {}", dialect::delimiter_name(d.delimiter)).ok();
            writeln!(s, "  columns    {}", d.columns).ok();
        }
        if d.header {
            let mut names = d
                .names
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if d.names.len() > 8 {
                names += ", ...";
            }
            writeln!(s, "  header     line {}: {names}", d.start_line).ok();
        } else {
            writeln!(s, "  header     none; data starts on line {}", d.start_line).ok();
        }
        writeln!(s, "  preamble   {}", d.preamble.describe()).ok();
    } else {
        writeln!(s, "  format     {}", r.format.describe()).ok();
    }
    if let Some(tables) = &r.tables {
        let part = if e.full_scan || r.lines.as_ref().is_some_and(|l| !l.estimated) {
            ""
        } else {
            " in the sample"
        };
        writeln!(s, "  tables     {}{part}", tables.len()).ok();
        for t in tables {
            let cols = match t.columns {
                0 => String::new(),
                n => format!(", {n} columns"),
            };
            writeln!(s, "    {}: {} rows{cols}", t.name, thousands(t.rows)).ok();
        }
    }
    if let Some(l) = &r.lines {
        let t = thousands(l.count);
        if l.estimated {
            writeln!(s, "  lines      ~{t} (estimated)").ok();
        } else {
            writeln!(s, "  lines      {t}").ok();
        }
    }
    for n in &r.notes {
        writeln!(s, "  note       {n}").ok();
    }
    writeln!(s, "Next").ok();
    for c in &r.commands {
        writeln!(s, "  {c}").ok();
    }
    s
}
