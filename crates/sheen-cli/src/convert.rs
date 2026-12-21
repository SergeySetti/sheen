//! `sheen convert`: CSV, TSV, JSON, JSON Lines, PostgreSQL COPY text and SQLite to Parquet.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, bail};
use serde_json::json;
use sheen_core::dialect::{self, Dialect};
use sheen_core::encoding::{self, ScanOptions, TextScan};
use sheen_core::fmt::{bytes, thousands};
use sheen_core::sniff::{self, FileKind, TextFormat};
use sheen_formats::convert::{
    self, Codec, ConvertOptions, Layout, Partitions, SqliteSource, Summary, TextInput,
};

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
    let ui = Ui::new(global);
    let parts = partitions(args)?;
    if args.resume && parts.rows.is_none() && parts.mem.is_none() {
        bail!(
            "--resume continues a partitioned run: add the --partition-rows or --partition-mem \
             it was started with (a single Parquet file can't be continued)"
        );
    }
    let inputs = inputs::collect(global, &args.inputs, args.glob.as_deref(), ui)?;
    let mut failed = inputs.failed;
    if inputs.files.is_empty() {
        bail!("no input files");
    }
    let (mut dbs, mut texts) = (Vec::new(), Vec::new());
    for f in inputs.files {
        match text::probe(&f) {
            Ok((FileKind::Sqlite, comp)) => match text::require_plain(&f, FileKind::Sqlite, comp) {
                Ok(()) => dbs.push(f),
                Err(e) => {
                    ui.error(format!("{e:#}"));
                    failed += 1;
                }
            },
            Ok(_) => texts.push(f),
            Err(e) => {
                ui.error(format!("{}: {e:#}", show(&f)));
                failed += 1;
            }
        }
    }
    if dbs.is_empty() && (!args.table.is_empty() || args.query.is_some() || args.list_tables) {
        bail!("--table, -q and --list-tables are for SQLite databases, and no input is one");
    }
    if args.list_tables {
        for db in &dbs {
            list_tables(db, ui)?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    if !dbs.is_empty() && !texts.is_empty() && is_file_target(args.output.as_deref()) {
        bail!(
            "-o FILE takes one kind of input, but there are SQLite databases and text files; \
             convert them separately, or give -o a folder"
        );
    }

    let mut rejects = 0;
    let mut work: Vec<Job> = Vec::new();
    for db in &dbs {
        match sqlite_jobs(db, args) {
            Ok(j) => work.extend(j),
            Err(e) => {
                ui.error(format!("{e:#}"));
                failed += 1;
            }
        }
    }
    if !texts.is_empty() {
        for (files, out) in jobs(&texts, args.output.as_deref())? {
            work.push(Job::Text(files, out));
        }
    }
    let mut seen = std::collections::HashSet::new();
    for j in &work {
        if !seen.insert(j.output().to_path_buf()) {
            bail!(
                "two inputs would both be written to {}; give -o a folder per database",
                show(j.output())
            );
        }
    }
    for j in work {
        let r = match &j {
            Job::Text(files, out) => convert_one(files, out, args, parts, global, ui),
            Job::Sqlite(db, src, out) => convert_sqlite(db, src, out, args, parts, global, ui),
        };
        match r {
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

/// One output to write.
enum Job {
    Text(Vec<PathBuf>, PathBuf),
    Sqlite(PathBuf, SqliteSource, PathBuf),
}

impl Job {
    fn output(&self) -> &Path {
        match self {
            Self::Text(_, o) | Self::Sqlite(_, _, o) => o,
        }
    }
}

/// `-o` names a file (not a folder).
fn is_file_target(output: Option<&Path>) -> bool {
    output.is_some_and(|o| {
        let s = o.to_string_lossy();
        !(o.is_dir() || s.ends_with('/') || s.ends_with('\\'))
    })
}

/// `--partition-rows` and `--partition-mem`.
fn partitions(args: &ConvertArgs) -> anyhow::Result<Partitions> {
    if args.partition_rows == Some(0) {
        bail!("--partition-rows: give a number of rows above 0");
    }
    let mem = match args.partition_mem.as_deref() {
        None => None,
        Some(s) => Some(parse_size(s).ok_or_else(|| {
            anyhow::anyhow!("--partition-mem: a size such as 512M, 4G or 1.5G expected, got {s:?}")
        })?),
    };
    Ok(Partitions {
        rows: args.partition_rows,
        mem,
    })
}

/// `4G`, `512M`, `1.5GiB`, `100k`, `1000` (bytes; units are powers of 1024).
fn parse_size(s: &str) -> Option<u64> {
    let t = s.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: f64 = num.parse().ok()?;
    let unit = unit.trim().to_ascii_lowercase();
    let unit = unit
        .strip_suffix("ib")
        .or_else(|| unit.strip_suffix('b'))
        .unwrap_or(&unit);
    let mult: u64 = match unit {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        "t" => 1 << 40,
        _ => return None,
    };
    let v = n * mult as f64;
    (v >= 1.0 && v.is_finite()).then_some(v as u64)
}

/// Checks that `out` (or its parts) may be written, and says what a resume will do.
fn check_target(out: &Path, args: &ConvertArgs, parts: Partitions, ui: Ui) -> anyhow::Result<()> {
    let partitioned = parts.rows.is_some() || parts.mem.is_some();
    if !partitioned {
        if out.exists() && !args.force {
            bail!("{} exists; add --force to overwrite it", show(out));
        }
        return Ok(());
    }
    let first = convert::part_name(out, 0);
    let sidecar = convert::progress_path(out);
    match (sidecar.exists(), args.resume) {
        (true, true) => {
            if let Some(c) = convert::load_checkpoint(out)? {
                ui.info(format!(
                    "{}: continuing an interrupted run: {} parts with {} rows are done",
                    show(out),
                    c.next_part,
                    thousands(c.rows)
                ));
            }
        }
        (true, false) if !args.force => bail!(
            "{} is left from an interrupted run; add --resume to continue it, or --force to \
             start over",
            show(&sidecar)
        ),
        (false, true) if first.exists() && !args.force => bail!(
            "{} exists, and there is no {} to continue from (that run finished); add --force \
             to convert again",
            show(&first),
            show(&sidecar)
        ),
        (false, true) => ui.info(format!(
            "{}: nothing to resume; starting from the beginning",
            show(out)
        )),
        _ if first.exists() && !args.force => {
            bail!(
                "{} exists; add --force to overwrite the parts",
                show(&first)
            )
        }
        _ => {}
    }
    Ok(())
}

fn options(
    args: &ConvertArgs,
    parts: Partitions,
    global: &GlobalOpts,
    all_text: bool,
    preamble: String,
) -> ConvertOptions {
    let defaults = ConvertOptions::default();
    ConvertOptions {
        workers: global.threads.unwrap_or(defaults.workers).max(1),
        row_group_rows: args.batch.max(1),
        infer_rows: args.infer_rows.unwrap_or(args.batch).max(1),
        all_text: args.all_text || all_text,
        nulls: args.text.null.clone(),
        codec: match args.compression {
            Compression::Zstd => Codec::Zstd,
            Compression::Snappy => Codec::Snappy,
            Compression::Lz4 => Codec::Lz4,
            Compression::Gzip => Codec::Gzip,
            Compression::None => Codec::None,
        },
        preamble,
        partitions: parts,
        resume: args.resume,
        // Test hook for the kill-and-resume tests: die like a killed process.
        abort_after_parts: std::env::var("SHEEN_TEST_ABORT_AFTER_PARTS")
            .ok()
            .and_then(|v| v.parse().ok()),
        ..defaults
    }
}

fn show_progress(ui: Ui, p: convert::Progress) {
    let pct = if p.bytes_total > 0 {
        format!(
            "{:3.0}% {} / {} · ",
            p.bytes_read as f64 * 100.0 / p.bytes_total as f64,
            bytes(p.bytes_read),
            bytes(p.bytes_total)
        )
    } else {
        String::new()
    };
    let rows = match p.rows_total {
        Some(t) => format!("{} / {} rows", thousands(p.rows), thousands(t)),
        None => format!("{} rows", thousands(p.rows)),
    };
    ui.progress(format!("{pct}{rows} · {} rejects", thousands(p.rejects)));
}

/// `--list-tables`: one line per table or view on stdout.
fn list_tables(db: &Path, ui: Ui) -> anyhow::Result<()> {
    let tables = convert::list_tables(db)?;
    if ui.jsonl {
        for t in &tables {
            println!(
                "{}",
                serde_json::to_string(&json!({ "file": show(db), "table": t }))?
            );
        }
        return Ok(());
    }
    if tables.is_empty() {
        println!("{}: no tables", show(db));
        return Ok(());
    }
    let w = tables
        .iter()
        .map(|t| t.name.chars().count())
        .max()
        .unwrap_or(0);
    println!("{}", show(db));
    for t in &tables {
        println!(
            "  {:<w$}  {:<5}  {:>14} rows  {:>4} columns",
            t.name,
            t.kind,
            thousands(t.rows),
            t.columns
        );
    }
    Ok(())
}

/// Which tables of `db` go where. No `-o`: `<db>_parquet/<table>.parquet` next to the
/// database, as the draft does; `-o FOLDER/`: `FOLDER/<table>.parquet`; `-o FILE`: one table
/// or `-q`.
fn sqlite_jobs(db: &Path, args: &ConvertArgs) -> anyhow::Result<Vec<Job>> {
    let file_target = is_file_target(args.output.as_deref());
    if let Some(q) = &args.query {
        let Some(out) = args.output.as_ref().filter(|_| file_target) else {
            bail!("{}: -q needs -o FILE.parquet", show(db));
        };
        return Ok(vec![Job::Sqlite(
            db.to_path_buf(),
            SqliteSource::Query(q.clone()),
            out.clone(),
        )]);
    }
    let tables = convert::tables_to_convert(db, &args.table)?;
    if tables.is_empty() {
        bail!("{}: the database has no tables", show(db));
    }
    let dir = match &args.output {
        Some(o) if file_target => {
            if tables.len() > 1 {
                bail!(
                    "{}: -o FILE takes one table, but there are {}; give --table NAME, or -o a \
                     folder",
                    show(db),
                    tables.len()
                );
            }
            return Ok(vec![Job::Sqlite(
                db.to_path_buf(),
                SqliteSource::Table(tables[0].clone()),
                o.clone(),
            )]);
        }
        Some(o) => o.clone(),
        None => {
            let stem = db
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            db.with_file_name(format!("{stem}_parquet"))
        }
    };
    Ok(tables
        .into_iter()
        .map(|t| {
            let out = dir.join(format!("{}.parquet", safe_file_name(&t)));
            Job::Sqlite(db.to_path_buf(), SqliteSource::Table(t), out)
        })
        .collect())
}

/// A table name as a file name: characters Windows forbids become `_`.
fn safe_file_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if "<>:\"/\\|?*".contains(c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim_matches([' ', '.']).to_string();
    if s.is_empty() { "table".into() } else { s }
}

fn convert_sqlite(
    db: &Path,
    src: &SqliteSource,
    out: &Path,
    args: &ConvertArgs,
    parts: Partitions,
    global: &GlobalOpts,
    ui: Ui,
) -> anyhow::Result<Summary> {
    if same_file(db, out) {
        bail!("{}: the output would overwrite the input", show(out));
    }
    check_target(out, args, parts, ui)?;
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| show(dir))?;
    }
    let what = match src {
        SqliteSource::Table(t) => format!("table {t}"),
        SqliteSource::Query(_) => "query".to_string(),
    };
    ui.info(format!("{}: SQLite, {what}", show(db)));
    let opts = options(args, parts, global, false, String::new());
    let s = convert::run_sqlite(db, src, out, &opts, &mut |p| show_progress(ui, p));
    ui.progress_done();
    let s = s?;
    report(&s, global, ui)?;
    Ok(s)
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
    parts: Partitions,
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
    check_target(out, args, parts, ui)?;
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| show(dir))?;
    }
    for p in &prepared {
        ui.info(format!("{}: {}", show(&p.input.path), p.about));
    }

    let is_pgcopy = matches!(first.layout, Layout::Pgcopy { .. });
    let opts = options(args, parts, global, is_pgcopy, first.preamble.clone());
    let inputs: Vec<TextInput> = prepared.iter().map(|p| p.input.clone()).collect();
    let layout = first.layout.clone();
    let s = convert::run(&inputs, &layout, out, &opts, &mut |p| show_progress(ui, p));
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
    if s.files.len() > 1 || s.files.first().is_some_and(|f| *f != s.output) {
        let name = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned());
        let (a, b) = (
            s.files.first().and_then(name).unwrap_or_default(),
            s.files.last().and_then(name).unwrap_or_default(),
        );
        line += &if s.files.len() == 1 {
            format!(" in 1 part ({a})")
        } else {
            format!(" in {} parts ({a} … {b})", s.files.len())
        };
    }
    if s.rejects > 0 {
        let at = s.rejects_file.as_deref().map(show).unwrap_or_default();
        line += &format!(", {} rejected rows in {at}", thousands(s.rejects));
    }
    ui.info(line);
    let mut notes = Vec::new();
    if let Some(r) = s.resumed_rows {
        notes.push(format!(
            "continued an interrupted run: {} rows were written before",
            thousands(r)
        ));
    }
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
            bail!("a SQLite database");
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
        TextFormat::Json => Ok(Prepared {
            input: input(0),
            layout: Layout::Json {
                source_key: args.source_key.clone(),
                flatten: args.flatten,
            },
            preamble: String::new(),
            about: format!("JSON{}, {enc}", json_about(args)),
        }),
        TextFormat::Jsonl => {
            let skip = args.text.skip_lines.unwrap_or(0);
            Ok(Prepared {
                input: input(skip),
                layout: Layout::Jsonl {
                    source_key: args.source_key.clone(),
                    flatten: args.flatten,
                },
                preamble: preamble(&st, skip),
                about: format!("JSON Lines{}, {enc}", json_about(args)),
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

fn json_about(args: &ConvertArgs) -> String {
    let mut s = String::new();
    if let Some(k) = &args.source_key {
        s += &format!(" (records under `{k}`)");
    }
    if args.flatten {
        s += ", nested objects flattened";
    }
    s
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
        (Layout::Jsonl { .. }, Layout::Jsonl { .. })
        | (Layout::Json { .. }, Layout::Json { .. }) => true,
        _ => false,
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (dunce::canonicalize(a), dunce::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}
