//! Planning (footers, columns, units of work) and the parallel run.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use arrow::array::{Array, AsArray, BooleanArray, RecordBatch};
use arrow::datatypes::{DataType, SchemaRef};
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder, RowSelection,
};
use parquet::basic::ColumnOrder;

use crate::columns::{self, Target};
use crate::matcher::Matcher;
use crate::prune::{self, Skip};
use crate::{Error, Mode, Result, SearchOptions};

/// Rows decoded at a time while searching a row group.
const BATCH: usize = 64 * 1024;

/// A file ready to search.
#[derive(Debug)]
pub struct PlannedFile {
    pub path: PathBuf,
    /// The file's columns.
    pub schema: SchemaRef,
    pub rows: u64,
    pub row_groups: usize,
    /// The searched columns, as `-c` would name them.
    pub searched: Vec<String>,
    meta: ArrowReaderMetadata,
    targets: Vec<Target>,
    mask: ProjectionMask,
    /// The searched columns are every column: matches need no second read.
    every: bool,
    /// Per searched column, its Parquet leaf and order, when statistics can be used.
    prune: Vec<Option<(usize, ColumnOrder)>>,
    first_row: Vec<u64>,
}

/// Matching rows of one row group, with every column of the file.
#[derive(Debug)]
pub struct Hits {
    /// Index into [`Plan::files`].
    pub file: usize,
    pub row_group: usize,
    /// Row number in the file (0-based) of each row of `batch`.
    pub rows: Vec<u64>,
    pub batch: RecordBatch,
}

/// How far a run is.
#[derive(Debug, Clone, Copy, Default)]
pub struct Progress {
    pub row_groups_done: usize,
    pub row_groups: usize,
    pub rows_searched: u64,
    pub matches: u64,
}

/// What a run did.
#[derive(Debug, Default)]
pub struct Stats {
    pub files: usize,
    /// Files with at least one match.
    pub files_matched: usize,
    pub row_groups: usize,
    pub skipped_by_statistics: usize,
    pub skipped_by_bloom: usize,
    pub rows_searched: u64,
    pub matches: u64,
    /// `limit` was reached, so not everything was searched.
    pub limit_reached: bool,
    /// Row groups that could not be read.
    pub errors: Vec<Error>,
}

/// Files to search, and the files that can't be searched.
#[derive(Debug)]
pub struct Plan {
    pub files: Vec<PlannedFile>,
    /// One error per file that can't be read or searched as asked.
    pub errors: Vec<Error>,
    /// Files without any of the columns to search, with the reason: skipped, not errors.
    pub skipped: Vec<Error>,
    matcher: Arc<Matcher>,
    opts: SearchOptions,
}

/// Reads the footers of `paths` (in parallel) and works out what to read in each file.
/// Fails only for a query that can't be used; a bad file goes to [`Plan::errors`].
pub fn plan(paths: &[PathBuf], opts: &SearchOptions) -> Result<Plan> {
    let matcher = Arc::new(Matcher::new(&opts.query)?);
    let results = parallel(paths.len(), opts.threads, |i| plan_file(&paths[i], opts));
    let mut files = Vec::new();
    let mut errors = Vec::new();
    let mut skipped = Vec::new();
    for r in results {
        match r {
            Ok(f) => files.push(f),
            Err(Planned::Skip(e)) => skipped.push(e),
            Err(Planned::Fail(e)) => errors.push(e),
        }
    }
    Ok(Plan {
        files,
        errors,
        skipped,
        matcher,
        opts: opts.clone(),
    })
}

/// A file that is not searched.
enum Planned {
    Skip(Error),
    Fail(Error),
}

fn plan_file(path: &Path, opts: &SearchOptions) -> Result<PlannedFile, Planned> {
    let file = File::open(path).map_err(|e| Planned::Fail(Error::file(path, e)))?;
    let meta = ArrowReaderMetadata::load(&file, ArrowReaderOptions::new()).map_err(|e| {
        Planned::Fail(Error::file(
            path,
            format!("can't read the Parquet footer: {e}"),
        ))
    })?;
    let schema = meta.schema().clone();
    let md = meta.metadata().clone();
    let descr = md.file_metadata().schema_descr();
    let all = columns::leaves(&schema, descr);
    let targets = columns::select(&all, &opts.columns).map_err(|e| match e {
        columns::Unusable::Missing(m) => Planned::Skip(Error::file(path, m)),
        columns::Unusable::Bad(m) => Planned::Fail(Error::file(path, m)),
    })?;
    let (mask, every) = columns::projection(&targets, &all, descr);
    let prune = targets
        .iter()
        .map(|t| {
            if t.cast || !t.leaf.is_text() {
                return None;
            }
            t.leaf
                .parquet
                .map(|p| (p, md.file_metadata().column_order(p)))
        })
        .collect();
    let mut first_row = Vec::with_capacity(md.num_row_groups());
    let mut at = 0u64;
    for rg in md.row_groups() {
        first_row.push(at);
        at += rg.num_rows().max(0) as u64;
    }
    Ok(PlannedFile {
        path: path.to_path_buf(),
        schema,
        rows: at,
        row_groups: md.num_row_groups(),
        searched: targets.iter().map(|t| t.leaf.name.clone()).collect(),
        meta,
        targets,
        mask,
        every,
        prune,
        first_row,
    })
}

/// Runs `f(0..n)` on up to `threads` threads; results in index order.
fn parallel<T: Send>(n: usize, threads: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<Option<T>>> = Mutex::new((0..n).map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..threads.clamp(1, n.max(1)) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    let r = f(i);
                    out.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(r);
                }
            });
        }
    });
    out.into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .flatten()
        .collect()
}

/// The result of one unit.
struct Done {
    unit: usize,
    rows: u64,
    skip: Option<Skip>,
    hits: Result<Option<Hits>>,
}

impl Plan {
    /// Searches every row group. `on_hits` gets the matches (in file and row order with
    /// `ordered`); an error from it stops the run and is returned. `on_progress` is called
    /// after each row group.
    pub fn run(
        &self,
        on_hits: &mut dyn FnMut(&Plan, &Hits) -> Result<()>,
        on_progress: &mut dyn FnMut(&Progress),
    ) -> Result<Stats> {
        let units: Vec<(usize, usize)> = self
            .files
            .iter()
            .enumerate()
            .flat_map(|(fi, f)| {
                let md = f.meta.metadata();
                (0..f.row_groups)
                    .filter(move |&rg| md.row_group(rg).num_rows() > 0)
                    .map(move |rg| (fi, rg))
            })
            .collect();
        let threads = self.opts.threads.max(1);
        let limit = self.opts.limit;
        let ordered = self.opts.ordered;
        // In order, workers stay within this many units of the next one to deliver.
        let window = threads * 2 + 2;

        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let floor = (Mutex::new(0usize), Condvar::new());
        // Matches wait here for the writer: with many matches, this bounds memory.
        let (tx, rx) = crossbeam_channel::bounded::<Done>(threads);

        let mut stats = Stats {
            files: self.files.len(),
            row_groups: units.len(),
            ..Default::default()
        };
        let mut matched = vec![false; self.files.len()];
        let mut progress = Progress {
            row_groups: units.len(),
            ..Default::default()
        };
        let mut failure: Option<Error> = None;

        std::thread::scope(|s| {
            for _ in 0..threads.min(units.len().max(1)) {
                let tx = tx.clone();
                let (units, next, stop, floor) = (&units, &next, &stop, &floor);
                s.spawn(move || {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let u = next.fetch_add(1, Ordering::Relaxed);
                        if u >= units.len() {
                            break;
                        }
                        if ordered {
                            let (m, cv) = floor;
                            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                            while u >= *g + window && !stop.load(Ordering::Relaxed) {
                                g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                            }
                        }
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let (fi, rg) = units[u];
                        let d = self.unit(u, fi, rg, stop);
                        if tx.send(d).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);

            let mut pending: BTreeMap<usize, Option<Hits>> = BTreeMap::new();
            let mut next_out = 0usize;
            let mut deliver = |h: Hits, stats: &mut Stats| -> Result<bool> {
                let mut h = h;
                if let Some(l) = limit {
                    let room = l.saturating_sub(stats.matches) as usize;
                    if h.rows.len() >= room {
                        h.rows.truncate(room);
                        h.batch = h.batch.slice(0, room);
                        stats.limit_reached = true;
                    }
                }
                if !h.rows.is_empty() {
                    stats.matches += h.rows.len() as u64;
                    matched[h.file] = true;
                    on_hits(self, &h)?;
                }
                Ok(stats.limit_reached)
            };
            for d in &rx {
                if stop.load(Ordering::Relaxed) {
                    continue; // drain, so workers can finish
                }
                progress.row_groups_done += 1;
                match d.skip {
                    Some(Skip::Statistics) => stats.skipped_by_statistics += 1,
                    Some(Skip::Bloom) => stats.skipped_by_bloom += 1,
                    None => {}
                }
                stats.rows_searched += d.rows;
                progress.rows_searched = stats.rows_searched;
                let hits = match d.hits {
                    Ok(h) => h,
                    Err(e) => {
                        stats.errors.push(e);
                        None
                    }
                };
                let mut done = false;
                let r = if ordered {
                    pending.insert(d.unit, hits);
                    let mut r = Ok(false);
                    while let Some(h) = pending.remove(&next_out) {
                        next_out += 1;
                        if let Some(h) = h {
                            r = deliver(h, &mut stats);
                            if !matches!(r, Ok(false)) {
                                break;
                            }
                        }
                    }
                    let (m, cv) = &floor;
                    *m.lock().unwrap_or_else(|e| e.into_inner()) = next_out;
                    cv.notify_all();
                    r
                } else {
                    match hits {
                        Some(h) => deliver(h, &mut stats),
                        None => Ok(false),
                    }
                };
                match r {
                    Ok(true) => done = true,
                    Ok(false) => {}
                    Err(e) => {
                        failure = Some(e);
                        done = true;
                    }
                }
                progress.matches = stats.matches;
                on_progress(&progress);
                if done {
                    stop.store(true, Ordering::Relaxed);
                    let (m, cv) = &floor;
                    drop(m.lock().unwrap_or_else(|e| e.into_inner()));
                    cv.notify_all();
                }
            }
        });
        if let Some(e) = failure {
            return Err(e);
        }
        stats.files_matched = matched.iter().filter(|&&m| m).count();
        Ok(stats)
    }

    fn unit(&self, unit: usize, fi: usize, rg: usize, stop: &AtomicBool) -> Done {
        let f = &self.files[fi];
        let rows = f.meta.metadata().row_group(rg).num_rows().max(0) as u64;
        match self.search_unit(f, fi, rg, stop) {
            Ok(Searched::Skipped(why)) => Done {
                unit,
                rows: 0,
                skip: Some(why),
                hits: Ok(None),
            },
            Ok(Searched::Hits(h)) => Done {
                unit,
                rows,
                skip: None,
                hits: Ok(h),
            },
            Err(e) => Done {
                unit,
                rows: 0,
                skip: None,
                hits: Err(Error::file(&f.path, format!("row group {rg}: {e}"))),
            },
        }
    }

    fn search_unit(
        &self,
        f: &PlannedFile,
        fi: usize,
        rg: usize,
        stop: &AtomicBool,
    ) -> Result<Searched, String> {
        let file = File::open(&f.path).map_err(|e| e.to_string())?;
        let md = f.meta.metadata();
        let q = &self.opts.query;
        if !q.ignore_case
            && matches!(q.mode, Mode::Exact | Mode::Prefix)
            && let Some(terms) = self.matcher.terms()
            && let Some(why) = prune::check(
                &file,
                md.row_group(rg),
                &f.prune,
                terms.raw(),
                q.mode == Mode::Prefix,
            )
        {
            return Ok(Searched::Skipped(why));
        }

        // Pass 1: only the searched columns.
        let reader = ParquetRecordBatchReaderBuilder::new_with_metadata(
            file.try_clone().map_err(|e| e.to_string())?,
            f.meta.clone(),
        )
        .with_row_groups(vec![rg])
        .with_projection(f.mask.clone())
        .with_batch_size(BATCH)
        .build()
        .map_err(|e| e.to_string())?;
        let mut hit_rows: Vec<u32> = Vec::new();
        let mut kept: Vec<(RecordBatch, Vec<bool>)> = Vec::new();
        let mut base = 0u32;
        for b in reader {
            if stop.load(Ordering::Relaxed) {
                return Ok(Searched::Hits(None));
            }
            let b = b.map_err(|e| e.to_string())?;
            let mask = self.batch_hits(f, &b)?;
            hit_rows.extend(
                mask.iter()
                    .enumerate()
                    .filter(|(_, h)| **h)
                    .map(|(i, _)| base + i as u32),
            );
            base += b.num_rows() as u32;
            if f.every && mask.iter().any(|h| *h) {
                kept.push((b, mask));
            }
        }
        if hit_rows.is_empty() {
            return Ok(Searched::Hits(None));
        }

        // Pass 2: every column of the matching rows.
        let batches: Vec<RecordBatch> = if f.every {
            kept.into_iter()
                .map(|(b, m)| arrow::compute::filter_record_batch(&b, &BooleanArray::from(m)))
                .collect::<std::result::Result<_, _>>()
                .map_err(|e| e.to_string())?
        } else {
            let total = md.row_group(rg).num_rows().max(0) as usize;
            let sel = RowSelection::from_consecutive_ranges(ranges(&hit_rows), total);
            ParquetRecordBatchReaderBuilder::new_with_metadata(file, f.meta.clone())
                .with_row_groups(vec![rg])
                .with_row_selection(sel)
                .with_batch_size(hit_rows.len().min(BATCH))
                .build()
                .map_err(|e| e.to_string())?
                .collect::<std::result::Result<_, _>>()
                .map_err(|e| e.to_string())?
        };
        let batch =
            arrow::compute::concat_batches(&f.schema, &batches).map_err(|e| e.to_string())?;
        if batch.num_rows() != hit_rows.len() {
            return Err(format!(
                "read {} rows for {} matches",
                batch.num_rows(),
                hit_rows.len()
            ));
        }
        let first = f.first_row[rg];
        Ok(Searched::Hits(Some(Hits {
            file: fi,
            row_group: rg,
            rows: hit_rows.into_iter().map(|r| first + u64::from(r)).collect(),
            batch,
        })))
    }

    /// Which rows of a projected batch match in any searched column.
    fn batch_hits(&self, f: &PlannedFile, b: &RecordBatch) -> Result<Vec<bool>, String> {
        let mut hit = vec![false; b.num_rows()];
        for t in &f.targets {
            let root = f.schema.field(t.leaf.root).name();
            let col = b
                .column_by_name(root)
                .ok_or_else(|| format!("column {root} was not read"))?;
            let leaf = columns::extract(col, &t.leaf.path)?;
            let values = if t.cast {
                arrow::compute::cast(&leaf.values, &DataType::Utf8).map_err(|e| e.to_string())?
            } else {
                leaf.values
            };
            let rows = leaf.rows.as_deref();
            let valid = leaf.valid.as_ref();
            values_hits(&self.matcher, values.as_ref(), &mut |e| {
                if valid.is_none_or(|v| v.is_valid(e)) {
                    hit[rows.map_or(e, |r| r[e] as usize)] = true;
                }
            })?;
        }
        Ok(hit)
    }
}

enum Searched {
    Skipped(Skip),
    Hits(Option<Hits>),
}

/// Calls `hit(i)` for each matching value `i` of a text or binary array (nulls included;
/// the caller drops them).
fn values_hits(m: &Matcher, a: &dyn Array, hit: &mut dyn FnMut(usize)) -> Result<(), String> {
    let nulls = a.logical_nulls();
    let mut h = |i: usize| {
        if nulls.as_ref().is_none_or(|n| n.is_valid(i)) {
            hit(i);
        }
    };
    match a.data_type() {
        DataType::Utf8 => m.each_hit(a.as_string::<i32>(), &mut h),
        DataType::LargeUtf8 => m.each_hit(a.as_string::<i64>(), &mut h),
        DataType::Binary => m.each_hit(a.as_binary::<i32>(), &mut h),
        DataType::LargeBinary => m.each_hit(a.as_binary::<i64>(), &mut h),
        DataType::Utf8View => {
            let v = a.as_string_view();
            for i in 0..v.len() {
                if m.is_match(v.value(i).as_bytes()) {
                    h(i);
                }
            }
        }
        DataType::BinaryView => {
            let v = a.as_binary_view();
            for i in 0..v.len() {
                if m.is_match(v.value(i)) {
                    h(i);
                }
            }
        }
        DataType::Dictionary(..) => {
            let d = a.as_any_dictionary();
            let mut dict = vec![false; d.values().len()];
            values_hits(m, d.values().as_ref(), &mut |k| dict[k] = true)?;
            for (i, k) in d.normalized_keys().into_iter().enumerate() {
                if dict.get(k).copied().unwrap_or(false) {
                    h(i);
                }
            }
        }
        t => return Err(format!("can't search values of type {t}")),
    }
    Ok(())
}

/// Sorted row indices as runs of consecutive rows.
fn ranges(rows: &[u32]) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        if i >= rows.len() {
            return None;
        }
        let start = rows[i] as usize;
        let mut end = start + 1;
        i += 1;
        while i < rows.len() && rows[i] as usize == end {
            end += 1;
            i += 1;
        }
        Some(start..end)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_of_rows() {
        let r: Vec<_> = ranges(&[0, 1, 2, 5, 7, 8]).collect();
        assert_eq!(r, vec![0..3, 5..6, 7..9]);
        assert_eq!(ranges(&[]).count(), 0);
    }
}
