//! `sheen convert`: CSV, TSV, JSON Lines and PostgreSQL COPY text to Parquet.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, bail};
use serde_json::json;
use sheen_core::dialect::{self, Dialect};
use sheen_core::encoding::{self, ScanOptions, TextScan};
use sheen_core::fmt::{bytes, thousands};
use sheen_core::sniff::{self, FileKind, TextFormat};
use sheen_formats::convert::{self, Codec, ConvertOptions, Layout, Summary, TextInput};

use crate::cli::{Compression, ConvertArgs, Format, GlobalOpts};
use crate::inputs;
use crate::text;
use crate::ui::{Ui, show};

/// One input, read and understood.
struct Prepared {
    input: TextInput,
    layout: Layout,
    preamble: String,
    about: String,
}

pub(crate) fn run(args: &ConvertArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let later = [
        (args.partition_rows.is_some(), "--partition-rows"),
        (args.partition_mem.is_some(), "--partition-mem"),
        (args.resume, "--resume"),
        (args.flatten, "--flatten"),
        (args.table.is_some(), "--table"),
        (args.query.is_some(), "-q"),
        (args.list_tables, "--list-tables"),
    ];
    if let Some((_, flag)) = later.iter().find(|(on, _)| *on) {
        bail!("`convert {flag}` is not implemented yet (milestone M4)");
    }
    let ui = Ui::new(global);
    let inputs = inputs::collect(global, &args.inputs, args.glob.as_deref(), ui)?;
    let mut failed = inputs.failed;
    if inputs.files.is_empty() {
        bail!("no input files");
    }

    let mut rejects = 0;
    for (files, out) in jobs(&inputs.files, args.output.as_deref())? {
        match convert_one(&files, &out, args, global, ui) {
            Ok(s) => rejects += s.rejects,
            Err(e) => {
                ui.error(format!("{e:#}"));
                failed += 1;
            }
        }
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else if args.fail_on_rejects && rejects > 0 {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

/// Which inputs go to which output. `-o` a folder (existing, or ending in a slash): one file
/// per input inside it. `-o` a file: every input into it. No `-o`: one file per input, next
/// to it.
fn jobs(files: &[PathBuf], output: Option<&Path>) -> anyhow::Result<Vec<(Vec<PathBuf>, PathBuf)>> {
    let one_each = |dir: Option<&Path>| {
        files
            .iter()
            .map(|f| {
                let t = text::parquet_target(f);
                let t = match dir {
                    Some(d) => d.join(t.file_name().unwrap_or_default()),
                    None => t,
                };
                (vec![f.clone()], t)
            })
            .collect()
    };
    Ok(match output {
        None => one_each(None),
        Some(o) => {
            let s = o.to_string_lossy();
            if o.is_dir() || s.ends_with('/') || s.ends_with('\\') {
                std::fs::create_dir_all(o).with_context(|| show(o))?;
                one_each(Some(o))
            } else {
                vec![(files.to_vec(), o.to_path_buf())]
            }
        }
    })
}

fn convert_one(
    files: &[PathBuf],
    out: &Path,
    args: &ConvertArgs,
    global: &GlobalOpts,
    ui: Ui,
) -> anyhow::Result<Summary> {
    let mut prepared = Vec::new();
    for f in files {
        if same_file(f, out) {
            bail!("{}: the output would overwrite the input", show(out));
        }
        prepared.push(prepare(f, args).with_context(|| show(f))?);
    }
    let first = &prepared[0];
    for p in &prepared[1..] {
        if !same_shape(&first.layout, &p.layout) {
            bail!(
                "{} and {} have different columns or formats; convert them to separate files \
                 (-o FOLDER/)",
                show(&first.input.path),
                show(&p.input.path)
            );
        }
    }
    if out.exists() && !args.force {
        bail!("{} exists; add --force to overwrite it", show(out));
    }
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| show(dir))?;
    }
    for p in &prepared {
        ui.info(format!("{}: {}", show(&p.input.path), p.about));
    }

    let is_pgcopy = matches!(first.layout, Layout::Pgcopy { .. });
    let defaults = ConvertOptions::default();
    let opts = ConvertOptions {
        workers: global.threads.unwrap_or(defaults.workers).max(1),
        row_group_rows: args.batch.max(1),
        infer_rows: args.infer_rows.unwrap_or(args.batch).max(1),
        all_text: args.all_text || is_pgcopy,
        nulls: args.text.null.clone(),
        codec: match args.compression {
            Compression::Zstd => Codec::Zstd,
            Compression::Snappy => Codec::Snappy,
            Compression::Lz4 => Codec::Lz4,
            Compression::Gzip => Codec::Gzip,
            Compression::None => Codec::None,
        },
        preamble: first.preamble.clone(),
        ..defaults
    };
    let inputs: Vec<TextInput> = prepared.iter().map(|p| p.input.clone()).collect();
    let layout = first.layout.clone();
    let s = convert::run(&inputs, &layout, out, &opts, &mut |p| {
        let pct = if p.bytes_total > 0 {
            format!(
                "{:3.0}% ",
                p.bytes_read as f64 * 100.0 / p.bytes_total as f64
            )
        } else {
            String::new()
        };
        ui.progress(format!(
            "{pct}{} / {} · {} rows · {} rejects",
            bytes(p.bytes_read),
            bytes(p.bytes_total),
            thousands(p.rows),
            thousands(p.rejects)
        ));
    });
    ui.progress_done();
    let s = s?;
    report(&s, global, ui)?;
    Ok(s)
}

fn report(s: &Summary, global: &GlobalOpts, ui: Ui) -> anyhow::Result<()> {
    if ui.jsonl {
        println!("{}", serde_json::to_string(&json!({ "convert": s }))?);
        return Ok(());
    }
    let mut line = format!(
        "{}: {} rows, {} columns",
        show(&s.output),
        thousands(s.rows),
        s.columns
    );
    if s.rejects > 0 {
        let at = s.rejects_file.as_deref().map(show).unwrap_or_default();
        line += &format!(", {} rejected rows in {at}", thousands(s.rejects));
    }
    ui.info(line);
    let mut notes = Vec::new();
    if s.repeated_headers > 0 {
        notes.push(format!(
            "{} repeated header lines skipped",
            thousands(s.repeated_headers)
        ));
    }
    if s.comments > 0 {
        notes.push(format!("{} comment lines skipped", thousands(s.comments)));
    }
    if s.extra_values > 0 {
        notes.push(format!(
            "{} values that didn't fit their column are in _extra",
            thousands(s.extra_values)
        ));
    }
    if s.replacements > 0 {
        notes.push(format!(
            "{} bytes that didn't decode became U+FFFD",
            thousands(s.replacements)
        ));
    }
    if s.forced_cuts > 0 {
        notes.push(format!(
            "{} times a quoted field ran on past 64 MiB: probably a stray quote; try -d with \
             another delimiter or check the rejects",
            thousands(s.forced_cuts)
        ));
    }
    for n in notes {
        ui.info(format!("  {n}"));
    }
    if global.stats {
        let t = &s.timings;
        ui.info(format!(
            "  time: {:.2}s total; read+decode {:.2}s, parse {:.2}s (all workers), write {:.2}s; \
             {}/s",
            t.total,
            t.read,
            t.parse,
            t.write,
            bytes((s.bytes_read as f64 / t.total.max(1e-9)) as u64)
        ));
    }
    Ok(())
}

fn prepare(path: &Path, args: &ConvertArgs) -> anyhow::Result<Prepared> {
    let (kind, comp) = text::probe(path)?;
    match kind {
        FileKind::Parquet => bail!("already a Parquet file"),
        FileKind::Sqlite => {
            text::require_plain(path, kind, comp)?;
            return Err(
                sheen_core::Error::NotImplemented("convert from SQLite (milestone M4)").into(),
            );
        }
        FileKind::Text => {}
    }
    let forced = text::encoding(args.text.from.as_deref())?;
    let st = encoding::scan(
        path,
        &ScanOptions {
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
        Some(Format::Sqlite) => bail!("-f sqlite: not a SQLite database"),
        Some(Format::Mysql) => {
            return Err(
                sheen_core::Error::NotImplemented("convert -f mysql (milestone M8)").into(),
            );
        }
    };
    let enc = st.label();
    let input = |skip_lines| TextInput {
        path: path.to_path_buf(),
        encoding: st.encoding,
        skip_lines,
    };
    match format {
        TextFormat::Json => Err(sheen_core::Error::NotImplemented(
            "convert -f json (a JSON array or concatenated objects; milestone M4)",
        )
        .into()),
        TextFormat::Jsonl => {
            let skip = args.text.skip_lines.unwrap_or(0);
            Ok(Prepared {
                input: input(skip),
                layout: Layout::Jsonl {
                    source_key: args.source_key.clone(),
                },
                preamble: preamble(&st, skip),
                about: format!("JSON Lines, {enc}"),
            })
        }
        TextFormat::Pgcopy => {
            let skip = args.text.skip_lines.unwrap_or(0);
            let found = lines(&st.head, st.head_is_all)
                .skip(skip as usize)
                .find(|l| !l.is_empty() && *l != "\\.")
                .map(|l| l.split('\t').count());
            let columns = found.unwrap_or(args.names.len().max(1));
            let names = names(&args.names, columns)?;
            Ok(Prepared {
                input: input(skip),
                about: format!("PostgreSQL COPY text, {enc}, {columns} columns, all text"),
                layout: Layout::Pgcopy { names },
                preamble: preamble(&st, skip),
            })
        }
        TextFormat::Csv => {
            let opts = text::dialect_options(&args.text, args.format == Some(Format::Tsv))?;
            let d = dialect::detect(&st.head, st.head_is_all, &opts);
            let skip = d.skip_lines();
            let header = d.header.then(|| {
                lines(&st.head, st.head_is_all)
                    .nth(skip as usize)
                    .map(|l| dialect::split_fields(l, d.delimiter))
                    .unwrap_or_default()
            });
            let names = if args.names.is_empty() {
                d.names.clone()
            } else {
                names(&args.names, d.columns)?
            };
            Ok(Prepared {
                input: input(skip + u64::from(d.header)),
                about: describe_csv(&d, &enc),
                layout: Layout::Delimited {
                    delimiter: (!d.single_column).then_some(d.delimiter),
                    quote: (!d.single_column).then_some(d.quote),
                    names,
                    header,
                    comment: args.text.comment.clone(),
                },
                preamble: preamble(&st, skip),
            })
        }
    }
}

fn describe_csv(d: &Dialect, enc: &str) -> String {
    let shape = if d.single_column {
        "one column per line".to_string()
    } else {
        format!(
            "{}-separated, {} columns",
            dialect::delimiter_name(d.delimiter),
            d.columns
        )
    };
    let header = if d.header {
        format!("header on line {}", d.start_line)
    } else {
        format!("no header, data from line {}", d.start_line)
    };
    let mut s = format!("CSV, {enc}, {shape}, {header}");
    if d.preamble.lines > 0 {
        s += &format!(" (preamble {})", d.preamble.describe());
    }
    s
}

/// `--names`, checked against the column count, or `col_1 ... col_N`.
fn names(given: &[String], columns: usize) -> anyhow::Result<Vec<String>> {
    if given.is_empty() {
        return Ok((1..=columns).map(|i| format!("col_{i}")).collect());
    }
    if given.len() != columns {
        bail!(
            "--names gives {} names, but the data has {columns} columns",
            given.len()
        );
    }
    Ok(given.iter().map(|n| n.trim().to_string()).collect())
}

/// Lines of the decoded sample, as the dialect detection counts them (split at LF).
fn lines(head: &str, complete: bool) -> impl Iterator<Item = &str> {
    let mut text = head;
    if !complete && let Some(i) = text.rfind('\n') {
        text = &text[..=i];
    }
    text.strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
}

/// The first `skip` lines, for the `sheen.preamble` metadata.
fn preamble(st: &TextScan, skip: u64) -> String {
    if skip == 0 {
        return String::new();
    }
    lines(&st.head, st.head_is_all)
        .take(skip as usize)
        .collect::<Vec<_>>()
        .join("\n")
}

fn same_shape(a: &Layout, b: &Layout) -> bool {
    match (a, b) {
        (
            Layout::Delimited {
                delimiter: d1,
                names: n1,
                ..
            },
            Layout::Delimited {
                delimiter: d2,
                names: n2,
                ..
            },
        ) => d1 == d2 && n1 == n2,
        (Layout::Pgcopy { names: n1 }, Layout::Pgcopy { names: n2 }) => n1 == n2,
        (Layout::Jsonl { .. }, Layout::Jsonl { .. }) => true,
        _ => false,
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (dunce::canonicalize(a), dunce::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}
