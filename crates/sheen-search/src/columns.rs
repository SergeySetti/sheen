//! Which columns are searched, and how to reach their values, nested ones included
//! (`emails.email` inside a `list<struct>`).
//!
//! Lists and maps are transparent in a column path: `emails.email` names the `email` field of
//! the structs in the list `emails`, and `attrs.key` the keys of the map `attrs`.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, BooleanBufferBuilder, FixedSizeListArray, GenericListArray,
    OffsetSizeTrait,
};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, Schema};
use parquet::arrow::ProjectionMask;
use parquet::schema::types::SchemaDescriptor;

/// One leaf of the Arrow schema: a value that is not a struct, list or map.
#[derive(Debug, Clone)]
pub(crate) struct LeafInfo {
    /// Index of the top-level column.
    pub(crate) root: usize,
    /// Field names from the top-level column down to the leaf (lists and maps add none).
    pub(crate) path: Vec<String>,
    /// `root.a.b`, as `-c` names it.
    pub(crate) name: String,
    pub(crate) data_type: DataType,
    /// The Parquet leaf column, when the Arrow and Parquet leaves line up.
    pub(crate) parquet: Option<usize>,
    /// Inside a map: the Parquet reader reads a map whole, never one of its leaves.
    pub(crate) in_map: bool,
}

impl LeafInfo {
    pub(crate) fn is_text(&self) -> bool {
        is_text(&self.data_type)
    }
}

/// Strings, in any of Arrow's layouts.
pub(crate) fn is_text(t: &DataType) -> bool {
    match t {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => true,
        DataType::Dictionary(_, v) => is_text(v),
        _ => false,
    }
}

fn is_bytes(t: &DataType) -> bool {
    match t {
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => true,
        DataType::Dictionary(_, v) => is_bytes(v),
        _ => false,
    }
}

/// Every leaf of `schema`, in Parquet column order.
pub(crate) fn leaves(schema: &Schema, descr: &SchemaDescriptor) -> Vec<LeafInfo> {
    let mut out = Vec::new();
    for (root, f) in schema.fields().iter().enumerate() {
        let start = out.len();
        walk(
            root,
            f.data_type(),
            &mut vec![f.name().clone()],
            false,
            &mut out,
        );
        // Parquet leaves of this root, in order. They line up with the Arrow leaves when the
        // counts agree (always for files Arrow wrote); otherwise projection falls back to
        // whole top-level columns.
        let pq: Vec<usize> = (0..descr.num_columns())
            .filter(|&i| descr.get_column_root_idx(i) == root)
            .collect();
        if pq.len() == out.len() - start {
            for (l, p) in out[start..].iter_mut().zip(pq) {
                l.parquet = Some(p);
            }
        }
    }
    out
}

fn walk(root: usize, t: &DataType, path: &mut Vec<String>, in_map: bool, out: &mut Vec<LeafInfo>) {
    match t {
        DataType::Struct(fields) => {
            for f in fields {
                path.push(f.name().clone());
                walk(root, f.data_type(), path, in_map, out);
                path.pop();
            }
        }
        DataType::List(f)
        | DataType::LargeList(f)
        | DataType::FixedSizeList(f, _)
        | DataType::ListView(f)
        | DataType::LargeListView(f) => walk(root, f.data_type(), path, in_map, out),
        DataType::Map(f, _) => walk(root, f.data_type(), path, true, out),
        _ => out.push(LeafInfo {
            root,
            path: path[1..].to_vec(),
            name: path.join("."),
            data_type: t.clone(),
            parquet: None,
            in_map,
        }),
    }
}

/// A leaf to search, and whether its values are cast to text first.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub(crate) leaf: LeafInfo,
    pub(crate) cast: bool,
}

/// The leaves to search: those `-c` names (with the leaves below a struct, list or map), or
/// every text leaf. Errors name what is missing.
pub(crate) fn select(all: &[LeafInfo], columns: &[String]) -> Result<Vec<Target>, Unusable> {
    if columns.is_empty() {
        let t: Vec<Target> = all
            .iter()
            .filter(|l| l.is_text())
            .map(|l| Target {
                leaf: l.clone(),
                cast: false,
            })
            .collect();
        if t.is_empty() {
            return Err(Unusable::Missing(
                "no text columns to search; name columns with -c".into(),
            ));
        }
        return Ok(t);
    }
    let mut out: Vec<Target> = Vec::new();
    let mut missing: Vec<&str> = Vec::new();
    for c in columns {
        let under = |l: &&LeafInfo, fold: bool| {
            let n = &l.name;
            let eq = |a: &str, b: &str| {
                if fold {
                    a.eq_ignore_ascii_case(b)
                } else {
                    a == b
                }
            };
            eq(n, c) || (n.len() > c.len() && n.as_bytes()[c.len()] == b'.' && eq(&n[..c.len()], c))
        };
        let mut found: Vec<&LeafInfo> = all.iter().filter(|l| under(l, false)).collect();
        if found.is_empty() {
            found = all.iter().filter(|l| under(l, true)).collect();
        }
        if found.is_empty() {
            missing.push(c.as_str());
            continue;
        }
        let text: Vec<&LeafInfo> = found
            .iter()
            .copied()
            .filter(|l| l.is_text() || is_bytes(&l.data_type))
            .collect();
        let picked: Vec<Target> = if !text.is_empty() {
            text.into_iter()
                .map(|l| Target {
                    leaf: l.clone(),
                    cast: false,
                })
                .collect()
        } else {
            let castable: Vec<&LeafInfo> = found
                .iter()
                .copied()
                .filter(|l| castable(&l.data_type))
                .collect();
            if castable.is_empty() {
                return Err(Unusable::Bad(format!(
                    "column {c} has no values that can be searched as text ({})",
                    found[0].data_type
                )));
            }
            castable
                .into_iter()
                .map(|l| Target {
                    leaf: l.clone(),
                    cast: true,
                })
                .collect()
        };
        for t in picked {
            if !out
                .iter()
                .any(|o| o.leaf.name == t.leaf.name && o.leaf.root == t.leaf.root)
            {
                out.push(t);
            }
        }
    }
    if out.is_empty() {
        let what = if missing.len() == 1 {
            "column"
        } else {
            "columns"
        };
        return Err(Unusable::Missing(format!(
            "no {what} {}; columns: {}",
            missing.join(", "),
            names(all)
        )));
    }
    Ok(out)
}

/// Why a file can't be searched as asked.
#[derive(Debug)]
pub(crate) enum Unusable {
    /// It has none of the columns to search: skipped, not an error.
    Missing(String),
    /// A named column can't be searched.
    Bad(String),
}

/// Numbers, dates, booleans and the like: searched as their text.
fn castable(t: &DataType) -> bool {
    t.is_primitive()
        || matches!(
            t,
            DataType::Boolean | DataType::Decimal128(..) | DataType::Decimal256(..)
        )
        || matches!(t, DataType::Dictionary(_, v) if castable(v))
}

fn names(all: &[LeafInfo]) -> String {
    let mut v: Vec<&str> = all.iter().map(|l| l.name.as_str()).collect();
    v.dedup();
    if v.len() > 30 {
        let n = v.len() - 30;
        v.truncate(30);
        format!("{}, ... ({n} more)", v.join(", "))
    } else {
        v.join(", ")
    }
}

/// The Parquet columns to read for `targets`, and whether that is every column of the file.
pub(crate) fn projection(
    targets: &[Target],
    all: &[LeafInfo],
    descr: &SchemaDescriptor,
) -> (ProjectionMask, bool) {
    let mut leaves: Vec<usize> = Vec::new();
    let mut roots: Vec<usize> = Vec::new();
    let mut by_root = false;
    for t in targets {
        match t.leaf.parquet {
            // A map is read whole: take every leaf of its column.
            Some(_) if t.leaf.in_map => leaves.extend(
                all.iter()
                    .filter(|l| l.root == t.leaf.root)
                    .filter_map(|l| l.parquet),
            ),
            Some(p) => leaves.push(p),
            None => by_root = true,
        }
        roots.push(t.leaf.root);
    }
    if by_root {
        roots.sort_unstable();
        roots.dedup();
        let n = all.iter().map(|l| l.root).max().map_or(0, |m| m + 1);
        (
            ProjectionMask::roots(descr, roots.iter().copied()),
            roots.len() == n,
        )
    } else {
        leaves.sort_unstable();
        leaves.dedup();
        let every = leaves.len() == descr.num_columns();
        (ProjectionMask::leaves(descr, leaves), every)
    }
}

/// The values of one searched leaf in a batch.
#[derive(Debug)]
pub(crate) struct Leaf {
    pub(crate) values: ArrayRef,
    /// Row of the batch for each value; `None` when value `i` is row `i`.
    pub(crate) rows: Option<Arc<Vec<u32>>>,
    /// Which values are present, nulls of lists and structs above them included.
    pub(crate) valid: Option<NullBuffer>,
}

/// Finds the values of `path` below `col` (a top-level column of a projected batch).
pub(crate) fn extract(col: &ArrayRef, path: &[String]) -> Result<Leaf, String> {
    descend(col.clone(), path, None, None)
}

fn descend(
    a: ArrayRef,
    path: &[String],
    rows: Option<Arc<Vec<u32>>>,
    valid: Option<NullBuffer>,
) -> Result<Leaf, String> {
    let valid = NullBuffer::union(valid.as_ref(), a.logical_nulls().as_ref());
    match a.data_type() {
        DataType::Struct(_) => {
            let s = a.as_struct();
            let Some((name, rest)) = path.split_first() else {
                return Err("a struct is not a leaf".into());
            };
            let child = s
                .column_by_name(name)
                .ok_or_else(|| format!("no field {name}"))?
                .clone();
            descend(child, rest, rows, valid)
        }
        DataType::List(_) => list(a.as_list::<i32>(), path, rows, valid),
        DataType::LargeList(_) => list(a.as_list::<i64>(), path, rows, valid),
        DataType::FixedSizeList(..) => fixed(a.as_fixed_size_list(), path, rows, valid),
        DataType::Map(..) => {
            let m = a.as_map();
            let offs: Vec<usize> = m.value_offsets().iter().map(|&o| o as usize).collect();
            let entries: ArrayRef = Arc::new(m.entries().clone());
            let (values, rows, valid) = elements(&offs, entries, rows, valid);
            descend(values, path, rows, valid)
        }
        DataType::ListView(_) | DataType::LargeListView(_) => {
            Err("list views are not supported".into())
        }
        _ => Ok(Leaf {
            values: a,
            rows,
            valid,
        }),
    }
}

fn list<O: OffsetSizeTrait>(
    l: &GenericListArray<O>,
    path: &[String],
    rows: Option<Arc<Vec<u32>>>,
    valid: Option<NullBuffer>,
) -> Result<Leaf, String> {
    let offs: Vec<usize> = l.value_offsets().iter().map(|o| o.as_usize()).collect();
    let (values, rows, valid) = elements(&offs, l.values().clone(), rows, valid);
    descend(values, path, rows, valid)
}

fn fixed(
    l: &FixedSizeListArray,
    path: &[String],
    rows: Option<Arc<Vec<u32>>>,
    valid: Option<NullBuffer>,
) -> Result<Leaf, String> {
    let n = l.value_length() as usize;
    let offs: Vec<usize> = (0..=l.len()).map(|i| i * n).collect();
    let (values, rows, valid) = elements(&offs, l.values().clone(), rows, valid);
    descend(values, path, rows, valid)
}

/// The elements of a list layout (`offsets` per parent value), with the batch row and the
/// presence of each element.
fn elements(
    offsets: &[usize],
    values: ArrayRef,
    rows: Option<Arc<Vec<u32>>>,
    valid: Option<NullBuffer>,
) -> (ArrayRef, Option<Arc<Vec<u32>>>, Option<NullBuffer>) {
    let at = |i: usize| offsets[i];
    let n = offsets.len() - 1;
    let (first, last) = (at(0), at(n));
    let mut erows = Vec::with_capacity(last - first);
    let mut evalid = BooleanBufferBuilder::new(last - first);
    for i in 0..n {
        let row = rows.as_ref().map_or(i as u32, |r| r[i]);
        let ok = valid.as_ref().is_none_or(|v| v.is_valid(i));
        let k = at(i + 1) - at(i);
        erows.extend(std::iter::repeat_n(row, k));
        evalid.append_n(k, ok);
    }
    let values = values.slice(first, last - first);
    let valid = NullBuffer::new(evalid.finish());
    let valid = (valid.null_count() > 0).then_some(valid);
    (values, Some(Arc::new(erows)), valid)
}

#[cfg(test)]
mod tests {
    use arrow::array::{ListArray, RecordBatch, StringArray, StructArray};
    use arrow::datatypes::{Field, Fields};
    use parquet::arrow::ArrowSchemaConverter;

    use super::*;

    fn schema() -> Schema {
        let email = Fields::from(vec![
            Field::new("email", DataType::Utf8, true),
            Field::new("type", DataType::Utf8, true),
            Field::new("n", DataType::Int64, true),
        ]);
        Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new_list("emails", Field::new_struct("item", email, true), true),
            Field::new("user.city", DataType::Utf8, true),
            Field::new_list("phones", Field::new("item", DataType::Utf8, true), true),
        ])
    }

    fn all() -> Vec<LeafInfo> {
        let s = schema();
        let d = ArrowSchemaConverter::new().convert(&s).unwrap();
        leaves(&s, &d)
    }

    fn names(t: &[Target]) -> Vec<String> {
        t.iter().map(|t| t.leaf.name.clone()).collect()
    }

    #[test]
    fn leaves_line_up_with_parquet() {
        let l = all();
        let got: Vec<(String, Option<usize>)> =
            l.iter().map(|l| (l.name.clone(), l.parquet)).collect();
        assert_eq!(
            got,
            vec![
                ("id".into(), Some(0)),
                ("name".into(), Some(1)),
                ("emails.email".into(), Some(2)),
                ("emails.type".into(), Some(3)),
                ("emails.n".into(), Some(4)),
                ("user.city".into(), Some(5)),
                ("phones".into(), Some(6)),
            ]
        );
    }

    #[test]
    fn selecting_columns() {
        let l = all();
        assert_eq!(
            names(&select(&l, &[]).unwrap()),
            ["name", "emails.email", "emails.type", "user.city", "phones"]
        );
        assert_eq!(
            names(&select(&l, &["emails".into()]).unwrap()),
            ["emails.email", "emails.type"]
        );
        assert_eq!(
            names(&select(&l, &["Emails.Email".into()]).unwrap()),
            ["emails.email"]
        );
        assert_eq!(
            names(&select(&l, &["user.city".into()]).unwrap()),
            ["user.city"]
        );
        let t = select(&l, &["id".into()]).unwrap();
        assert!(t[0].cast);
        let Err(Unusable::Missing(e)) = select(&l, &["nope".into()]) else {
            panic!("a missing column must be Missing");
        };
        assert!(
            e.starts_with("no column nope; columns: id, name, emails.email"),
            "{e}"
        );
        // Columns a file has are searched; the others are left out.
        assert_eq!(
            names(&select(&l, &["nope".into(), "name".into()]).unwrap()),
            ["name"]
        );
    }

    #[test]
    fn nested_values_map_to_rows() {
        let email = StringArray::from(vec![Some("a@x"), Some("b@y"), None, Some("c@z")]);
        let fields = Fields::from(vec![Field::new("email", DataType::Utf8, true)]);
        let st = StructArray::new(fields.clone(), vec![Arc::new(email)], None);
        // Rows: [a, b], null, [], [null, c]
        let list = ListArray::new(
            Arc::new(Field::new_struct("item", fields, true)),
            arrow::buffer::OffsetBuffer::new(vec![0, 2, 2, 2, 4].into()),
            Arc::new(st),
            Some(NullBuffer::from(vec![true, false, true, true])),
        );
        let b = RecordBatch::try_from_iter([("emails", Arc::new(list) as ArrayRef)]).unwrap();
        let leaf = extract(b.column(0), &["email".into()]).unwrap();
        assert_eq!(leaf.values.len(), 4);
        assert_eq!(*leaf.rows.unwrap(), vec![0, 0, 3, 3]);
        let v = leaf.valid.unwrap();
        assert_eq!(
            (0..4).map(|i| v.is_valid(i)).collect::<Vec<_>>(),
            [true, true, false, true]
        );
        // A slice of the list keeps the right rows.
        let sliced = b.column(0).slice(2, 2);
        let leaf = extract(&sliced, &["email".into()]).unwrap();
        assert_eq!(*leaf.rows.unwrap(), vec![1, 1]);
    }
}
