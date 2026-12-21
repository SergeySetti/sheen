//! The writer stage every source shares: row groups, part files, rejects and the resume
//! sidecar.
//!
//! Rows are regrouped before they reach the Parquet writer, so each row group is written as
//! one batch of exactly `row_group_rows` rows (the last one of a part may be smaller). The
//! files then depend only on the rows, not on where blocks were cut, and a resumed run
//! (which starts reading at another place) writes the same bytes as an uninterrupted one.

use std::fs::File;
use std::path::{Path, PathBuf};

use arrow::array::RecordBatch;
use arrow::datatypes::SchemaRef;
use sheen_core::{Error, Result};

use super::resume::{self, Checkpoint};
use super::sink::{ParquetSink, Rejects};
use super::{Codec, Partitions};

/// A bad record: where to resume past it, how to name it, and why it was rejected.
#[derive(Debug)]
pub(crate) struct Reject {
    /// Resume key of the record (see `Output::push`).
    pub(crate) key: u64,
    /// The place shown in the rejects file, e.g. `12` or `a.csv:12`.
    pub(crate) at: String,
    pub(crate) reason: String,
    pub(crate) raw: String,
}

/// Counters kept across a resume.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Totals {
    pub(crate) repeated_headers: u64,
    pub(crate) comments: u64,
    pub(crate) extra_values: u64,
}

/// What the run is, for the sidecar.
pub(crate) struct Tracking {
    pub(crate) fingerprint: String,
    pub(crate) columns: Vec<(String, String)>,
    /// Test hook: abort the process in the part after this many parts are done.
    pub(crate) abort_after_parts: Option<usize>,
}

pub(crate) struct Output {
    base: PathBuf,
    schema: SchemaRef,
    codec: Codec,
    row_group_rows: usize,
    meta: Vec<(String, String)>,
    parts: Option<Partitions>,
    tracking: Option<Tracking>,
    sink: Option<ParquetSink>,
    /// Finished files, in order.
    pub(crate) files: Vec<PathBuf>,
    part_rows: u64,
    part_mem: u64,
    pending: Vec<RecordBatch>,
    pending_rows: usize,
    /// Rows written, including those of an earlier run that this one resumes.
    pub(crate) rows: u64,
    pub(crate) rejects: Rejects,
    pub(crate) totals: Totals,
    lock: Option<(File, PathBuf)>,
}

impl Output {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        base: &Path,
        schema: SchemaRef,
        codec: Codec,
        row_group_rows: usize,
        meta: Vec<(String, String)>,
        parts: Option<Partitions>,
        tracking: Option<Tracking>,
        resumed: Option<&Checkpoint>,
        lock: Option<(File, PathBuf)>,
    ) -> Result<Self> {
        let rejects_path = super::sink::rejects_path(base);
        let (files, rows, rejects, totals) = match resumed {
            Some(c) => (
                (0..c.next_part).map(|i| part_name(base, i)).collect(),
                c.rows,
                Rejects::resume(rejects_path, c.rejects, c.rejects_bytes)?,
                Totals {
                    repeated_headers: c.repeated_headers,
                    comments: c.comments,
                    extra_values: c.extra_values,
                },
            ),
            None => {
                if rejects_path.exists() {
                    std::fs::remove_file(&rejects_path).map_err(|e| Error::io(&rejects_path, e))?;
                }
                (Vec::new(), 0, Rejects::new(rejects_path), Totals::default())
            }
        };
        Ok(Self {
            base: base.to_path_buf(),
            schema,
            codec,
            row_group_rows: row_group_rows.max(1),
            meta,
            parts: parts.filter(|p| p.rows.is_some() || p.mem.is_some()),
            tracking,
            sink: None,
            files,
            part_rows: 0,
            part_mem: 0,
            pending: Vec::new(),
            pending_rows: 0,
            rows,
            rejects,
            totals,
            lock,
        })
    }

    /// Adds the rows of one batch from input `file`, and the records of the same stretch
    /// that were rejected. `keys[i]` is the resume key of row `i`: where reading has to
    /// start again to get that row back (a line number for text, a record number for JSON
    /// and SQLite). `end` is the key just past the batch. Keys grow within a batch, and
    /// rejects are in key order.
    pub(crate) fn push(
        &mut self,
        file: usize,
        batch: &RecordBatch,
        keys: &[u64],
        end: u64,
        rejects: &[Reject],
    ) -> Result<()> {
        let n = batch.num_rows();
        debug_assert_eq!(keys.len(), n);
        let (mut off, mut ri) = (0, 0);
        while off < n {
            let target = self.group_target();
            let take = (target - self.pending_rows).min(n - off);
            self.pending.push(batch.slice(off, take));
            self.pending_rows += take;
            self.rows += take as u64;
            off += take;
            if self.pending_rows < target {
                continue;
            }
            self.flush_group()?;
            if self.part_full() {
                let next = if off < n { keys[off] } else { end };
                while ri < rejects.len() && rejects[ri].key < next {
                    let r = &rejects[ri];
                    self.rejects.add(&r.at, &r.reason, &r.raw)?;
                    ri += 1;
                }
                self.close_part(file, next)?;
            }
        }
        for r in &rejects[ri..] {
            self.rejects.add(&r.at, &r.reason, &r.raw)?;
        }
        Ok(())
    }

    /// Rows the current row group takes: a full group, or what is left of the part.
    fn group_target(&self) -> usize {
        let group = self.row_group_rows;
        match self.parts.and_then(|p| p.rows) {
            Some(limit) => group.min((limit - self.part_rows) as usize),
            None => group,
        }
    }

    fn part_full(&self) -> bool {
        match self.parts {
            None => false,
            Some(p) => {
                p.rows.is_some_and(|r| self.part_rows >= r)
                    || p.mem.is_some_and(|m| self.part_mem >= m)
            }
        }
    }

    fn target(&self) -> PathBuf {
        if self.parts.is_some() {
            part_name(&self.base, self.files.len())
        } else {
            self.base.clone()
        }
    }

    fn open(&mut self) -> Result<&mut ParquetSink> {
        if self.sink.is_none() {
            let sink = ParquetSink::create(
                &self.target(),
                self.schema.clone(),
                self.codec,
                self.row_group_rows,
                self.meta.clone(),
            )?;
            self.sink = Some(sink);
        }
        Ok(self.sink.as_mut().expect("just opened"))
    }

    fn flush_group(&mut self) -> Result<()> {
        if self.pending_rows == 0 {
            return Ok(());
        }
        let batch = arrow::compute::concat_batches(&self.schema, &self.pending)
            .map_err(|e| invalid(&self.base, e))?;
        self.pending.clear();
        let rows = self.pending_rows as u64;
        self.pending_rows = 0;
        let sink = self.open()?;
        sink.write(&batch)?;
        sink.end_row_group()?;
        self.part_rows += rows;
        self.part_mem += batch.get_array_memory_size() as u64;
        if let Some(t) = &self.tracking
            && t.abort_after_parts.is_some_and(|n| self.files.len() >= n)
        {
            // Test hook: die like a killed process, in the middle of a part.
            std::process::abort();
        }
        Ok(())
    }

    /// Finishes the current part and records that reading can resume at `next` in `file`.
    fn close_part(&mut self, file: usize, next: u64) -> Result<()> {
        let target = self.target();
        if let Some(sink) = self.sink.take() {
            sink.finish()?;
            self.files.push(target);
        }
        self.part_rows = 0;
        self.part_mem = 0;
        let Some(t) = &self.tracking else {
            return Ok(());
        };
        let bytes = self.rejects.flush()?;
        resume::save(
            &self.base,
            &Checkpoint {
                version: resume::VERSION,
                fingerprint: t.fingerprint.clone(),
                columns: t.columns.clone(),
                next_part: self.files.len(),
                rows: self.rows,
                file,
                at: next,
                rejects: self.rejects.count,
                rejects_bytes: bytes,
                repeated_headers: self.totals.repeated_headers,
                comments: self.totals.comments,
                extra_values: self.totals.extra_values,
            },
        )
    }

    /// Writes what is left; returns the files and the rejects file, if any.
    pub(crate) fn finish(mut self) -> Result<(Vec<PathBuf>, Option<PathBuf>)> {
        self.flush_group()?;
        if self.sink.is_some() || self.files.is_empty() {
            // No rows at all still gives a valid, empty file.
            let target = self.target();
            self.open()?;
            self.sink.take().expect("open").finish()?;
            self.files.push(target);
        }
        let rejects = std::mem::replace(&mut self.rejects, Rejects::new(PathBuf::new()));
        let rejects_file = rejects.finish()?;
        if self.tracking.is_some() {
            resume::clear(&self.base)?;
        }
        if let Some((f, p)) = self.lock.take() {
            drop(f);
            let _ = std::fs::remove_file(p);
        }
        Ok((std::mem::take(&mut self.files), rejects_file))
    }
}

/// `out.parquet`, part `n` → `out_n.parquet`.
pub fn part_name(base: &Path, n: usize) -> PathBuf {
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = base.extension().map_or_else(
        || "parquet".to_string(),
        |e| e.to_string_lossy().into_owned(),
    );
    base.with_file_name(format!("{stem}_{n}.{ext}"))
}

fn invalid(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::Invalid {
        path: path.to_path_buf(),
        reason: e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_names() {
        assert_eq!(
            part_name(Path::new("d/out.parquet"), 3),
            Path::new("d/out_3.parquet")
        );
        assert_eq!(part_name(Path::new("out"), 0), Path::new("out_0.parquet"));
    }
}
