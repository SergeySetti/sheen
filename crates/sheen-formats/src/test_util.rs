//! Test helpers: Parquet files with every kind of column. Not part of the API.

use std::path::Path;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Date32Array, Float64Array, Int16Array,
    Int32Builder, Int64Array, ListArray, MapBuilder, RecordBatch, StringArray, StringBuilder,
    StructArray, TimestampMicrosecondArray,
};
use arrow::buffer::OffsetBuffer;
use arrow::datatypes::{DataType, Field, Schema};
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::WriterProperties;

/// Writes `rows` rows to `path`: zstd, 100,000 rows per row group. Columns: `id` (BIGINT, not
/// null), `name` (VARCHAR, every 7th NULL), `score`, `raw` (BLOB), `day` (DATE), `seen`
/// (TIMESTAMP WITH TIME ZONE), `small` (SMALLINT), `emails` (list of struct) and `tags` (map).
pub fn write_parquet(path: &Path, rows: usize) {
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::default()))
        .set_max_row_group_row_count(Some(100_000))
        .build();
    let file = std::fs::File::create(path).unwrap();
    let mut w: Option<ArrowWriter<std::fs::File>> = None;
    let mut file = Some(file);
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut start = 0;
    while start < rows || (rows == 0 && w.is_none()) {
        let n = (rows - start).min(50_000);
        let batch = batch(start, n, &mut seed);
        let writer = w.get_or_insert_with(|| {
            ArrowWriter::try_new(file.take().unwrap(), batch.schema(), Some(props.clone())).unwrap()
        });
        writer.write(&batch).unwrap();
        start += n;
        if rows == 0 {
            break;
        }
    }
    w.unwrap().close().unwrap();
}

fn rand_hex(seed: &mut u64) -> String {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    format!("{:016x}", *seed)
}

fn batch(start: usize, n: usize, seed: &mut u64) -> RecordBatch {
    let ids = start as i64..(start + n) as i64;
    let id: ArrayRef = Arc::new(Int64Array::from_iter_values(ids.clone()));
    let name: ArrayRef =
        Arc::new(StringArray::from_iter(ids.clone().map(|i| {
            (i % 7 != 3).then(|| format!("name {i} {}", rand_hex(seed)))
        })));
    let score: ArrayRef = Arc::new(Float64Array::from_iter_values(
        ids.clone().map(|i| i as f64 / 3.0),
    ));
    let raw: ArrayRef = Arc::new(BinaryArray::from_iter_values(
        ids.clone().map(|i| i.to_le_bytes().to_vec()),
    ));
    let day: ArrayRef = Arc::new(Date32Array::from_iter_values(
        ids.clone().map(|i| (i % 20_000) as i32),
    ));
    let seen: ArrayRef = Arc::new(
        TimestampMicrosecondArray::from_iter_values(ids.clone().map(|i| i * 1_000_000))
            .with_timezone("UTC"),
    );
    let small: ArrayRef = Arc::new(Int16Array::from_iter_values(
        ids.clone().map(|i| (i % 1000) as i16),
    ));

    let email = StringArray::from_iter_values(ids.clone().map(|i| format!("u{i}@mail.test")));
    let primary = BooleanArray::from_iter(ids.clone().map(|i| Some(i % 2 == 0)));
    let item = StructArray::from(vec![
        (
            Arc::new(Field::new("email", DataType::Utf8, true)),
            Arc::new(email) as ArrayRef,
        ),
        (
            Arc::new(Field::new("is primary", DataType::Boolean, true)),
            Arc::new(primary) as ArrayRef,
        ),
    ]);
    let item_field = Arc::new(Field::new("item", item.data_type().clone(), true));
    let emails: ArrayRef = Arc::new(ListArray::new(
        item_field,
        OffsetBuffer::from_lengths(std::iter::repeat_n(1, n)),
        Arc::new(item),
        None,
    ));

    let mut mb = MapBuilder::new(None, StringBuilder::new(), Int32Builder::new());
    for i in ids {
        mb.keys().append_value("k");
        mb.values().append_value(i as i32);
        mb.append(true).unwrap();
    }
    let tags: ArrayRef = Arc::new(mb.finish());

    let cols = [
        ("id", id, false),
        ("name", name, true),
        ("score", score, true),
        ("raw", raw, true),
        ("day", day, true),
        ("seen", seen, true),
        ("small", small, true),
        ("emails", emails, true),
        ("tags", tags, true),
    ];
    let schema = Schema::new(
        cols.iter()
            .map(|(n, a, null)| Field::new(*n, a.data_type().clone(), *null))
            .collect::<Vec<_>>(),
    );
    RecordBatch::try_new(Arc::new(schema), cols.into_iter().map(|c| c.1).collect()).unwrap()
}
