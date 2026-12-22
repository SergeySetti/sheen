//! `sheen grep`: lines that match, in text files of any encoding, compressed or inside
//! archives. Files and zip members are searched in parallel; a tar is read once.

use std::fs::File;
use std::io::{BufWriter, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::json;
use sheen_core::compress;
use sheen_core::container::{self, Kind};
use sheen_core::expand::{Archives, Filter};
use sheen_core::fmt::{bytes, thousands};
use sheen_core::sniff::FileKind;
use sheen_search::grep::{Counts, Grep};
use sheen_search::{Mode, Query};

use crate::cli::{GlobalOpts, GrepArgs};
use crate::ui::{Bar, Done, Ui, show};
use crate::{csv, inputs, text};

/// On a terminal, a longer line is cut to the part around the match.
const TERMINAL_LINE: usize = 1000;

#[derive(Clone, Copy, PartialEq)]
enum Format {
    /// `file:line:text`
    Grep,
    /// Only the matching lines.
    Lines,
    Csv,
    Jsonl,
}

/// Where results go. One lock for all workers; each hands over a block of lines at a time.
struct Sink {
    out: Box<dyn Write + Send>,
    left: u64,
    written: u64,
    error: Option<std::io::Error>,
}

struct Search<'a> {
    grep: Grep,
    format: Format,
    terminal: bool,
    filter: Option<Filter>,
    sink: Mutex<Sink>,
    stop: AtomicBool,
    /// Bytes read from disk, for the progress bar.
    read: Arc<AtomicU64>,
    ui: Ui,
    /// Files named by the user: what can't be searched there is an error, not a note.
    named: &'a [PathBuf],
}

#[derive(Default)]
struct Tally {
    counts: Counts,
    files: u64,
    with_matches: u64,
    skipped: u64,
    failed: usize,
}

pub(crate) fn run(args: &GrepArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let started = Instant::now();
    let ui = Ui::new(global);
    let (query, paths) = args
        .args
        .split_last()
        .expect("clap requires at least one argument");
    let mode = if args.regex {
        Mode::Regex
    } else {
        Mode::Substring
    };
    let query = Query::parse(query, mode, args.ignore_case)?;
    let grep = Grep::new(&query, text::encoding(args.from.as_deref())?)?;

    let inputs = inputs::collect(
        global,
        paths,
        args.glob.as_deref(),
        Archives::MembersOrStream,
        ui,
    )?;
    let out = args.output.as_deref();
    let format = match out.and_then(Path::extension) {
        Some(e) if e.eq_ignore_ascii_case("csv") => Format::Csv,
        Some(e) if e.eq_ignore_ascii_case("jsonl") => Format::Jsonl,
        _ if out.is_some() => Format::Lines,
        _ if ui.jsonl => Format::Jsonl,
        _ => Format::Grep,
    };
    if let Some(o) = out {
        if inputs
            .files
            .iter()
            .any(|f| text::same_file(&container::physical(f), o))
        {
            bail!("{}: the output is one of the inputs", show(o));
        }
        if o.exists() && !args.force {
            bail!("{} exists (use --force to overwrite)", show(o));
        }
    }
    let part = out.map(text::part_path);
    let mut writer: Box<dyn Write + Send> = match &part {
        Some(p) => Box::new(BufWriter::with_capacity(
            1 << 20,
            File::create(p).with_context(|| show(p))?,
        )),
        None => Box::new(std::io::stdout()),
    };
    if format == Format::Csv {
        writer.write_all(b"file,line,text\n")?;
    }
    let search = Search {
        grep,
        format,
        terminal: out.is_none() && !ui.jsonl && std::io::stdout().is_terminal(),
        filter: args.glob.as_deref().map(Filter::new).transpose()?,
        sink: Mutex::new(Sink {
            out: writer,
            left: args.limit.unwrap_or(u64::MAX),
            written: 0,
            error: None,
        }),
        stop: AtomicBool::new(args.limit == Some(0)),
        read: Arc::default(),
        ui,
        named: &inputs.named,
    };

    let threads = if args.ordered {
        1
    } else {
        global
            .threads
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
            .clamp(1, inputs.files.len().max(1))
    };
    let next = AtomicUsize::new(0);
    let tally = Mutex::new(Tally {
        failed: inputs.failed,
        ..Default::default()
    });
    // Matches on the terminal and a bar would get in each other's way.
    let bar = if search.terminal || (out.is_none() && std::io::stdout().is_terminal()) {
        Bar::none()
    } else {
        ui.bar()
    };
    let total = if bar.is_shown() {
        inputs.files.iter().map(|f| compress::stat(f).0).sum()
    } else {
        0
    };
    std::thread::scope(|s| {
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        for _ in 0..threads {
            let done_tx = done_tx.clone();
            let (search, inputs, next, tally) = (&search, &inputs, &next, &tally);
            s.spawn(move || {
                let _done = done_tx;
                let mut t = Tally::default();
                while !search.stop.load(Ordering::Relaxed)
                    && let Some(f) = inputs.files.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    search.file(f, &mut t);
                }
                let mut all = tally.lock().expect("no panic while held");
                all.counts.add(&t.counts);
                all.files += t.files;
                all.with_matches += t.with_matches;
                all.skipped += t.skipped;
                all.failed += t.failed;
            });
        }
        drop(done_tx);
        // Ends when the last worker drops its sender.
        while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            done_rx.recv_timeout(Duration::from_millis(200))
        {
            let read = search.read.load(Ordering::Relaxed);
            bar.update(Done::Bytes(read, total), || {
                let sink = search.sink.lock().expect("no panic while held");
                format!("{} matching lines", thousands(sink.written))
            });
        }
    });
    drop(bar);

    let t = tally.into_inner().expect("workers are done");
    let mut sink = search.sink.into_inner().expect("workers are done");
    if sink.error.is_none() {
        sink.error = sink.out.flush().err();
    }
    drop(sink.out);
    if let Some(e) = sink.error {
        if let Some(p) = &part {
            std::fs::remove_file(p).ok();
            return Err(e).with_context(|| show(p));
        }
        // `sheen grep ... | head` closes the pipe: not an error.
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(e.into());
        }
    } else if let (Some(p), Some(o)) = (&part, out) {
        std::fs::rename(p, o).with_context(|| show(o))?;
        ui.info(format!("written to {}", show(o)));
    }

    let plural = |n: u64| if n == 1 { "" } else { "s" };
    if t.skipped > 0 {
        ui.info(format!(
            "skipped {} file{} that {} not text (Parquet, SQLite or archives inside archives)",
            t.skipped,
            plural(t.skipped),
            if t.skipped == 1 { "is" } else { "are" }
        ));
    }
    let secs = started.elapsed().as_secs_f64();
    ui.info(format!(
        "{} matching line{} in {} of {} file{}; {} lines, {} in {secs:.2}s",
        thousands(sink.written),
        plural(sink.written),
        thousands(t.with_matches),
        thousands(t.files),
        plural(t.files),
        thousands(t.counts.lines),
        bytes(t.counts.bytes),
    ));
    if global.stats {
        let c = &t.counts;
        ui.info(format!(
            "time over {threads} thread{}: read and decompress {:.2}s, decode {:.2}s, search {:.2}s; \
             {}/s overall",
            plural(threads as u64),
            c.read,
            c.decode,
            c.search,
            bytes((c.bytes as f64 / secs.max(1e-9)) as u64)
        ));
    }
    Ok(if t.failed > 0 {
        ExitCode::FAILURE
    } else if sink.written == 0 {
        ExitCode::from(3)
    } else {
        ExitCode::SUCCESS
    })
}

impl Search<'_> {
    /// Searches one input: a file, a member, or a whole compressed tar.
    fn file(&self, path: &Path, t: &mut Tally) {
        let streamed = container::split(path).is_none()
            && (container::has_archive_name(path) || self.named.iter().any(|n| n == path))
            && matches!(container::detect(path), Ok(Some(Kind::CompressedTar)));
        if !streamed {
            match compress::open_counted(path, Some(self.read.clone())) {
                Ok(mut o) => self.text(path, &mut o.reader, t),
                Err(e) => self.fail(&e, t),
            }
            return;
        }
        let r = container::stream(path, Some(self.read.clone()), |name, _, data| {
            if self
                .filter
                .as_ref()
                .is_none_or(|f| f.takes_member(path, name))
            {
                let member = container::join(path, name);
                match compress::wrap(data) {
                    Ok((mut r, _)) => self.text(&member, &mut r, t),
                    Err(e) => self.fail(&sheen_core::Error::io(&member, e), t),
                }
            }
            !self.stop.load(Ordering::Relaxed)
        });
        if let Err(e) = r {
            self.fail(&e, t);
        }
    }

    fn fail(&self, e: &sheen_core::Error, t: &mut Tally) {
        self.ui.error(e);
        t.failed += 1;
    }

    /// Searches the text of one file.
    fn text(&self, path: &Path, r: &mut dyn Read, t: &mut Tally) {
        let mut head = [0u8; 512];
        let n = match compress::read_full(r, &mut head) {
            Ok(n) => n,
            Err(e) => return self.fail(&sheen_core::Error::io(path, e), t),
        };
        let kind = FileKind::detect(&head[..n]);
        let archive = container::is_archive(&head[..n]);
        if kind != FileKind::Text || archive {
            if self.named.iter().any(|p| p == path) {
                let hint = match kind {
                    FileKind::Parquet => "a Parquet file; use `sheen search`",
                    FileKind::Sqlite => "an SQLite database; `grep` searches text",
                    FileKind::Xlsx | FileKind::Text => text::ARCHIVE,
                };
                self.ui.error(format!("{}: {hint}", show(path)));
                t.failed += 1;
            } else {
                t.skipped += 1;
            }
            return;
        }
        let name = show(path);
        let mut buf = Vec::new();
        let mut pending = 0u64;
        let mut c = Counts::default();
        let result = self
            .grep
            .run(&mut (&head[..n]).chain(r), &mut c, &mut |line, text| {
                self.render(&mut buf, &name, line, text);
                pending += 1;
                // Hand over whole results: the limit counts lines.
                if self.exact_limit() || buf.len() >= 256 << 10 {
                    self.flush(&mut buf, &mut pending)
                } else {
                    !self.stop.load(Ordering::Relaxed)
                }
            });
        self.flush(&mut buf, &mut pending);
        t.files += 1;
        t.with_matches += u64::from(c.matches > 0);
        t.counts.add(&c);
        if let Err(e) = result {
            self.fail(&sheen_core::Error::io(path, e), t);
        }
    }

    /// With `-n` every line is handed over by itself, so that exactly that many are written.
    fn exact_limit(&self) -> bool {
        self.sink.lock().expect("no panic while held").left < u64::MAX
    }

    fn flush(&self, buf: &mut Vec<u8>, pending: &mut u64) -> bool {
        let mut s = self.sink.lock().expect("no panic while held");
        if *pending > 0 && s.left > 0 && s.error.is_none() {
            match s.out.write_all(buf) {
                Ok(()) => {
                    s.written += *pending;
                    if s.left < u64::MAX {
                        s.left -= *pending;
                    }
                }
                Err(e) => s.error = Some(e),
            }
        }
        buf.clear();
        *pending = 0;
        let go_on = s.left > 0 && s.error.is_none();
        if !go_on {
            self.stop.store(true, Ordering::Relaxed);
        }
        go_on
    }

    fn render(&self, buf: &mut Vec<u8>, file: &str, line: u64, text: &str) {
        match self.format {
            Format::Lines => buf.extend_from_slice(text.as_bytes()),
            Format::Csv => csv::row(buf, &[file, &line.to_string(), text]),
            Format::Jsonl => {
                let v = json!({ "file": file, "line": line, "text": text });
                buf.extend_from_slice(v.to_string().as_bytes());
            }
            Format::Grep if self.terminal => {
                let at = self.grep.first_match(text).unwrap_or(0);
                buf.extend_from_slice(
                    format!("{file}:{line}:{}", for_terminal(text, at)).as_bytes(),
                );
            }
            Format::Grep => buf.extend_from_slice(format!("{file}:{line}:{text}").as_bytes()),
        }
        if self.format != Format::Csv {
            buf.push(b'\n');
        }
    }
}

/// The start of the character that byte `at` belongs to.
fn char_start(text: &str, at: usize) -> usize {
    let at = at.min(text.len());
    (0..=at)
        .rev()
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0)
}

/// A line as shown on a terminal: control characters, which could be commands to it, become
/// `·`, and a very long line is cut to the part around byte `at`.
fn for_terminal(text: &str, at: usize) -> String {
    let (mut from, mut to) = (0, text.len());
    if text.len() > TERMINAL_LINE {
        from = char_start(text, at.saturating_sub(TERMINAL_LINE / 2));
        to = char_start(text, from + TERMINAL_LINE);
    }
    let mut s = String::new();
    if from > 0 {
        s.push('…');
    }
    s.extend(
        text[from..to]
            .chars()
            .map(|c| if c.is_control() && c != '\t' { '·' } else { c }),
    );
    if to < text.len() {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_lines() {
        assert_eq!(for_terminal("a\tb\x1b[2J", 0), "a\tb·[2J");
        let long = format!("{}x{}", "ж".repeat(3000), "y".repeat(3000));
        let s = for_terminal(&long, 6000);
        assert!(s.starts_with('…') && s.ends_with('…') && s.contains('x'));
        assert!(s.len() < TERMINAL_LINE + 10);
    }
}
