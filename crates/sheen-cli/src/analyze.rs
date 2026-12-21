//! `sheen analyze`: per file, the encoding, format, dialect, preamble and header, and the
//! exact command to run next.

use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use serde::Serialize;
use sheen_core::compress::Compression;
use sheen_core::dialect::{self, Dialect};
use sheen_core::encoding::{self, ScanOptions, TextEncoding, TextScan};
use sheen_core::fmt::{bytes, thousands};
use sheen_core::sniff::{self, TextFormat};

use crate::cli::{AnalyzeArgs, Format, GlobalOpts};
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
    let inputs = inputs::collect(global, &args.inputs, None, ui)?;
    let mut failed = inputs.failed;
    let mut shown = 0;
    for path in &inputs.files {
        match analyze(path, args) {
            Ok(r) => {
                if ui.jsonl {
                    println!("{}", serde_json::to_string(&r)?);
                } else {
                    if shown > 0 {
                        println!();
                    }
                    print!("{}", render(&r));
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

fn analyze(path: &Path, args: &AnalyzeArgs) -> anyhow::Result<Report> {
    text::require_text(path, "analyze")?;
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
        Some(Format::Sqlite) => anyhow::bail!("-f sqlite: {} is not a SQLite database", show(path)),
        Some(Format::Mysql) => anyhow::bail!("`analyze -f mysql` is not implemented yet"),
    };
    let dialect = if format == TextFormat::Csv {
        let opts = text::dialect_options(&args.text, args.format == Some(Format::Tsv))?;
        Some(dialect::detect(&st.head, st.head_is_all, &opts))
    } else {
        None
    };
    let target = text::parquet_target(path);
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
    write!(cmd, " -o {}", quote(&show(target))).ok();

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
