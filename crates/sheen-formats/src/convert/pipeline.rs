//! Runs a conversion: reader thread, parse workers, and the writer on the caller's thread.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arrow::array::RecordBatch;
use arrow::datatypes::SchemaRef;
use crossbeam_channel::{Receiver, RecvTimeoutError, bounded, unbounded};
use sheen_core::{Error, Result, compress};

use super::block::{self, Block, Cut, ReadStats};
use super::columns::{self, Cell, ColType, Rows, Seen};
use super::csv::{Counts, Delimited, Pgcopy};
use super::jsonl;
use super::output::{Output, Reject};
use super::resume;
use super::{ConvertOptions, Layout, Progress, Summary, TextInput, Timings};

/// The parser a worker runs on each block.
enum Parser {
    Delimited(Delimited, Vec<ColType>),
    Pgcopy(Pgcopy, Vec<ColType>),
    Jsonl(jsonl::Parser),
}

/// What a worker made of one block.
struct BlockOut {
    seq: u64,
    file: usize,
    first: u64,
    end: u64,
    lines: Option<Vec<u64>>,
    batch: RecordBatch,
    /// Resume key of each row (its line, or record for JSON).
    keys: Vec<u64>,
    /// Key, reason and raw text of each rejected record.
    rejects: Vec<(u64, String, String)>,
    counts: Counts,
    extra_values: u64,
    secs: f64,
}

/// Converts `inputs` (all shaped as `layout`) into one Parquet file at `output`, or into
/// parts `NAME_<n>.parquet` (`opts.partitions`). `progress` is called from this thread
/// about four times a second.
pub fn run(
    inputs: &[TextInput],
    layout: &Layout,
    output: &Path,
    opts: &ConvertOptions,
    progress: &mut dyn FnMut(Progress),
) -> Result<Summary> {
    let started = Instant::now();
    let workers = opts.workers.max(1);
    let in_flight = 2 * workers + 2;
    let many = inputs.len() > 1;
    let names: Vec<String> = inputs.iter().map(|i| file_name(&i.path)).collect();
    let start = resume::start(output, opts, &fingerprint(inputs, layout, opts))?;
    let (base, inputs, fixed) = match &start.checkpoint {
        Some(c) => {
            let mut rest: Vec<TextInput> = inputs.get(c.file..).unwrap_or_default().to_vec();
            if let Some(first) = rest.first_mut() {
                first.skip_lines = c.at.saturating_sub(1).max(first.skip_lines);
            }
            (c.file, rest, Some(resume::columns(c, output)?))
        }
        None => (0, inputs.to_vec(), None),
    };
    let inputs = &inputs[..];
    let bytes_total: u64 = inputs.iter().map(|i| compress::stat(&i.path).0).sum();
    let counter = Arc::new(AtomicU64::new(0));

    let cut = match layout {
        Layout::Delimited {
            delimiter: Some(d),
            quote: Some(q),
            names,
            ..
        } => Cut::Quoted {
            delimiter: *d,
            quote: *q,
            columns: names.len(),
        },
        Layout::Json { .. } => Cut::Json,
        _ => Cut::Lines,
    };

    // Each block in flight holds a token, so memory stays bounded however the workers run.
    let (token_tx, token_rx) = bounded::<()>(in_flight);
    for _ in 0..in_flight {
        token_tx.send(()).expect("room for every token");
    }
    let (block_tx, block_rx) = bounded::<Block>(in_flight);

    std::thread::scope(|scope| -> Result<Summary> {
        let reader = {
            let counter = counter.clone();
            let block_size = opts.block_size;
            scope.spawn(move || -> Result<ReadStats> {
                let r = block::read_all(inputs, cut, block_size, &counter, |b| {
                    token_rx.recv().is_ok() && block_tx.send(b).is_ok()
                });
                drop(block_tx);
                r
            })
        };

        // Fix the column types from the first records (or take them from the sidecar).
        let mut buffered: Vec<Block> = Vec::new();
        let cols = match fixed {
            Some(cols) => cols,
            None => {
                let mut sample = Sample::new(layout, opts);
                while sample.records < opts.infer_rows && buffered.len() < in_flight {
                    match block_rx.recv() {
                        Ok(b) => {
                            sample.add(&b.text, opts.infer_rows);
                            buffered.push(b);
                        }
                        Err(_) => break,
                    }
                }
                sample.columns(opts.all_text)
            }
        };
        let schema = columns::schema(&cols);
        let parser = Arc::new(make_parser(layout, &cols, opts));

        let mut meta = vec![("sheen.source".to_string(), layout.name().to_string())];
        if !opts.preamble.is_empty() {
            meta.push(("sheen.preamble".into(), opts.preamble.clone()));
        }
        let resumed_rows = start.checkpoint.as_ref().map(|c| c.rows);
        let mut out = Output::new(
            output,
            schema.clone(),
            opts.codec,
            opts.row_group_rows,
            meta,
            Some(opts.partitions),
            start.tracking(&cols, opts),
            start.checkpoint.as_ref(),
            start.lock,
        )?;

        let (pre_tx, pre_rx) = unbounded::<Block>();
        for b in buffered {
            pre_tx.send(b).expect("receiver alive");
        }
        drop(pre_tx);
        let (res_tx, res_rx) = unbounded::<BlockOut>();
        for _ in 0..workers {
            let (pre_rx, block_rx, res_tx) = (pre_rx.clone(), block_rx.clone(), res_tx.clone());
            let (parser, schema) = (parser.clone(), schema.clone());
            scope.spawn(move || {
                while let Some(b) = next_block(&pre_rx, &block_rx) {
                    let out = parse_block(&parser, &schema, b);
                    if res_tx.send(out).is_err() {
                        return;
                    }
                }
            });
        }
        drop((res_tx, block_rx, pre_rx));

        // Write blocks in order.
        let mut pending: BTreeMap<u64, BlockOut> = BTreeMap::new();
        let mut next = 0u64;
        let (mut parse_secs, mut write_secs) = (0.0, 0.0);
        let mut last_tick = Instant::now();
        let mut write = || -> Result<()> {
            loop {
                match res_rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(o) => {
                        pending.insert(o.seq, o);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                while let Some(o) = pending.remove(&next) {
                    let t = Instant::now();
                    let file = base + o.file;
                    let rejects: Vec<Reject> = o
                        .rejects
                        .into_iter()
                        .map(|(key, reason, raw)| {
                            let line = match &o.lines {
                                Some(l) => l[(key - o.first) as usize],
                                None => key,
                            };
                            let at = if many {
                                format!("{}:{line}", names[file])
                            } else {
                                line.to_string()
                            };
                            Reject {
                                key,
                                at,
                                reason,
                                raw,
                            }
                        })
                        .collect();
                    out.push(file, &o.batch, &o.keys, o.end, &rejects)?;
                    out.totals.repeated_headers += o.counts.repeated_headers;
                    out.totals.comments += o.counts.comments;
                    out.totals.extra_values += o.extra_values;
                    write_secs += t.elapsed().as_secs_f64();
                    parse_secs += o.secs;
                    next += 1;
                    // The block is done: let the reader read another.
                    let _ = token_tx.send(());
                }
                if last_tick.elapsed() >= Duration::from_millis(250) {
                    last_tick = Instant::now();
                    progress(Progress {
                        bytes_read: counter.load(Ordering::Relaxed),
                        bytes_total,
                        rows: out.rows,
                        rows_total: None,
                        rejects: out.rejects.count,
                    });
                }
            }
            Ok(())
        };
        let written = write();
        // On an error, stop the reader: it waits for tokens that no longer come.
        drop(token_tx);
        drop(res_rx);
        let read = reader.join().expect("reader thread panicked");
        written?;
        let read = read?;
        if !pending.is_empty() {
            return Err(Error::Invalid {
                path: output.to_path_buf(),
                reason: "a parse worker stopped early".into(),
            });
        }
        let (rows, rejects, totals) = (out.rows, out.rejects.count, out.totals);
        let (files, rejects_file) = out.finish()?;
        let bytes_read = counter.load(Ordering::Relaxed);
        progress(Progress {
            bytes_read,
            bytes_total,
            rows,
            rows_total: None,
            rejects,
        });
        Ok(Summary {
            output: output.to_path_buf(),
            files,
            resumed_rows,
            rejects_file,
            rows,
            columns: cols.len(),
            schema: schema
                .fields()
                .iter()
                .map(|f| (f.name().clone(), f.data_type().to_string()))
                .collect(),
            rejects,
            repeated_headers: totals.repeated_headers,
            comments: totals.comments,
            extra_values: totals.extra_values,
            error_cells: 0,
            replacements: read.replacements,
            forced_cuts: read.forced_cuts,
            bytes_read,
            timings: Timings {
                read: read.secs,
                parse: parse_secs,
                write: write_secs,
                total: started.elapsed().as_secs_f64(),
            },
        })
    })
}

/// What decides the output: the inputs as they are on disk, and the options that change it.
fn fingerprint(inputs: &[TextInput], layout: &Layout, opts: &ConvertOptions) -> String {
    let files: Vec<String> = inputs
        .iter()
        .map(|i| {
            let (size, modified) = compress::stat(&i.path);
            let modified = modified
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            format!(
                "{}|{size}|{modified}|{}|{:?}",
                i.path.display(),
                i.skip_lines,
                i.encoding
            )
        })
        .collect();
    format!(
        "{files:?}|{layout:?}|{}|{}|{}|{:?}|{:?}|{:?}|{:?}",
        opts.row_group_rows,
        opts.infer_rows,
        opts.all_text,
        opts.nulls,
        opts.codec,
        opts.partitions,
        opts.preamble
    )
}

fn next_block(pre: &Receiver<Block>, rest: &Receiver<Block>) -> Option<Block> {
    pre.try_recv().ok().or_else(|| rest.recv().ok())
}

fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(
        || p.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Collects what the first records look like.
struct Sample<'l> {
    layout: &'l Layout,
    nulls: Vec<String>,
    header: Option<Vec<String>>,
    comment: Option<String>,
    seen: Vec<Seen>,
    json: jsonl::Sample,
    records: usize,
}

impl<'l> Sample<'l> {
    fn new(layout: &'l Layout, opts: &ConvertOptions) -> Self {
        let (n, header, comment) = match layout {
            Layout::Delimited {
                names,
                header,
                comment,
                ..
            } => (names.len(), header.clone(), comment.clone()),
            Layout::Pgcopy { names } => (names.len(), None, None),
            Layout::Jsonl { .. } | Layout::Json { .. } => (0, None, None),
        };
        Self {
            layout,
            nulls: opts.nulls.clone(),
            header,
            comment,
            seen: vec![Seen::default(); n],
            json: jsonl::Sample::default(),
            records: 0,
        }
    }

    /// Notes the records of `text`, until `limit` records in all.
    fn add(&mut self, text: &str, limit: usize) {
        let seen = &mut self.seen;
        let mut records = 0;
        let room = limit.saturating_sub(self.records);
        let mut note = |_: u64, _: &str, fields: &[Option<std::borrow::Cow<'_, str>>]| {
            if fields.len() == seen.len() && records < room {
                records += 1;
                for (s, f) in seen.iter_mut().zip(fields) {
                    if let Some(v) = f {
                        s.text_value(v);
                    }
                }
            }
        };
        match self.layout {
            Layout::Delimited {
                delimiter,
                quote,
                names,
                ..
            } => {
                let d = Delimited {
                    delimiter: *delimiter,
                    quote: *quote,
                    columns: names.len(),
                    header: self.header.clone(),
                    comment: self.comment.clone(),
                    nulls: self.nulls.clone(),
                };
                d.records(text, &mut Counts::default(), &mut note);
            }
            Layout::Pgcopy { .. } => {
                Pgcopy {
                    nulls: self.nulls.clone(),
                }
                .records(text, &mut note);
            }
            Layout::Jsonl {
                source_key,
                flatten,
            }
            | Layout::Json {
                source_key,
                flatten,
            } => {
                let shape = jsonl::Shape {
                    source_key: source_key.clone(),
                    flatten: *flatten,
                };
                records = self.json.add(text, &shape, room);
            }
        }
        self.records += records;
    }

    fn columns(&self, all_text: bool) -> Vec<(String, ColType)> {
        let names = match self.layout {
            Layout::Delimited { names, .. } | Layout::Pgcopy { names } => names,
            Layout::Jsonl { .. } | Layout::Json { .. } => return self.json.columns(all_text),
        };
        names
            .iter()
            .zip(&self.seen)
            .map(|(n, s)| {
                (
                    n.clone(),
                    if all_text {
                        ColType::Utf8
                    } else {
                        s.col_type()
                    },
                )
            })
            .collect()
    }
}

fn make_parser(layout: &Layout, cols: &[(String, ColType)], opts: &ConvertOptions) -> Parser {
    let types: Vec<ColType> = cols.iter().map(|c| c.1).collect();
    match layout {
        Layout::Delimited {
            delimiter,
            quote,
            header,
            comment,
            names,
        } => Parser::Delimited(
            Delimited {
                delimiter: *delimiter,
                quote: *quote,
                columns: names.len(),
                header: header.clone(),
                comment: comment.clone(),
                nulls: opts.nulls.clone(),
            },
            types,
        ),
        Layout::Pgcopy { .. } => Parser::Pgcopy(
            Pgcopy {
                nulls: opts.nulls.clone(),
            },
            types,
        ),
        Layout::Jsonl {
            source_key,
            flatten,
        }
        | Layout::Json {
            source_key,
            flatten,
        } => Parser::Jsonl(jsonl::Parser::new(
            cols,
            jsonl::Shape {
                source_key: source_key.clone(),
                flatten: *flatten,
            },
            opts.nulls.clone(),
        )),
    }
}

fn parse_block(parser: &Parser, schema: &SchemaRef, b: Block) -> BlockOut {
    let t = Instant::now();
    let mut rows = Rows::new(schema.clone(), b.text.len() / 64 + 16);
    let mut rejects = Vec::new();
    let mut counts = Counts::default();
    let mut extra_values = 0;
    let mut keys = Vec::new();
    let first = b.first_line;
    let names = schema.fields();
    match parser {
        Parser::Delimited(d, types) => d.records(&b.text, &mut counts, &mut |o, r, f| {
            if text_row(&mut rows, &mut rejects, names, types, first + o, r, f) {
                keys.push(first + o);
            }
        }),
        Parser::Pgcopy(p, types) => p.records(&b.text, &mut |o, r, f| {
            if text_row(&mut rows, &mut rejects, names, types, first + o, r, f) {
                keys.push(first + o);
            }
        }),
        Parser::Jsonl(p) => {
            extra_values = p.parse(
                &b.text,
                &mut |off, cells| {
                    rows.push(cells);
                    keys.push(first + off);
                },
                &mut |off, why, raw| rejects.push((first + off, why, raw.to_string())),
            );
        }
    }
    BlockOut {
        seq: b.seq,
        file: b.file,
        first,
        end: b.end,
        lines: b.lines,
        keys,
        batch: rows.finish(),
        rejects,
        counts,
        extra_values,
        secs: t.elapsed().as_secs_f64(),
    }
}

/// Appends one record of delimited text (true), or rejects it.
#[allow(clippy::too_many_arguments)]
fn text_row(
    rows: &mut Rows,
    rejects: &mut Vec<(u64, String, String)>,
    names: &arrow::datatypes::Fields,
    types: &[ColType],
    line: u64,
    raw: &str,
    fields: &[Option<std::borrow::Cow<'_, str>>],
) -> bool {
    if fields.len() != types.len() {
        rejects.push((
            line,
            format!("{} fields, expected {}", fields.len(), types.len()),
            raw.to_string(),
        ));
        return false;
    }
    let mut cells: Vec<Cell<'_>> = Vec::with_capacity(types.len());
    for (i, (f, t)) in fields.iter().zip(types).enumerate() {
        let c = match f {
            None => Cell::Null,
            Some(v) => match columns::text_cell(*t, v.clone()) {
                Some(c) => c,
                None => {
                    rejects.push((
                        line,
                        format!(
                            "column {}: {:?} is not {} (types come from the first rows; \
                             --all-text keeps every value)",
                            names[i].name(),
                            short(v),
                            names[i].data_type()
                        ),
                        raw.to_string(),
                    ));
                    return false;
                }
            },
        };
        cells.push(c);
    }
    rows.push(&cells);
    true
}

fn short(v: &str) -> String {
    if v.chars().count() <= 40 {
        v.to_string()
    } else {
        v.chars().take(40).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use sheen_core::encoding::TextEncoding;

    use super::*;

    fn read(p: &Path) -> Vec<RecordBatch> {
        ParquetRecordBatchReaderBuilder::try_new(File::open(p).unwrap())
            .unwrap()
            .build()
            .unwrap()
            .map(|b| b.unwrap())
            .collect()
    }

    /// Tiny blocks over many workers give the same file as one big block on one worker.
    #[test]
    fn block_size_and_workers_do_not_change_the_output() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("in.csv");
        let mut text = String::from("banner line\n\nid,note,score\n");
        for i in 0..3000 {
            match i % 4 {
                0 => text += &format!("{i},\"multi\nline, {i}\",{}.5\n", i % 9),
                1 => text += &format!("{i},plain,{}\r\n", i % 7),
                2 => text += &format!("{i},\"say \"\"{i}\"\"\",\n"),
                _ => text += &format!("{i},too,many,fields\n"),
            }
        }
        std::fs::write(&src, &text).unwrap();
        let input = TextInput {
            path: src,
            encoding: TextEncoding::Utf8,
            skip_lines: 3,
        };
        let layout = Layout::Delimited {
            delimiter: Some(b','),
            quote: Some(b'"'),
            names: vec!["id".into(), "note".into(), "score".into()],
            header: Some(vec!["id".into(), "note".into(), "score".into()]),
            comment: None,
        };
        let run_with = |name: &str, workers, block_size| {
            let out = d.path().join(name);
            let opts = ConvertOptions {
                workers,
                block_size,
                row_group_rows: 500,
                ..Default::default()
            };
            let s = run(
                std::slice::from_ref(&input),
                &layout,
                &out,
                &opts,
                &mut |_| {},
            )
            .unwrap();
            (
                s,
                read(&out),
                std::fs::read_to_string(super::super::sink::rejects_path(&out)).unwrap(),
            )
        };
        let (a, ba, ra) = run_with("a.parquet", 1, 8 << 20);
        let (b, bb, rb) = run_with("b.parquet", 4, 97);
        assert_eq!(a.rows, 2250);
        assert_eq!((a.rows, a.rejects), (b.rows, b.rejects));
        assert_eq!(a.rejects, 750);
        assert_eq!(ra, rb);
        assert_eq!(a.schema, b.schema);
        assert_eq!(a.schema[2].1, "Float64");
        let concat = |b: &[RecordBatch]| arrow::compute::concat_batches(&b[0].schema(), b).unwrap();
        assert_eq!(concat(&ba), concat(&bb));
        // The rejects name the line each bad record starts on.
        let first = ra.lines().next().unwrap();
        let want = text
            .split('\n')
            .position(|l| l.starts_with("3,too"))
            .unwrap()
            + 1;
        assert!(
            first.starts_with(&format!("{want}\t4 fields, expected 3")),
            "{first}"
        );
    }
}
