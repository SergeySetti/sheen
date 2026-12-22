//! `sheen convert`: CSV, TSV, JSON, JSON Lines, PostgreSQL COPY text, SQLite,
//! MySQL dumps and Excel workbooks to Parquet.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;

use anyhow::{Context, bail};
use serde_json::json;
use sheen_core::compress;
use sheen_core::dialect::{self, Dialect};
use sheen_core::encoding::{self, ScanOptions, TextEncoding, TextScan};
use sheen_core::expand::Archives;
use sheen_core::fmt::{bytes, thousands};
use sheen_core::sniff::{self, FileKind, TextFormat};
use sheen_formats::convert::{
    self, Codec, ConvertOptions, Layout, MysqlJob, MysqlTarget, Partitions, SqliteSource, Summary,
    TextInput,
};

use sheen_formats::xlsx::{SheetInfo, SheetOptions, Workbook};

use crate::cli::{Compression, ConvertArgs, Format, GlobalOpts};
use crate::inputs;
use crate::text;
use crate::ui::{self, Bar, Done, Ui, show};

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
    let inputs = inputs::collect(
        global,
        &args.inputs,
        args.glob.as_deref(),
        Archives::Members,
        ui,
    )?;
    let mut failed = inputs.failed;
    if inputs.files.is_empty() {
        bail!("no input files");
    }
    let (mut dbs, mut texts, mut dumps, mut books) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for f in inputs.files {
        match text::probe(&f) {
            Ok((FileKind::Sqlite, comp)) => match text::require_plain(&f, FileKind::Sqlite, comp) {
                Ok(()) => dbs.push(f),
                Err(e) => {
                    ui.error(format!("{e:#}"));
                    failed += 1;
                }
            },
            Ok((FileKind::Xlsx, _)) => books.push(f),
            Ok((kind, _)) => match mysql_input(&f, kind, args) {
                Ok(Some(d)) => dumps.push(d),
                Ok(None) => texts.push(f),
                Err(e) => {
                    ui.error(ui::about(&f, &e));
                    failed += 1;
                }
            },
            Err(e) => {
                ui.error(ui::about(&f, &e));
                failed += 1;
            }
        }
    }
    if dbs.is_empty() && args.query.is_some() {
        bail!("-q is for SQLite databases, and no input is one");
    }
    let tables = !args.table.is_empty() || args.list_tables;
    if dbs.is_empty() && dumps.is_empty() && books.is_empty() && tables {
        bail!(
            "--table and --list-tables are for SQLite databases, MySQL dumps and Excel \
             workbooks, and no input is one"
        );
    }
    if args.resume && !dumps.is_empty() {
        bail!("--resume can't continue a MySQL dump; use --force to start over");
    }
    if args.list_tables {
        for db in &dbs {
            list_tables(db, &convert::list_tables(db)?, ui)?;
        }
        for d in &dumps {
            list_tables(&d.path, &convert::list_mysql_tables(d)?, ui)?;
        }
        for b in &books {
            list_tables(b, &list_sheets(b, args)?, ui)?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    let kinds = [
        dbs.is_empty(),
        texts.is_empty(),
        dumps.is_empty(),
        books.is_empty(),
    ];
    if kinds.iter().filter(|none| !**none).count() > 1 && is_file_target(args.output.as_deref()) {
        bail!(
            "-o FILE takes one kind of input, but there are several among SQLite databases, \
             MySQL dumps, Excel workbooks and other text files; convert them separately, or give -o a folder"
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
    let mut sheets = 0;
    for b in &books {
        match xlsx_jobs(b, args, ui) {
            Ok(j) => {
                sheets += j.len();
                work.extend(j);
            }
            Err(e) => {
                ui.error(format!("{e:#}"));
                failed += 1;
            }
        }
    }
    if sheets > 1 && is_file_target(args.output.as_deref()) {
        bail!(
            "-o FILE takes one sheet, but there are {sheets}; give --sheet NAME, or -o a folder \
             (ending in /)"
        );
    }
    work.extend(mysql_jobs(dumps, args));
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
            Job::Text(files, out) => {
                convert_one(files, out, args, parts, global, ui).map(|s| s.rejects)
            }
            Job::Sqlite(db, src, out) => {
                convert_sqlite(db, src, out, args, parts, global, ui).map(|s| s.rejects)
            }
            Job::Xlsx(book, info, out) => {
                convert_xlsx(book, info, out, args, parts, global, ui).map(|s| s.rejects)
            }
            Job::Mysql(inputs, out) => convert_mysql(inputs, out, args, parts, global, ui),
        };
        match r {
            Ok(n) => rejects += n,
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
    Mysql(Vec<TextInput>, MysqlTarget),
    /// A sheet of a workbook, which its other jobs share.
    Xlsx(Rc<RefCell<Book>>, Box<SheetInfo>, PathBuf),
}

/// An open workbook and how to read its sheets.
struct Book {
    path: PathBuf,
    book: Workbook,
    opts: SheetOptions,
}

impl Job {
    fn output(&self) -> &Path {
        match self {
            Self::Text(_, o) | Self::Sqlite(_, _, o) | Self::Xlsx(_, _, o) => o,
            Self::Mysql(_, MysqlTarget::File(o) | MysqlTarget::Folder(o)) => o,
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

fn show_progress(bar: &Bar, p: convert::Progress) {
    let done = match p.rows_total {
        Some(t) => Done::Count(p.rows, t),
        None => Done::Bytes(p.bytes_read, p.bytes_total),
    };
    bar.update(done, || {
        let rows = match p.rows_total {
            Some(_) => "rows".to_string(),
            None => format!("{} rows", thousands(p.rows)),
        };
        match p.rejects {
            0 => rows,
            n => format!("{rows}  {} rejected", thousands(n)),
        }
    });
}

/// `--list-tables`: one line per table or view on stdout.
fn list_tables(db: &Path, tables: &[convert::TableInfo], ui: Ui) -> anyhow::Result<()> {
    if ui.jsonl {
        for t in tables {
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
    for t in tables {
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
            let out = dir.join(format!("{}.parquet", sheen_core::path::safe_file_name(&t)));
            Job::Sqlite(db.to_path_buf(), SqliteSource::Table(t), out)
        })
        .collect())
}

/// `--list-tables` for a workbook.
fn list_sheets(path: &Path, args: &ConvertArgs) -> anyhow::Result<Vec<convert::TableInfo>> {
    let (sheets, empty) = crate::schema::sheets(path, &text::sheet_options(&args.text, &[]))?;
    let found = sheets.into_iter().map(|s| convert::TableInfo {
        name: s.name,
        kind: if s.hidden { "hidden" } else { "sheet" }.into(),
        rows: s.rows,
        columns: s.columns.len(),
    });
    let empty = empty.into_iter().map(|name| convert::TableInfo {
        name,
        kind: "empty".into(),
        rows: 0,
        columns: 0,
    });
    Ok(found.chain(empty).collect())
}

/// Which sheets of a workbook go where. One sheet with data: like a text file, to
/// `NAME.parquet`; several: to `NAME_parquet/<sheet>.parquet`, both next to the workbook or in
/// the folder of `-o`.
fn xlsx_jobs(path: &Path, args: &ConvertArgs, ui: Ui) -> anyhow::Result<Vec<Job>> {
    let mut book = Workbook::open(path)?;
    let opts = text::sheet_options(&args.text, &args.names);
    let mut found = Vec::new();
    for name in book.select(&args.table)? {
        match book.survey(&name, &opts, 0, None)? {
            Some(i) => found.push(i),
            None => ui.info(format!("{}: sheet {name:?} is empty, skipped", show(path))),
        }
    }
    if found.is_empty() {
        bail!("{}: no sheet with data", show(path));
    }
    let one = found.len() == 1;
    let place = |file: PathBuf| match &args.output {
        Some(o) if is_file_target(Some(o)) => o.clone(),
        Some(o) => o.join(file.file_name().unwrap_or_default()),
        None => file,
    };
    let book = Rc::new(RefCell::new(Book {
        path: path.to_path_buf(),
        book,
        opts,
    }));
    Ok(found
        .into_iter()
        .map(|info| {
            let out = if one {
                place(text::parquet_target(path))
            } else {
                let name = sheen_core::path::safe_file_name(&info.name);
                match &args.output {
                    Some(o) if is_file_target(Some(o)) => o.clone(),
                    _ => place(text::tables_target(path)).join(format!("{name}.parquet")),
                }
            };
            Job::Xlsx(Rc::clone(&book), Box::new(info), out)
        })
        .collect())
}

fn convert_xlsx(
    book: &RefCell<Book>,
    info: &SheetInfo,
    out: &Path,
    args: &ConvertArgs,
    parts: Partitions,
    global: &GlobalOpts,
    ui: Ui,
) -> anyhow::Result<Summary> {
    let Book { path, book, opts } = &mut *book.borrow_mut();
    if text::same_file(path, out) {
        bail!("{}: the output would overwrite the input", show(out));
    }
    check_target(out, args, parts, ui)?;
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| show(dir))?;
    }
    let mut about = match info.header_row {
        Some(r) => format!("header on row {r}"),
        None => format!("no header, data from row {}", info.first_row),
    };
    if !info.preamble.is_empty() {
        let n = info.preamble.len();
        let rows = if n == 1 { "row" } else { "rows" };
        about += &format!(" ({n} {rows} above the table)");
    }
    ui.info(format!(
        "{}: Excel, sheet {:?}{}, {about}",
        show(path),
        info.name,
        if info.hidden { " (hidden)" } else { "" }
    ));
    let copts = options(args, parts, global, false, String::new());
    let bar = ui.bar();
    let s = book.convert(info, opts, out, &copts, &mut |p| show_progress(&bar, p));
    drop(bar);
    let s = s?;
    report(&s, global.stats, ui)?;
    Ok(s)
}

/// The input if it is a MySQL dump, by `-f` or by how it starts.
fn mysql_input(
    path: &Path,
    kind: FileKind,
    args: &ConvertArgs,
) -> anyhow::Result<Option<TextInput>> {
    if kind != FileKind::Text || !matches!(args.format, None | Some(Format::Mysql)) {
        return Ok(None);
    }
    let (_, start) = compress::peek(path, 64 << 10)?;
    let start = String::from_utf8_lossy(&start);
    if args.format.is_none() && sniff::text_format(path, &start, false) != TextFormat::Mysql {
        return Ok(None);
    }
    let forced = text::encoding(args.text.from.as_deref())?;
    // Raw bytes of BLOB columns would mislead the detection, and most dumps say what they are.
    let encoding = match forced {
        None if start.contains("SET NAMES utf8") => TextEncoding::Utf8,
        _ => {
            let opts = ScanOptions {
                forced,
                ..Default::default()
            };
            encoding::scan(path, &opts)?.encoding
        }
    };
    Ok(Some(TextInput {
        path: path.to_path_buf(),
        encoding,
        skip_lines: 0,
    }))
}

/// Which dumps go where. No `-o`: `<dump>_parquet/<table>.parquet` next to each dump. `-o
/// FOLDER/`: every table of all dumps there. `-o FILE`: one table.
fn mysql_jobs(dumps: Vec<TextInput>, args: &ConvertArgs) -> Vec<Job> {
    if dumps.is_empty() {
        return Vec::new();
    }
    match &args.output {
        Some(o) if is_file_target(Some(o)) => {
            vec![Job::Mysql(dumps, MysqlTarget::File(o.clone()))]
        }
        Some(o) => vec![Job::Mysql(dumps, MysqlTarget::Folder(o.clone()))],
        None => dumps
            .into_iter()
            .map(|d| {
                let dir = text::tables_target(&d.path);
                Job::Mysql(vec![d], MysqlTarget::Folder(dir))
            })
            .collect(),
    }
}

/// Converts dumps in one run; returns the number of rejected rows.
fn convert_mysql(
    inputs: &[TextInput],
    target: &MysqlTarget,
    args: &ConvertArgs,
    parts: Partitions,
    global: &GlobalOpts,
    ui: Ui,
) -> anyhow::Result<u64> {
    for i in inputs {
        if let MysqlTarget::File(o) = target
            && text::same_file(&i.path, o)
        {
            bail!("{}: the output would overwrite the input", show(o));
        }
        ui.info(format!(
            "{}: MySQL dump, {}",
            show(&i.path),
            i.encoding.name()
        ));
    }
    let job = MysqlJob {
        inputs: inputs.to_vec(),
        target: target.clone(),
        tables: args.table.clone(),
        names: args.names.clone(),
        force: args.force,
    };
    let opts = options(args, parts, global, false, String::new());
    let bar = ui.bar();
    let all = convert::run_mysql(&job, &opts, &mut |p| show_progress(&bar, p));
    drop(bar);
    let all = all?;
    for (i, s) in all.iter().enumerate() {
        // The times are those of the whole run: once is enough.
        report(s, global.stats && i + 1 == all.len(), ui)?;
    }
    Ok(all.iter().map(|s| s.rejects).sum())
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
    if text::same_file(db, out) {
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
    let bar = ui.bar();
    let s = convert::run_sqlite(db, src, out, &opts, &mut |p| show_progress(&bar, p));
    drop(bar);
    let s = s?;
    report(&s, global.stats, ui)?;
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
                let t = match dir {
                    Some(d) => d.join(text::relative_target(f)),
                    None => text::parquet_target(f),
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
        if text::same_file(f, out) {
            bail!("{}: the output would overwrite the input", show(out));
        }
        prepared.push(prepare(f, args).map_err(|e| anyhow::anyhow!(ui::about(f, &e)))?);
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
    let bar = ui.bar();
    let s = convert::run(&inputs, &layout, out, &opts, &mut |p| {
        show_progress(&bar, p)
    });
    drop(bar);
    let s = s?;
    report(&s, global.stats, ui)?;
    Ok(s)
}

fn report(s: &Summary, stats: bool, ui: Ui) -> anyhow::Result<()> {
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
    if s.error_cells > 0 {
        notes.push(format!(
            "{} cell{} with an error such as #N/A became NULL",
            thousands(s.error_cells),
            if s.error_cells == 1 { "" } else { "s" }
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
    if stats {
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
        FileKind::Xlsx => bail!("an Excel workbook"),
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
        Some(Format::Xlsx) => bail!("-f xlsx: not an Excel workbook"),
        Some(Format::Sqlite) => bail!("-f sqlite: not a SQLite database"),
        Some(Format::Mysql) => TextFormat::Mysql,
    };
    let enc = st.label();
    let input = |skip_lines| TextInput {
        path: path.to_path_buf(),
        encoding: st.encoding,
        skip_lines,
    };
    match format {
        TextFormat::Mysql => bail!("looks like a MySQL dump further down; add -f mysql"),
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
