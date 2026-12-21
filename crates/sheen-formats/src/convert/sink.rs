//! The Parquet sink: writes `NAME.parquet.part`, syncs it and renames it, so a half-written
//! file never carries the final name. Bad rows go to `NAME.parquet.rejects`.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use arrow::array::RecordBatch;
use arrow::datatypes::SchemaRef;
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, GzipLevel, ZstdLevel};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use sheen_core::{Error, Result};

use super::Codec;

/// Bytes of the preamble kept in the metadata.
const PREAMBLE_MAX: usize = 64 << 10;

/// `out.parquet` → `out.parquet.part`.
pub(crate) fn part_path(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// `out.parquet` → `out.parquet.rejects`.
pub fn rejects_path(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".rejects");
    PathBuf::from(s)
}

pub(crate) struct ParquetSink {
    out: PathBuf,
    part: PathBuf,
    writer: Option<ArrowWriter<File>>,
}

impl ParquetSink {
    pub(crate) fn create(
        out: &Path,
        schema: SchemaRef,
        codec: Codec,
        row_group_rows: usize,
        meta: Vec<(String, String)>,
    ) -> Result<Self> {
        let part = part_path(out);
        let file = File::create(&part).map_err(|e| Error::io(&part, e))?;
        let compression = match codec {
            Codec::Zstd => Compression::ZSTD(ZstdLevel::default()),
            Codec::Snappy => Compression::SNAPPY,
            Codec::Lz4 => Compression::LZ4_RAW,
            Codec::Gzip => Compression::GZIP(GzipLevel::default()),
            Codec::None => Compression::UNCOMPRESSED,
        };
        let kv: Vec<KeyValue> = meta
            .into_iter()
            .map(|(k, mut v)| {
                if v.len() > PREAMBLE_MAX {
                    let mut i = PREAMBLE_MAX;
                    while !v.is_char_boundary(i) {
                        i -= 1;
                    }
                    v.truncate(i);
                }
                KeyValue::new(k, v)
            })
            .collect();
        let props = WriterProperties::builder()
            .set_compression(compression)
            .set_max_row_group_row_count(Some(row_group_rows.max(1)))
            .set_key_value_metadata((!kv.is_empty()).then_some(kv))
            .set_created_by(format!("sheen {}", env!("CARGO_PKG_VERSION")))
            .build();
        let writer =
            ArrowWriter::try_new(file, schema, Some(props)).map_err(|e| invalid(&part, e))?;
        Ok(Self {
            out: out.to_path_buf(),
            part,
            writer: Some(writer),
        })
    }

    pub(crate) fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        let w = self.writer.as_mut().expect("open until finish");
        w.write(batch).map_err(|e| invalid(&self.part, e))
    }

    /// Ends the current row group.
    pub(crate) fn end_row_group(&mut self) -> Result<()> {
        let w = self.writer.as_mut().expect("open until finish");
        w.flush().map_err(|e| invalid(&self.part, e))
    }

    /// Closes the file, syncs it and gives it its final name.
    pub(crate) fn finish(mut self) -> Result<()> {
        let w = self.writer.take().expect("open until finish");
        let file = w.into_inner().map_err(|e| invalid(&self.part, e))?;
        file.sync_all().map_err(|e| Error::io(&self.part, e))?;
        drop(file);
        std::fs::rename(&self.part, &self.out).map_err(|e| Error::io(&self.out, e))
    }
}

impl Drop for ParquetSink {
    fn drop(&mut self) {
        // Not finished: an error happened. Leave nothing behind.
        if self.writer.take().is_some() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

fn invalid(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::Invalid {
        path: path.to_path_buf(),
        reason: e.to_string(),
    }
}

/// `line<TAB>reason<TAB>raw` per bad row; the file is made at the first one.
pub(crate) struct Rejects {
    path: PathBuf,
    file: Option<BufWriter<File>>,
    pub(crate) count: u64,
    bytes: u64,
}

impl Rejects {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            count: 0,
            bytes: 0,
        }
    }

    /// Continues a rejects file: keeps its first `bytes` bytes (`count` rows) and drops what
    /// an interrupted run wrote after its last checkpoint.
    pub(crate) fn resume(path: PathBuf, count: u64, bytes: u64) -> Result<Self> {
        if bytes == 0 {
            if path.exists() {
                std::fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
            }
            return Ok(Self::new(path));
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| Error::io(&path, e))?;
        f.set_len(bytes).map_err(|e| Error::io(&path, e))?;
        f.seek(SeekFrom::End(0)).map_err(|e| Error::io(&path, e))?;
        Ok(Self {
            path,
            file: Some(BufWriter::new(f)),
            count,
            bytes,
        })
    }

    pub(crate) fn add(&mut self, line: &str, reason: &str, raw: &str) -> Result<()> {
        if self.file.is_none() {
            let f = File::create(&self.path).map_err(|e| Error::io(&self.path, e))?;
            self.file = Some(BufWriter::new(f));
        }
        let f = self.file.as_mut().expect("just made");
        let clean = |s: &str| s.replace('\r', "\\r").replace('\n', "\\n");
        let row = format!(
            "{line}\t{}\t{}\n",
            clean(reason).replace('\t', " "),
            clean(raw)
        );
        f.write_all(row.as_bytes())
            .map_err(|e| Error::io(&self.path, e))?;
        self.count += 1;
        self.bytes += row.len() as u64;
        Ok(())
    }

    /// Flushes to disk; returns the bytes written so far.
    pub(crate) fn flush(&mut self) -> Result<u64> {
        if let Some(f) = self.file.as_mut() {
            f.flush().map_err(|e| Error::io(&self.path, e))?;
            f.get_ref()
                .sync_data()
                .map_err(|e| Error::io(&self.path, e))?;
        }
        Ok(self.bytes)
    }

    /// Flushes; returns the file if any row went there.
    pub(crate) fn finish(mut self) -> Result<Option<PathBuf>> {
        match self.file.take() {
            Some(mut f) => {
                f.flush().map_err(|e| Error::io(&self.path, e))?;
                Ok(Some(self.path.clone()))
            }
            None => Ok(None),
        }
    }
}
