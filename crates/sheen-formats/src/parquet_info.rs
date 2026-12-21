//! Parquet footer reading: schema, row count, row groups, codecs. Only the last 8 bytes and
//! the footer are read, so this is fast on huge files and over network shares. A byte
//! counter proves it (see the tests).

use bytes::Bytes;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parquet::basic::{
    Compression, ConvertedType, LogicalType, Repetition, TimeUnit, Type as Physical,
};
use parquet::file::metadata::{ParquetMetaData, ParquetMetaDataReader};
use parquet::file::reader::{ChunkReader, Length};
use parquet::schema::types::Type;
use serde::Serialize;
use sheen_core::{Error, Result};

/// One top-level column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Column {
    /// Column name.
    pub name: String,
    /// DuckDB type name, e.g. `VARCHAR`, `BIGINT`, `STRUCT(email VARCHAR)[]`.
    #[serde(rename = "type")]
    pub type_name: String,
    /// The column may hold NULL.
    pub nullable: bool,
}

impl Column {
    /// Raw bytes: possibly text in some encoding.
    pub fn is_blob(&self) -> bool {
        self.type_name == "BLOB"
    }

    /// `VARCHAR` or `JSON`.
    pub fn is_text(&self) -> bool {
        matches!(self.type_name.as_str(), "VARCHAR" | "JSON")
    }
}

/// What the footer of a Parquet file says.
#[derive(Debug, Clone, Serialize)]
pub struct ParquetInfo {
    /// File size in bytes.
    pub size_bytes: u64,
    /// Rows in the file.
    pub num_rows: i64,
    /// Row groups.
    pub row_groups: usize,
    /// The writer, e.g. `parquet-cpp-arrow version 18.0.0`.
    pub created_by: Option<String>,
    /// Codecs used by the column chunks, e.g. `["zstd"]`.
    pub codecs: Vec<String>,
    /// Top-level columns.
    pub columns: Vec<Column>,
    /// Key-value metadata, except the bulky `ARROW:schema` (values cut at 200 characters).
    pub key_value: Vec<(String, String)>,
    /// Bytes read from the file to get all this.
    pub bytes_read: u64,
}

/// Reads the footer of the Parquet file at `path`.
pub fn read_footer(path: &Path) -> Result<ParquetInfo> {
    let reader = CountingFile::open(path)?;
    let size = reader.len();
    let bad = |reason: String| Error::Invalid {
        path: path.to_path_buf(),
        reason,
    };
    if size < 12 {
        return Err(bad("too small to be a Parquet file".into()));
    }
    let tail = reader
        .get_bytes(size - 8, 8)
        .map_err(|e| bad(e.to_string()))?;
    match &tail[4..] {
        b"PAR1" => {}
        b"PARE" => {
            return Err(bad(
                "the footer is encrypted (PARE); it can't be read without the key".into(),
            ));
        }
        _ => {
            return Err(bad(
                "not a Parquet file, or cut off: no PAR1 marker at the end".into(),
            ));
        }
    }
    let footer_len = u64::from(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
    if footer_len + 12 > size {
        return Err(bad(format!(
            "the footer says it is {footer_len} bytes, more than the file holds: cut off?"
        )));
    }
    let meta = ParquetMetaDataReader::new()
        .parse_and_finish(&reader)
        .map_err(|e| bad(format!("the footer looks damaged: {e}")))?;
    Ok(info(&meta, size, reader.bytes_read()))
}

fn info(meta: &ParquetMetaData, size: u64, bytes_read: u64) -> ParquetInfo {
    let fm = meta.file_metadata();
    let root = fm.schema_descr().root_schema();
    let columns = root
        .get_fields()
        .iter()
        .map(|f| Column {
            name: f.name().to_string(),
            type_name: field_type(f),
            nullable: repetition(f) != Repetition::REQUIRED,
        })
        .collect();
    let mut codecs: Vec<String> = Vec::new();
    for rg in meta.row_groups() {
        for c in rg.columns() {
            let name = codec_name(c.compression());
            if !codecs.contains(&name) {
                codecs.push(name);
            }
        }
    }
    let key_value = fm
        .key_value_metadata()
        .map(|kv| {
            kv.iter()
                .filter(|e| e.key != "ARROW:schema")
                .map(|e| {
                    let v = e.value.clone().unwrap_or_default();
                    let v = match v.char_indices().nth(200) {
                        Some((i, _)) => format!("{}...", &v[..i]),
                        None => v,
                    };
                    (e.key.clone(), v)
                })
                .collect()
        })
        .unwrap_or_default();
    ParquetInfo {
        size_bytes: size,
        num_rows: fm.num_rows(),
        row_groups: meta.num_row_groups(),
        created_by: fm.created_by().map(str::to_string),
        codecs,
        columns,
        key_value,
        bytes_read,
    }
}

fn codec_name(c: Compression) -> String {
    match c {
        Compression::UNCOMPRESSED => "none",
        Compression::SNAPPY => "snappy",
        Compression::GZIP(_) => "gzip",
        Compression::LZO => "lzo",
        Compression::BROTLI(_) => "brotli",
        Compression::LZ4 => "lz4",
        Compression::ZSTD(_) => "zstd",
        Compression::LZ4_RAW => "lz4_raw",
    }
    .to_string()
}

fn repetition(t: &Type) -> Repetition {
    let b = t.get_basic_info();
    if b.has_repetition() {
        b.repetition()
    } else {
        Repetition::REQUIRED
    }
}

const fn int_name(bits: i8) -> &'static str {
    match bits {
        8 => "TINYINT",
        16 => "SMALLINT",
        32 => "INTEGER",
        _ => "BIGINT",
    }
}

/// DuckDB type of a primitive column.
fn leaf_type(t: &Type) -> String {
    let b = t.get_basic_info();
    let (prec, scale) = (t.get_precision(), t.get_scale());
    if let Some(lt) = b.logical_type_ref() {
        let s = match lt {
            LogicalType::String | LogicalType::Enum => Some("VARCHAR".to_string()),
            LogicalType::Json => Some("JSON".into()),
            LogicalType::Decimal(d) => Some(format!("DECIMAL({},{})", d.precision, d.scale)),
            LogicalType::Date => Some("DATE".into()),
            LogicalType::Time(_) => Some("TIME".into()),
            LogicalType::Timestamp(ts) => Some(if ts.is_adjusted_to_u_t_c {
                "TIMESTAMP WITH TIME ZONE".into()
            } else {
                match ts.unit {
                    TimeUnit::MILLIS => "TIMESTAMP_MS".into(),
                    TimeUnit::NANOS => "TIMESTAMP_NS".into(),
                    _ => "TIMESTAMP".into(),
                }
            }),
            LogicalType::Integer(i) => Some(format!(
                "{}{}",
                if i.is_signed { "" } else { "U" },
                int_name(i.bit_width)
            )),
            LogicalType::Uuid => Some("UUID".into()),
            LogicalType::Float16 => Some("FLOAT".into()),
            _ => None,
        };
        if let Some(s) = s {
            return s;
        }
    }
    let conv = match b.converted_type() {
        ConvertedType::UTF8 | ConvertedType::ENUM => Some("VARCHAR".to_string()),
        ConvertedType::JSON => Some("JSON".into()),
        ConvertedType::DECIMAL => Some(format!("DECIMAL({prec},{scale})")),
        ConvertedType::DATE => Some("DATE".into()),
        ConvertedType::TIME_MILLIS | ConvertedType::TIME_MICROS => Some("TIME".into()),
        ConvertedType::TIMESTAMP_MILLIS => Some("TIMESTAMP_MS".into()),
        ConvertedType::TIMESTAMP_MICROS => Some("TIMESTAMP".into()),
        ConvertedType::INT_8 => Some(int_name(8).into()),
        ConvertedType::INT_16 => Some(int_name(16).into()),
        ConvertedType::INT_32 => Some(int_name(32).into()),
        ConvertedType::INT_64 => Some(int_name(64).into()),
        ConvertedType::UINT_8 => Some(format!("U{}", int_name(8))),
        ConvertedType::UINT_16 => Some(format!("U{}", int_name(16))),
        ConvertedType::UINT_32 => Some(format!("U{}", int_name(32))),
        ConvertedType::UINT_64 => Some(format!("U{}", int_name(64))),
        ConvertedType::INTERVAL => Some("INTERVAL".into()),
        _ => None,
    };
    if let Some(c) = conv {
        return c;
    }
    match t.get_physical_type() {
        Physical::BOOLEAN => "BOOLEAN",
        Physical::INT32 => "INTEGER",
        Physical::INT64 => "BIGINT",
        Physical::INT96 => "TIMESTAMP",
        Physical::FLOAT => "FLOAT",
        Physical::DOUBLE => "DOUBLE",
        Physical::BYTE_ARRAY | Physical::FIXED_LEN_BYTE_ARRAY => "BLOB",
    }
    .to_string()
}

fn is_list(t: &Type) -> bool {
    let b = t.get_basic_info();
    matches!(b.logical_type_ref(), Some(LogicalType::List))
        || b.converted_type() == ConvertedType::LIST
}

fn is_map(t: &Type) -> bool {
    let b = t.get_basic_info();
    matches!(b.logical_type_ref(), Some(LogicalType::Map))
        || matches!(
            b.converted_type(),
            ConvertedType::MAP | ConvertedType::MAP_KEY_VALUE
        )
}

fn ident(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    if plain {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// DuckDB type of a node, ignoring its own repetition.
fn node_type(t: &Type) -> String {
    if t.is_primitive() {
        return leaf_type(t);
    }
    let kids = t.get_fields();
    if is_list(t) && !kids.is_empty() {
        let rep = &kids[0];
        let elem = if rep.is_primitive() {
            // 2-level legacy list: a repeated primitive.
            leaf_type(rep)
        } else if rep.get_fields().len() == 1
            && rep.name() != "array"
            && !rep.name().ends_with("_tuple")
        {
            field_type(&rep.get_fields()[0])
        } else {
            // Legacy: the repeated group itself is the element.
            node_type(rep)
        };
        return format!("{elem}[]");
    }
    if is_map(t) && kids.len() == 1 && kids[0].get_fields().len() == 2 {
        let kv = kids[0].get_fields();
        return format!("MAP({}, {})", field_type(&kv[0]), field_type(&kv[1]));
    }
    let fields: Vec<String> = kids
        .iter()
        .map(|k| format!("{} {}", ident(k.name()), field_type(k)))
        .collect();
    format!("STRUCT({})", fields.join(", "))
}

/// Type of a field; a bare repeated field (no LIST annotation) is a list.
fn field_type(t: &Type) -> String {
    let s = node_type(t);
    if repetition(t) == Repetition::REPEATED {
        format!("{s}[]")
    } else {
        s
    }
}

/// A file that counts the bytes read through it.
struct CountingFile {
    file: File,
    len: u64,
    read: Arc<AtomicU64>,
}

impl CountingFile {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| Error::io(path, e))?;
        let len = file.metadata().map_err(|e| Error::io(path, e))?.len();
        Ok(Self {
            file,
            len,
            read: Arc::new(AtomicU64::new(0)),
        })
    }

    fn bytes_read(&self) -> u64 {
        self.read.load(Ordering::Relaxed)
    }
}

impl Length for CountingFile {
    fn len(&self) -> u64 {
        self.len
    }
}

struct CountingRead {
    inner: File,
    read: Arc<AtomicU64>,
}

impl Read for CountingRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl ChunkReader for CountingFile {
    type T = CountingRead;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        let mut f = self.file.try_clone()?;
        f.seek(SeekFrom::Start(start))?;
        Ok(CountingRead {
            inner: f,
            read: Arc::clone(&self.read),
        })
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        let mut r = self.get_read(start)?;
        let mut buf = vec![0; length];
        r.read_exact(&mut buf)?;
        Ok(Bytes::from(buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::write_parquet;

    #[test]
    fn footer_only_is_read() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("big.parquet");
        write_parquet(&p, 300_000);
        let size = std::fs::metadata(&p).unwrap().len();
        let info = read_footer(&p).unwrap();
        assert_eq!(info.num_rows, 300_000);
        assert!(info.row_groups >= 3, "{}", info.row_groups);
        assert!(size > 1_000_000, "fixture too small: {size}");
        // Our 8-byte check + the 8-byte tail + the footer itself: a few KiB, never the data.
        assert!(
            info.bytes_read < 64 << 10,
            "read {} of {size} bytes",
            info.bytes_read
        );
        assert_eq!(info.codecs, ["zstd"]);
    }

    #[test]
    fn duckdb_type_names() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.parquet");
        write_parquet(&p, 10);
        let info = read_footer(&p).unwrap();
        let cols: Vec<(&str, &str, bool)> = info
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.type_name.as_str(), c.nullable))
            .collect();
        assert_eq!(
            cols,
            [
                ("id", "BIGINT", false),
                ("name", "VARCHAR", true),
                ("score", "DOUBLE", true),
                ("raw", "BLOB", true),
                ("day", "DATE", true),
                ("seen", "TIMESTAMP WITH TIME ZONE", true),
                ("small", "SMALLINT", true),
                (
                    "emails",
                    "STRUCT(email VARCHAR, \"is primary\" BOOLEAN)[]",
                    true
                ),
                ("tags", "MAP(VARCHAR, INTEGER)", true),
            ]
        );
        assert!(info.created_by.unwrap().contains("parquet-rs"));
    }

    #[test]
    fn not_parquet_and_cut_off() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.parquet");
        std::fs::write(&p, b"id,name\n1,alice\n2,bob\n").unwrap();
        let e = read_footer(&p).unwrap_err().to_string();
        assert!(e.contains("no PAR1 marker"), "{e}");

        let p2 = d.path().join("cut.parquet");
        write_parquet(&p2, 1000);
        let mut b = std::fs::read(&p2).unwrap();
        b.truncate(b.len() / 2);
        b.extend_from_slice(b"\xff\xff\xff\x00PAR1");
        std::fs::write(&p2, b).unwrap();
        let e = read_footer(&p2).unwrap_err().to_string();
        assert!(e.contains("cut off"), "{e}");
    }
}
