//! Writing matches: CSV, JSON Lines and Parquet, each row with the file it came from (`_file`)
//! and its row number in that file (`_row`, from 0).
//!
//! Files may have different columns. CSV and the terminal table use the union of all columns,
//! in the order they first appear; Parquet needs a column to have one type in every file.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, Int64Array, RecordBatch, StringArray, new_null_array};
use arrow::datatypes::{DataType, Field, FieldRef, Schema, SchemaRef};
use arrow::util::display::{ArrayFormatter, FormatOptions};
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::WriterProperties;

use crate::{Error, Hits, Plan, Result};

/// Output file formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Jsonl,
    Parquet,
}

impl Format {
    /// The format an output path asks for by its extension.
    pub fn from_path(p: &Path) -> Option<Self> {
        let ext = p.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "csv" => Some(Self::Csv),
            "jsonl" | "ndjson" | "json" => Some(Self::Jsonl),
            "parquet" | "pq" => Some(Self::Parquet),
            _ => None,
        }
    }
}

/// The columns of the output: `_file`, `_row`, then every column of the searched files.
#[derive(Debug, Clone)]
pub struct Layout {
    pub file_col: String,
    pub row_col: String,
    /// Data columns, in the order they first appear.
    pub fields: Vec<FieldRef>,
}

impl Layout {
    /// The union of the columns of `plan`'s files. With `typed`, a column must have one type
    /// in every file (for Parquet output).
    pub fn new(plan: &Plan, typed: bool) -> Result<Self> {
        let mut fields: Vec<FieldRef> = Vec::new();
        let mut from: Vec<&Path> = Vec::new();
        for f in &plan.files {
            for fld in f.schema.fields() {
                match fields.iter().position(|x| x.name() == fld.name()) {
                    None => {
                        fields.push(Arc::new(fld.as_ref().clone().with_nullable(true)));
                        from.push(&f.path);
                    }
                    Some(i) if typed && !fields[i].data_type().equals_datatype(fld.data_type()) => {
                        return Err(Error::Output(format!(
                            "column {} is {} in {} but {} in {}; write CSV or JSON Lines instead, \
                             or search those files separately",
                            fld.name(),
                            fields[i].data_type(),
                            from[i].display(),
                            fld.data_type(),
                            f.path.display()
                        )));
                    }
                    Some(_) => {}
                }
            }
        }
        let free = |base: &str| {
            let mut n = base.to_string();
            while fields.iter().any(|f| f.name() == &n) {
                n.insert(0, '_');
            }
            n
        };
        Ok(Self {
            file_col: free("_file"),
            row_col: free("_row"),
            fields,
        })
    }

    /// Column names, `_file` and `_row` first.
    pub fn names(&self) -> Vec<String> {
        let mut v = vec![self.file_col.clone(), self.row_col.clone()];
        v.extend(self.fields.iter().map(|f| f.name().clone()));
        v
    }

    /// The matches as text, one row per match, columns as [`Layout::names`]: nested values
    /// as JSON, NULL as `None`.
    pub fn text_rows(&self, label: &str, h: &Hits) -> Result<Vec<Vec<Option<String>>>> {
        let n = h.batch.num_rows();
        let mut cols: Vec<Vec<Option<String>>> = Vec::with_capacity(self.fields.len());
        for f in &self.fields {
            cols.push(match h.batch.column_by_name(f.name()) {
                Some(a) => text_column(a)?,
                None => vec![None; n],
            });
        }
        Ok((0..n)
            .map(|i| {
                let mut r = Vec::with_capacity(cols.len() + 2);
                r.push(Some(label.to_string()));
                r.push(Some(h.rows[i].to_string()));
                r.extend(cols.iter_mut().map(|c| c[i].take()));
                r
            })
            .collect())
    }

    /// The matches as a batch of the output schema (Parquet).
    fn typed_batch(&self, schema: &SchemaRef, label: &str, h: &Hits) -> Result<RecordBatch> {
        let n = h.batch.num_rows();
        let mut cols: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(vec![label; n])),
            Arc::new(Int64Array::from_iter_values(
                h.rows.iter().map(|&r| r as i64),
            )),
        ];
        for f in &self.fields {
            cols.push(match h.batch.column_by_name(f.name()) {
                Some(a) if a.data_type() == f.data_type() => a.clone(),
                Some(a) => arrow::compute::cast(a, f.data_type())
                    .map_err(|e| Error::Output(format!("column {}: {e}", f.name())))?,
                None => new_null_array(f.data_type(), n),
            });
        }
        RecordBatch::try_new(schema.clone(), cols).map_err(|e| Error::Output(e.to_string()))
    }
}

const TEXT: FormatOptions<'static> = FormatOptions::new().with_null("");

/// The values of a column as text: nested values as JSON.
fn text_column(a: &ArrayRef) -> Result<Vec<Option<String>>> {
    let nested = matches!(
        a.data_type(),
        DataType::Struct(_)
            | DataType::List(_)
            | DataType::LargeList(_)
            | DataType::FixedSizeList(..)
            | DataType::Map(..)
            | DataType::ListView(_)
            | DataType::LargeListView(_)
    );
    if nested {
        return json_column(a);
    }
    let f = ArrayFormatter::try_new(a.as_ref(), &TEXT).map_err(|e| Error::Output(e.to_string()))?;
    Ok((0..a.len())
        .map(|i| a.is_valid(i).then(|| f.value(i).to_string()))
        .collect())
}

fn json_column(a: &ArrayRef) -> Result<Vec<Option<String>>> {
    let b =
        RecordBatch::try_from_iter([("v", a.clone())]).map_err(|e| Error::Output(e.to_string()))?;
    let mut buf = Vec::new();
    let mut w = arrow::json::WriterBuilder::new()
        .with_explicit_nulls(true)
        .build::<_, arrow::json::writer::LineDelimited>(&mut buf);
    w.write(&b).map_err(|e| Error::Output(e.to_string()))?;
    w.finish().map_err(|e| Error::Output(e.to_string()))?;
    drop(w);
    // Each line is `{"v":VALUE}`: VALUE is the JSON text of the value, `null` for NULL.
    let mut out = Vec::with_capacity(a.len());
    for line in buf.split(|&c| c == b'\n').filter(|l| !l.is_empty()) {
        let v = line
            .strip_prefix(b"{\"v\":")
            .and_then(|l| l.strip_suffix(b"}"))
            .ok_or_else(|| Error::Output("unexpected JSON from the Arrow writer".into()))?;
        out.push(if v == b"null" {
            None
        } else {
            Some(String::from_utf8_lossy(v).into_owned())
        });
    }
    Ok(out)
}

/// Somewhere matches go.
pub trait HitWriter {
    /// Writes the matches of one row group; `label` names the file in `_file`.
    fn write(&mut self, label: &str, h: &Hits) -> Result<()>;
    /// Finishes the output.
    fn finish(self: Box<Self>) -> Result<()>;
}

/// Opens a writer for `format` on `out` (a file, written as `NAME.part` and renamed at the
/// end), or on `stdout` when `out` is `None` (CSV and JSON Lines only).
pub fn writer(
    plan: &Plan,
    format: Format,
    out: Option<&Path>,
    stdout: Box<dyn Write + Send>,
) -> Result<Box<dyn HitWriter>> {
    let layout = Layout::new(plan, format == Format::Parquet)?;
    let (sink, part): (Box<dyn Write + Send>, Option<(PathBuf, PathBuf)>) = match out {
        Some(p) => {
            let part = part_path(p);
            let f = File::create(&part).map_err(|e| Error::file(&part, e))?;
            (Box::new(f), Some((part, p.to_path_buf())))
        }
        None => (stdout, None),
    };
    Ok(match format {
        Format::Csv => {
            let mut w = CsvWriter {
                layout,
                out: BufWriter::with_capacity(1 << 20, sink),
                part,
            };
            let names = w.layout.names();
            w.row(names.iter().map(|s| Some(s.as_str())))?;
            Box::new(w)
        }
        Format::Jsonl => Box::new(JsonlWriter {
            layout,
            out: BufWriter::with_capacity(1 << 20, sink),
            part,
        }),
        Format::Parquet => {
            let Some((part, dest)) = part else {
                return Err(Error::Output("Parquet output needs a file (-o)".into()));
            };
            let mut fields: Vec<FieldRef> = vec![
                Arc::new(Field::new(&layout.file_col, DataType::Utf8, false)),
                Arc::new(Field::new(&layout.row_col, DataType::Int64, false)),
            ];
            fields.extend(layout.fields.iter().cloned());
            let schema = Arc::new(Schema::new(fields));
            // Row groups as `convert` writes them by default: the writer buffers one.
            let props = WriterProperties::builder()
                .set_compression(Compression::ZSTD(ZstdLevel::default()))
                .set_max_row_group_row_count(Some(100_000))
                .build();
            let file = File::create(&part).map_err(|e| Error::file(&part, e))?;
            let w = ArrowWriter::try_new(file, schema.clone(), Some(props))
                .map_err(|e| Error::Output(e.to_string()))?;
            Box::new(ParquetWriter {
                layout,
                schema,
                w,
                part,
                dest,
            })
        }
    })
}

/// Where an output is written until it is complete.
pub fn part_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Makes the `.part` file the output.
fn commit(part: &Path, dest: &Path) -> Result<()> {
    // Opened for writing: Windows refuses to flush a read-only handle.
    std::fs::OpenOptions::new()
        .write(true)
        .open(part)
        .and_then(|f| f.sync_all())
        .map_err(|e| Error::file(part, e))?;
    std::fs::rename(part, dest).map_err(|e| Error::file(dest, e))
}

struct CsvWriter {
    layout: Layout,
    out: BufWriter<Box<dyn Write + Send>>,
    part: Option<(PathBuf, PathBuf)>,
}

impl CsvWriter {
    fn row<'a>(&mut self, cells: impl Iterator<Item = Option<&'a str>>) -> Result<()> {
        for (i, c) in cells.enumerate() {
            if i > 0 {
                self.out.write_all(b",")?;
            }
            let c = c.unwrap_or("");
            if c.contains([',', '"', '\n', '\r']) {
                self.out.write_all(b"\"")?;
                self.out.write_all(c.replace('"', "\"\"").as_bytes())?;
                self.out.write_all(b"\"")?;
            } else {
                self.out.write_all(c.as_bytes())?;
            }
        }
        self.out.write_all(b"\n")?;
        Ok(())
    }
}

impl HitWriter for CsvWriter {
    fn write(&mut self, label: &str, h: &Hits) -> Result<()> {
        for r in self.layout.text_rows(label, h)? {
            self.row(r.iter().map(|c| c.as_deref()))?;
        }
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<()> {
        let mut s = *self;
        s.out.flush()?;
        drop(s.out);
        if let Some((part, dest)) = s.part {
            commit(&part, &dest)?;
        }
        Ok(())
    }
}

struct JsonlWriter {
    layout: Layout,
    out: BufWriter<Box<dyn Write + Send>>,
    part: Option<(PathBuf, PathBuf)>,
}

impl HitWriter for JsonlWriter {
    fn write(&mut self, label: &str, h: &Hits) -> Result<()> {
        let n = h.batch.num_rows();
        let mut fields: Vec<FieldRef> = vec![
            Arc::new(Field::new(&self.layout.file_col, DataType::Utf8, false)),
            Arc::new(Field::new(&self.layout.row_col, DataType::Int64, false)),
        ];
        fields.extend(h.batch.schema().fields().iter().cloned());
        let mut cols: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(vec![label; n])),
            Arc::new(Int64Array::from_iter_values(
                h.rows.iter().map(|&r| r as i64),
            )),
        ];
        cols.extend(h.batch.columns().iter().cloned());
        let b = RecordBatch::try_new(Arc::new(Schema::new(fields)), cols)
            .map_err(|e| Error::Output(e.to_string()))?;
        let mut w = arrow::json::LineDelimitedWriter::new(&mut self.out);
        w.write(&b).map_err(|e| Error::Output(e.to_string()))?;
        w.finish().map_err(|e| Error::Output(e.to_string()))?;
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<()> {
        let mut s = *self;
        s.out.flush()?;
        drop(s.out);
        if let Some((part, dest)) = s.part {
            commit(&part, &dest)?;
        }
        Ok(())
    }
}

struct ParquetWriter {
    layout: Layout,
    schema: SchemaRef,
    w: ArrowWriter<File>,
    part: PathBuf,
    dest: PathBuf,
}

impl HitWriter for ParquetWriter {
    fn write(&mut self, label: &str, h: &Hits) -> Result<()> {
        let b = self.layout.typed_batch(&self.schema, label, h)?;
        self.w.write(&b).map_err(|e| Error::Output(e.to_string()))
    }

    fn finish(self: Box<Self>) -> Result<()> {
        let s = *self;
        s.w.close().map_err(|e| Error::Output(e.to_string()))?;
        commit(&s.part, &s.dest)
    }
}
