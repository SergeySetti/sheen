//! The resume sidecar `NAME.parquet.progress.json`, written after each finished part of a
//! partitioned run, and the lock that keeps two runs from writing one output.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sheen_core::{Error, Result};

use super::ConvertOptions;
use super::columns::ColType;
use super::output::{Tracking, part_name};
use super::sink::part_path;

pub(crate) const VERSION: u32 = 1;

/// Where an interrupted run got to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Format of this file.
    pub version: u32,
    /// Hash of the inputs and of the options that change the output.
    pub fingerprint: String,
    /// Column names and types, so the rest is written with the same schema.
    pub columns: Vec<(String, String)>,
    /// Parts finished: `NAME_0` up to `NAME_{next_part - 1}`.
    pub next_part: usize,
    /// Rows in those parts.
    pub rows: u64,
    /// Input to continue with (index in the run's input list).
    pub file: usize,
    /// Where to start reading it again: a 1-based line (text), or record (JSON, SQLite).
    pub at: u64,
    /// Rejected records so far.
    pub rejects: u64,
    /// Bytes of the rejects file that belong to the finished parts.
    pub rejects_bytes: u64,
    /// Repeated header lines skipped so far.
    pub repeated_headers: u64,
    /// Comment lines skipped so far.
    pub comments: u64,
    /// Values put into `_extra` so far.
    pub extra_values: u64,
}

/// `out.parquet` → `out.parquet.progress.json`.
pub fn progress_path(out: &Path) -> PathBuf {
    suffixed(out, ".progress.json")
}

fn lock_path(out: &Path) -> PathBuf {
    suffixed(out, ".lock")
}

fn suffixed(out: &Path, suffix: &str) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Reads the sidecar, if there is one.
pub fn load(out: &Path) -> Result<Option<Checkpoint>> {
    let p = progress_path(out);
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(&p, e)),
    };
    let c: Checkpoint = serde_json::from_str(&text).map_err(|e| Error::Invalid {
        path: p.clone(),
        reason: format!("not a sheen progress file: {e}"),
    })?;
    if c.version != VERSION {
        return Err(Error::Invalid {
            path: p,
            reason: format!(
                "written by another sheen version (format {}); start over with --force",
                c.version
            ),
        });
    }
    Ok(Some(c))
}

/// Replaces the sidecar atomically.
pub(crate) fn save(out: &Path, c: &Checkpoint) -> Result<()> {
    let p = progress_path(out);
    let tmp = suffixed(&p, ".tmp");
    let text = serde_json::to_string_pretty(c).expect("plain data");
    std::fs::write(&tmp, text).map_err(|e| Error::io(&tmp, e))?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)
        .and_then(|f| f.sync_all())
        .map_err(|e| Error::io(&tmp, e))?;
    std::fs::rename(&tmp, &p).map_err(|e| Error::io(&p, e))
}

pub(crate) fn clear(out: &Path) -> Result<()> {
    let p = progress_path(out);
    match std::fs::remove_file(&p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(&p, e)),
    }
}

/// Takes the output's lock file; fails if another run holds it.
pub(crate) fn lock(out: &Path) -> Result<(File, PathBuf)> {
    let p = lock_path(out);
    let f = File::create(&p).map_err(|e| Error::io(&p, e))?;
    match f.try_lock() {
        Ok(()) => Ok((f, p)),
        Err(TryLockError::WouldBlock) => Err(Error::Invalid {
            path: out.to_path_buf(),
            reason: "another sheen convert is writing this output".into(),
        }),
        Err(TryLockError::Error(e)) => Err(Error::io(&p, e)),
    }
}

/// Removes parts from `first` on (finished or `.part`), as long as they come one after the
/// other: what an earlier or interrupted run left.
pub(crate) fn remove_parts_from(out: &Path, first: usize) -> Result<()> {
    let mut n = first;
    loop {
        let (done, part) = (part_name(out, n), part_path(&part_name(out, n)));
        let mut any = false;
        for p in [done, part] {
            if p.exists() {
                std::fs::remove_file(&p).map_err(|e| Error::io(&p, e))?;
                any = true;
            }
        }
        if !any {
            return Ok(());
        }
        n += 1;
    }
}

/// How a run starts: fresh, or where an interrupted one stopped.
pub(crate) struct Start {
    pub(crate) checkpoint: Option<Checkpoint>,
    pub(crate) lock: Option<(File, PathBuf)>,
    fingerprint: String,
}

impl Start {
    /// What the output stage records after each part (partitioned runs only).
    pub(crate) fn tracking(
        &self,
        cols: &[(String, ColType)],
        opts: &ConvertOptions,
    ) -> Option<Tracking> {
        self.lock.as_ref()?;
        Some(Tracking {
            fingerprint: self.fingerprint.clone(),
            columns: cols
                .iter()
                .map(|(n, t)| (n.clone(), t.as_str().to_string()))
                .collect(),
            abort_after_parts: opts.abort_after_parts,
        })
    }
}

/// Sets up a run writing `out`. Partitioned runs take the lock; with `opts.resume` and a
/// sidecar that matches `what` (the inputs and options), the run continues from it, and
/// the parts after its last finished one are removed. Otherwise earlier parts and sidecar
/// are removed and the run starts over.
pub(crate) fn start(out: &Path, opts: &ConvertOptions, what: &str) -> Result<Start> {
    let p = opts.partitions;
    let fp = fingerprint(what);
    if p.rows.is_none() && p.mem.is_none() {
        if opts.resume {
            return Err(Error::Invalid {
                path: out.to_path_buf(),
                reason: "--resume needs part files (--partition-rows or --partition-mem): a \
                         single Parquet file can't be continued"
                    .into(),
            });
        }
        return Ok(Start {
            checkpoint: None,
            lock: None,
            fingerprint: fp,
        });
    }
    let lock = lock(out)?;
    if opts.resume
        && let Some(c) = load(out)?
    {
        if c.fingerprint != fp {
            return Err(Error::Invalid {
                path: progress_path(out),
                reason: "the inputs or options changed since the interrupted run; start over \
                         with --force instead of --resume"
                    .into(),
            });
        }
        remove_parts_from(out, c.next_part)?;
        return Ok(Start {
            checkpoint: Some(c),
            lock: Some(lock),
            fingerprint: fp,
        });
    }
    clear(out)?;
    remove_parts_from(out, 0)?;
    Ok(Start {
        checkpoint: None,
        lock: Some(lock),
        fingerprint: fp,
    })
}

/// The columns a checkpoint recorded.
pub(crate) fn columns(c: &Checkpoint, out: &Path) -> Result<Vec<(String, ColType)>> {
    c.columns
        .iter()
        .map(|(n, t)| {
            ColType::from_name(t)
                .map(|t| (n.clone(), t))
                .ok_or_else(|| Error::Invalid {
                    path: progress_path(out),
                    reason: format!("unknown column type {t:?}"),
                })
        })
        .collect()
}

/// FNV-1a, 64 bits, as hex: stable across builds and platforms.
pub(crate) fn fingerprint(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv() {
        assert_eq!(fingerprint(""), "cbf29ce484222325");
        assert_eq!(fingerprint("a"), "af63dc4c8601ec8c");
    }

    #[test]
    fn save_load_and_lock() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("o.parquet");
        assert!(load(&out).unwrap().is_none());
        let c = Checkpoint {
            version: VERSION,
            fingerprint: "x".into(),
            columns: vec![("a".into(), "int64".into())],
            next_part: 2,
            rows: 10,
            file: 0,
            at: 7,
            rejects: 1,
            rejects_bytes: 5,
            repeated_headers: 0,
            comments: 0,
            extra_values: 0,
        };
        save(&out, &c).unwrap();
        assert_eq!(load(&out).unwrap().unwrap().at, 7);
        clear(&out).unwrap();
        assert!(load(&out).unwrap().is_none());
        let held = lock(&out).unwrap();
        assert!(lock(&out).is_err());
        drop(held);
        assert!(lock(&out).is_ok());
    }

    #[test]
    fn removes_a_run_of_parts() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("o.parquet");
        for n in [0, 1, 4] {
            std::fs::write(part_name(&out, n), "").unwrap();
        }
        std::fs::write(part_path(&part_name(&out, 2)), "").unwrap();
        remove_parts_from(&out, 1).unwrap();
        assert!(part_name(&out, 0).exists());
        assert!(!part_name(&out, 1).exists());
        assert!(!part_path(&part_name(&out, 2)).exists());
        assert!(part_name(&out, 4).exists(), "after a gap: kept");
    }
}
