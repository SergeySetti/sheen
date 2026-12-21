//! The first rows of a Parquet file, as Arrow batches. Only the row groups needed are read.

use std::fs::File;
use std::path::Path;

use arrow::array::RecordBatch;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use sheen_core::{Error, Result};

/// The first `n` rows of the Parquet file at `path`.
pub fn head(path: &Path, n: usize) -> Result<Vec<RecordBatch>> {
    let bad = |e: &dyn std::fmt::Display| Error::Invalid {
        path: path.to_path_buf(),
        reason: e.to_string(),
    };
    let file = File::open(path).map_err(|e| Error::io(path, e))?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| bad(&e))?
        .with_batch_size(n.clamp(1, 8192))
        .with_limit(n)
        .build()
        .map_err(|e| bad(&e))?;
    reader.collect::<Result<Vec<_>, _>>().map_err(|e| bad(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array, Int64Array};

    #[test]
    fn first_rows_across_row_groups() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.parquet");
        crate::test_util::write_parquet(&p, 250_000);
        let b = head(&p, 3).unwrap();
        let rows: usize = b.iter().map(|b| b.num_rows()).sum();
        assert_eq!(rows, 3);
        let ids = b[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(ids.values()[..3], [0, 1, 2]);
        assert_eq!(
            head(&p, 0)
                .unwrap()
                .iter()
                .map(|b| b.num_rows())
                .sum::<usize>(),
            0
        );
        assert_eq!(b[0].num_columns(), 9);
        assert!(!b[0].column(1).is_empty());
    }
}
