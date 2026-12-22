//! `sheen search`: find rows across Parquet files, in parallel over row groups.

use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::bail;
use sheen_core::expand::Archives;
use sheen_core::fmt::thousands;
use sheen_core::sniff::FileKind;
use sheen_search::output::{self, Format, HitWriter, Layout};
use sheen_search::{Hits, Mode, Plan, Query, SearchOptions};

use crate::cli::{GlobalOpts, SearchArgs};
use crate::inputs;
use crate::render;
use crate::text;
use crate::ui::{Bar, Done, Ui, show};

/// Exit code when nothing matched, as `grep` does it (docs/PLAN.md §3).
const NO_MATCH: u8 = 3;

/// Rows per table printed on the terminal.
const TABLE_ROWS: usize = 500;

pub(crate) fn run(args: &SearchArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let (query_text, paths) = args
        .args
        .split_last()
        .expect("clap requires at least one argument");
    let mode = if args.regex {
        Mode::Regex
    } else if args.exact {
        Mode::Exact
    } else if args.prefix {
        Mode::Prefix
    } else {
        Mode::Substring
    };
    let query = Query::parse(query_text, mode, args.ignore_case)?;
    let format = match &args.output {
        Some(p) => Some(Format::from_path(p).ok_or_else(|| {
            anyhow::anyhow!(
                "{}: the output must end in .csv, .jsonl or .parquet",
                p.display()
            )
        })?),
        None if ui.jsonl => Some(Format::Jsonl),
        None => None,
    };

    let inputs = inputs::collect(global, paths, args.glob.as_deref(), Archives::Keep, ui)?;
    let mut failed = inputs.failed;
    let files = parquet_only(&inputs.files, paths, ui, &mut failed)?;
    if let Some(out) = &args.output
        && let Ok(o) = dunce::canonicalize(out)
        && files
            .iter()
            .any(|f| dunce::canonicalize(f).is_ok_and(|c| c == o))
    {
        bail!("{}: the output is one of the inputs", show(out));
    }

    let threads = global
        .threads
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
        .max(1);
    let opts = SearchOptions {
        query: query.clone(),
        columns: args.columns.clone(),
        limit: args.limit,
        ordered: args.ordered,
        threads,
    };
    let plan = sheen_search::plan(&files, &opts)?;
    for e in &plan.errors {
        ui.error(e);
    }
    failed += plan.errors.len();
    if plan.files.is_empty() {
        match plan.skipped.first() {
            Some(e) if plan.skipped.len() == 1 => bail!("{e}"),
            Some(e) => bail!(
                "none of the {} files can be searched; {e}",
                plan.skipped.len()
            ),
            None => bail!("no Parquet file to search"),
        }
    }
    if let Some(e) = plan.skipped.first() {
        let n = plan.skipped.len();
        ui.info(if n == 1 {
            format!("skipped {e}")
        } else {
            format!("skipped {n} files without the columns to search, e.g. {e}")
        });
    }
    ui.info(about(&plan, &query));

    let labels: Vec<String> = plan.files.iter().map(|f| show(&f.path)).collect();
    let started = Instant::now();
    let mut last = Instant::now();
    // Matches on the terminal and a bar would get in each other's way.
    let bar = if args.output.is_some() || !std::io::stdout().is_terminal() {
        ui.bar()
    } else {
        Bar::none()
    };
    let mut progress = |p: &sheen_search::Progress| {
        if last.elapsed() >= Duration::from_millis(200) {
            last = Instant::now();
            let done = Done::Count(p.row_groups_done as u64, p.row_groups as u64);
            bar.update(done, || {
                format!(
                    "row groups  {} rows  {} matches",
                    thousands(p.rows_searched),
                    thousands(p.matches)
                )
            });
        }
    };

    let result = match format {
        Some(f) => {
            let out = args.output.as_deref();
            let w = output::writer(&plan, f, out, Box::new(std::io::stdout()))?;
            let r = write_all(&plan, w, &labels, &mut progress);
            if r.is_err()
                && let Some(o) = out
            {
                let _ = std::fs::remove_file(output::part_path(o));
            }
            r
        }
        None => table(&plan, &labels, &mut progress),
    };
    drop(bar);
    let stats = match result {
        Ok(s) => s,
        Err(e) if broken_pipe(&e) => return Ok(ExitCode::SUCCESS),
        Err(e) => return Err(e),
    };
    for e in &stats.errors {
        ui.error(e);
    }
    failed += stats.errors.len();
    ui.info(summary(
        &stats,
        started.elapsed(),
        args.output.as_deref(),
        mode,
        args.ignore_case,
    ));

    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else if stats.matches == 0 {
        ExitCode::from(NO_MATCH)
    } else {
        ExitCode::SUCCESS
    })
}

/// Keeps Parquet files. Other files found in folders are skipped quietly; a file named on the
/// command line that is not Parquet is an error.
fn parquet_only(
    files: &[PathBuf],
    args: &[String],
    ui: Ui,
    failed: &mut usize,
) -> anyhow::Result<Vec<PathBuf>> {
    let named: HashSet<PathBuf> = args
        .iter()
        .map(Path::new)
        .filter(|p| p.is_file())
        .filter_map(|p| dunce::canonicalize(p).ok())
        .collect();
    let mut out = Vec::with_capacity(files.len());
    let mut skipped = 0usize;
    for f in files {
        let kind = text::probe(f);
        let direct = dunce::canonicalize(f).is_ok_and(|c| named.contains(&c));
        match kind {
            Ok((FileKind::Parquet, c)) if !c.is_compressed() => out.push(f.clone()),
            Ok((FileKind::Parquet, c)) => {
                if let Err(e) = text::require_plain(f, FileKind::Parquet, c) {
                    ui.error(e);
                    *failed += 1;
                }
            }
            Ok(_) if direct => {
                ui.error(format!(
                    "{}: not a Parquet file; `sheen grep` searches text and archives",
                    show(f)
                ));
                *failed += 1;
            }
            Ok(_) => skipped += 1,
            Err(e) => {
                ui.error(format!("{e:#}"));
                *failed += 1;
            }
        }
    }
    if skipped > 0 {
        ui.info(format!(
            "skipped {skipped} file{} that {} not Parquet",
            if skipped == 1 { "" } else { "s" },
            if skipped == 1 { "is" } else { "are" }
        ));
    }
    Ok(out)
}

fn about(plan: &Plan, q: &Query) -> String {
    let rows: u64 = plan.files.iter().map(|f| f.rows).sum();
    let groups: usize = plan.files.iter().map(|f| f.row_groups).sum();
    let terms = if q.mode == Mode::Regex {
        format!("/{}/", q.terms[0])
    } else {
        q.terms
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(" or ")
    };
    let first = &plan.files[0].searched;
    let cols = if plan.files.iter().all(|f| &f.searched == first) {
        let mut v = first.clone();
        if v.len() > 8 {
            let n = v.len() - 8;
            v.truncate(8);
            v.push(format!("... ({n} more)"));
        }
        v.join(", ")
    } else {
        "the text columns of each file".into()
    };
    let n = plan.files.len();
    format!(
        "searching {} file{} ({} rows, {} row groups) for {terms} in {cols}",
        thousands(n as u64),
        if n == 1 { "" } else { "s" },
        thousands(rows),
        thousands(groups as u64),
    )
}

fn summary(
    s: &sheen_search::Stats,
    took: Duration,
    out: Option<&Path>,
    mode: Mode,
    ignore_case: bool,
) -> String {
    let mut msg = format!(
        "{} match{} in {} of {} file{}; searched {} rows in {:.2} s",
        thousands(s.matches),
        if s.matches == 1 { "" } else { "es" },
        thousands(s.files_matched as u64),
        thousands(s.files as u64),
        if s.files == 1 { "" } else { "s" },
        thousands(s.rows_searched),
        took.as_secs_f64()
    );
    if matches!(mode, Mode::Exact | Mode::Prefix) {
        if ignore_case {
            msg.push_str("; -i can't skip row groups by statistics");
        } else {
            let skipped = s.skipped_by_statistics + s.skipped_by_bloom;
            msg.push_str(&format!(
                "; {} of {} row groups skipped ({} by statistics, {} by bloom filters)",
                thousands(skipped as u64),
                thousands(s.row_groups as u64),
                thousands(s.skipped_by_statistics as u64),
                thousands(s.skipped_by_bloom as u64)
            ));
        }
    }
    if s.limit_reached {
        msg.push_str("; stopped at the limit (-n)");
    }
    if let Some(o) = out {
        msg.push_str(&format!("; wrote {}", show(o)));
    }
    msg
}

type ProgressFn<'a> = dyn FnMut(&sheen_search::Progress) + 'a;

fn write_all(
    plan: &Plan,
    mut w: Box<dyn HitWriter>,
    labels: &[String],
    progress: &mut ProgressFn<'_>,
) -> anyhow::Result<sheen_search::Stats> {
    let stats = plan.run(&mut |_, h: &Hits| w.write(&labels[h.file], h), progress)?;
    w.finish()?;
    Ok(stats)
}

/// Matches as tables on stdout, a few hundred rows at a time.
fn table(
    plan: &Plan,
    labels: &[String],
    progress: &mut ProgressFn<'_>,
) -> anyhow::Result<sheen_search::Stats> {
    let layout = Layout::new(plan, false)?;
    let names = layout.names();
    let stdout = std::io::stdout();
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let print = |rows: &mut Vec<Vec<Option<String>>>| -> anyhow::Result<()> {
        let mut out = stdout.lock();
        render::print_batches(&mut out, &[render::text_batch(&names, rows)?], false)?;
        out.flush()?;
        rows.clear();
        Ok(())
    };
    let mut failure: Option<anyhow::Error> = None;
    let stats = plan.run(
        &mut |_, h: &Hits| {
            rows.extend(layout.text_rows(&labels[h.file], h)?);
            if rows.len() >= TABLE_ROWS
                && let Err(e) = print(&mut rows)
            {
                let msg = e.to_string();
                failure = Some(e);
                return Err(sheen_search::Error::Output(msg));
            }
            Ok(())
        },
        progress,
    );
    if let Some(e) = failure {
        return Err(e);
    }
    let stats = stats?;
    if !rows.is_empty() {
        print(&mut rows)?;
    }
    Ok(stats)
}

fn broken_pipe(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
            || c.downcast_ref::<sheen_search::Error>()
                .is_some_and(|s| match s {
                    sheen_search::Error::Io(io) => io.kind() == std::io::ErrorKind::BrokenPipe,
                    _ => false,
                })
    })
}
