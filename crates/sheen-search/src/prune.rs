//! Skipping row groups that can't match: min/max statistics for `--exact` and `--prefix`, and
//! bloom filters for `--exact`. A substring or regex search can't use either.

use std::fs::File;

use parquet::basic::{ColumnOrder, SortOrder};
use parquet::bloom_filter::Sbbf;
use parquet::file::metadata::RowGroupMetaData;
use parquet::file::statistics::Statistics;

/// Why a row group was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Skip {
    Statistics,
    Bloom,
}

/// Can a value in `[min, max]` (byte order) equal a term, or start with one?
pub(crate) fn may_match(min: &[u8], max: &[u8], terms: &[Vec<u8>], prefix: bool) -> bool {
    terms.iter().any(|t| {
        let t = t.as_slice();
        if prefix {
            // Values that start with t lie in [t, the next string after every t...).
            // max < t: all values are below. min > t without starting with t: all are above.
            !(max < t || (min > t && !min.starts_with(t)))
        } else {
            min <= t && t <= max
        }
    })
}

/// Statistics of one column chunk, when they order byte arrays the way `may_match` needs.
fn bounds(rg: &RowGroupMetaData, col: usize, order: ColumnOrder) -> Option<(&[u8], &[u8])> {
    if order.sort_order() != SortOrder::UNSIGNED
        || !matches!(order, ColumnOrder::TYPE_DEFINED_ORDER(_))
    {
        return None;
    }
    let st = rg.column(col).statistics()?;
    // Old `min` / `max` fields compared bytes as signed.
    if st.is_min_max_deprecated() {
        return None;
    }
    match st {
        Statistics::ByteArray(s) => Some((s.min_bytes_opt()?, s.max_bytes_opt()?)),
        Statistics::FixedLenByteArray(s) => Some((s.min_bytes_opt()?, s.max_bytes_opt()?)),
        _ => None,
    }
}

/// Decides whether row group `rg` can be skipped: only if no searched column can hold a match.
/// `columns` are the Parquet leaf indices searched, with their column order; `None` for a
/// column means it can't be checked (cast to text, or its leaf is unknown).
pub(crate) fn check(
    file: &File,
    rg: &RowGroupMetaData,
    columns: &[Option<(usize, ColumnOrder)>],
    terms: &[Vec<u8>],
    prefix: bool,
) -> Option<Skip> {
    let mut why = Skip::Statistics;
    for c in columns {
        let (col, order) = (*c)?;
        if let Some((min, max)) = bounds(rg, col, order)
            && !may_match(min, max, terms, prefix)
        {
            continue;
        }
        if !prefix
            && let Ok(Some(bloom)) = Sbbf::read_from_column_chunk(rg.column(col), file)
            && !terms.iter().any(|t| bloom.check(t.as_slice()))
        {
            why = Skip::Bloom;
            continue;
        }
        return None;
    }
    Some(why)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(v: &[&str]) -> Vec<Vec<u8>> {
        v.iter().map(|s| s.as_bytes().to_vec()).collect()
    }

    #[test]
    fn exact_bounds() {
        assert!(may_match(b"b", b"d", &t(&["c"]), false));
        assert!(may_match(b"b", b"d", &t(&["b"]), false));
        assert!(may_match(b"b", b"d", &t(&["d"]), false));
        assert!(!may_match(b"b", b"d", &t(&["a", "e", "da"]), false));
        assert!(may_match(b"b", b"d", &t(&["a", "bz"]), false));
    }

    #[test]
    fn prefix_bounds() {
        // Values in [ab, ac]: prefix "ab" can match, "abc" too, "b" and "aa" can't.
        assert!(may_match(b"ab", b"ac", &t(&["ab"]), true));
        assert!(may_match(b"ab", b"ac", &t(&["abc"]), true));
        assert!(may_match(b"aa", b"ac", &t(&["ab"]), true));
        assert!(!may_match(b"ab", b"ac", &t(&["b"]), true));
        assert!(!may_match(b"ab", b"ac", &t(&["aa"]), true));
        // min starts with the prefix, so it is in range even though it is larger.
        assert!(may_match(b"abz", b"b", &t(&["ab"]), true));
        assert!(!may_match(b"ac", b"b", &t(&["ab"]), true));
    }
}
