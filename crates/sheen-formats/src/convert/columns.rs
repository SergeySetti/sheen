//! Column types, their inference from sample values, and Arrow builders.

use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryBuilder, BooleanBuilder, Float64Builder, Int64Builder, RecordBatch,
    StringBuilder, UInt64Builder,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};

/// The type of an output column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColType {
    Utf8,
    Int64,
    /// MySQL's BIGINT UNSIGNED.
    UInt64,
    Float64,
    Bool,
    /// Bytes (SQLite blobs).
    Binary,
}

impl ColType {
    pub(crate) fn arrow(self) -> DataType {
        match self {
            Self::Utf8 => DataType::Utf8,
            Self::Int64 => DataType::Int64,
            Self::UInt64 => DataType::UInt64,
            Self::Float64 => DataType::Float64,
            Self::Bool => DataType::Boolean,
            Self::Binary => DataType::Binary,
        }
    }

    /// Name for the resume sidecar.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf8",
            Self::Int64 => "int64",
            Self::UInt64 => "uint64",
            Self::Float64 => "float64",
            Self::Bool => "bool",
            Self::Binary => "binary",
        }
    }

    pub(crate) fn from_name(s: &str) -> Option<Self> {
        [
            Self::Utf8,
            Self::Int64,
            Self::UInt64,
            Self::Float64,
            Self::Bool,
            Self::Binary,
        ]
        .into_iter()
        .find(|t| t.as_str() == s)
    }
}

/// What the sample values of one column were.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Seen {
    int: bool,
    float: bool,
    bool: bool,
    text: bool,
}

impl Seen {
    /// Notes one value of text input (CSV, pgcopy).
    pub(crate) fn text_value(&mut self, v: &str) {
        if parse_int(v).is_some() {
            self.int = true;
        } else if parse_float(v).is_some() {
            self.float = true;
        } else if parse_bool(v).is_some() {
            self.bool = true;
        } else {
            self.text = true;
        }
    }

    pub(crate) fn int(&mut self) {
        self.int = true;
    }
    pub(crate) fn float(&mut self) {
        self.float = true;
    }
    pub(crate) fn boolean(&mut self) {
        self.bool = true;
    }
    pub(crate) fn text(&mut self) {
        self.text = true;
    }

    /// The narrowest type that holds every value seen. A column with no values is text.
    pub(crate) fn col_type(self) -> ColType {
        match (self.int, self.float, self.bool, self.text) {
            (_, _, _, true) | (false, false, false, false) => ColType::Utf8,
            (true, false, false, false) => ColType::Int64,
            (_, true, false, false) => ColType::Float64,
            (false, false, true, false) => ColType::Bool,
            _ => ColType::Utf8,
        }
    }
}

/// An integer as written by a database: `0`, `-12`, `345`. No sign `+`, no leading zeros
/// (`007` and `+380...` are codes and phone numbers, kept as text).
pub(crate) fn parse_int(v: &str) -> Option<i64> {
    let d = v.strip_prefix('-').unwrap_or(v);
    let ok = !d.is_empty()
        && d.len() <= 18
        && d.bytes().all(|b| b.is_ascii_digit())
        && (d == "0" || !d.starts_with('0'));
    if ok { v.parse().ok() } else { None }
}

/// A decimal number: `1.5`, `-0.25`, `3e10`. No leading zeros before the point except one.
pub(crate) fn parse_float(v: &str) -> Option<f64> {
    let d = v.strip_prefix('-').unwrap_or(v);
    let mantissa_end = d.find(['e', 'E']).unwrap_or(d.len());
    let (m, exp) = d.split_at(mantissa_end);
    let (int, frac) = m.split_once('.').unwrap_or((m, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let ok = !int.is_empty()
        && digits(int)
        && digits(frac)
        && (int == "0" || !int.starts_with('0'))
        && (m.contains('.') || !exp.is_empty())
        && (exp.is_empty() || {
            let e = &exp[1..];
            let e = e.strip_prefix(['-', '+']).unwrap_or(e);
            !e.is_empty() && digits(e)
        });
    if ok {
        v.parse::<f64>().ok().filter(|f| f.is_finite())
    } else {
        None
    }
}

pub(crate) fn parse_bool(v: &str) -> Option<bool> {
    if v.eq_ignore_ascii_case("true") {
        Some(true)
    } else if v.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// A value ready to append.
#[derive(Debug, Clone)]
pub(crate) enum Cell<'a> {
    Null,
    Str(std::borrow::Cow<'a, str>),
    Int(i64),
    Float(f64),
    Bool(bool),
    UInt(u64),
    Bytes(std::borrow::Cow<'a, [u8]>),
}

/// Converts a text value for a column of type `t`. `None`: it does not fit.
pub(crate) fn text_cell<'a>(t: ColType, v: std::borrow::Cow<'a, str>) -> Option<Cell<'a>> {
    Some(match t {
        ColType::Utf8 => Cell::Str(v),
        ColType::Int64 => Cell::Int(parse_int(&v)?),
        ColType::Float64 => {
            Cell::Float(parse_float(&v).or_else(|| parse_int(&v).map(|i| i as f64))?)
        }
        ColType::Bool => Cell::Bool(parse_bool(&v)?),
        ColType::Binary | ColType::UInt64 => return None,
    })
}

enum Builder {
    Utf8(StringBuilder),
    Int64(Int64Builder),
    UInt64(UInt64Builder),
    Float64(Float64Builder),
    Bool(BooleanBuilder),
    Binary(BinaryBuilder),
}

/// Builds one record batch, a row at a time.
pub(crate) struct Rows {
    schema: SchemaRef,
    cols: Vec<Builder>,
    len: usize,
}

impl Rows {
    pub(crate) fn new(schema: SchemaRef, capacity: usize) -> Self {
        let cols = schema
            .fields()
            .iter()
            .map(|f| match f.data_type() {
                DataType::Int64 => Builder::Int64(Int64Builder::with_capacity(capacity)),
                DataType::UInt64 => Builder::UInt64(UInt64Builder::with_capacity(capacity)),
                DataType::Float64 => Builder::Float64(Float64Builder::with_capacity(capacity)),
                DataType::Boolean => Builder::Bool(BooleanBuilder::with_capacity(capacity)),
                DataType::Binary => {
                    Builder::Binary(BinaryBuilder::with_capacity(capacity, capacity * 16))
                }
                _ => Builder::Utf8(StringBuilder::with_capacity(capacity, capacity * 16)),
            })
            .collect();
        Self {
            schema,
            cols,
            len: 0,
        }
    }

    /// Appends one row; `cells` has one value per column, already converted to its type.
    pub(crate) fn push(&mut self, cells: &[Cell<'_>]) {
        debug_assert_eq!(cells.len(), self.cols.len());
        for (b, c) in self.cols.iter_mut().zip(cells) {
            match (b, c) {
                (Builder::Utf8(b), Cell::Str(s)) => b.append_value(s),
                (Builder::Utf8(b), Cell::Int(i)) => b.append_value(i.to_string()),
                (Builder::Utf8(b), Cell::Float(f)) => b.append_value(f.to_string()),
                (Builder::Utf8(b), Cell::Bool(v)) => b.append_value(v.to_string()),
                (Builder::Int64(b), Cell::Int(i)) => b.append_value(*i),
                (Builder::UInt64(b), Cell::UInt(i)) => b.append_value(*i),
                (Builder::Float64(b), Cell::Float(f)) => b.append_value(*f),
                (Builder::Float64(b), Cell::Int(i)) => b.append_value(*i as f64),
                (Builder::Bool(b), Cell::Bool(v)) => b.append_value(*v),
                (Builder::Binary(b), Cell::Bytes(v)) => b.append_value(v),
                (Builder::Binary(b), Cell::Str(s)) => b.append_value(s.as_bytes()),
                (b, _) => b.append_null(),
            }
        }
        self.len += 1;
    }

    /// Rows pushed so far.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn finish(mut self) -> RecordBatch {
        let arrays: Vec<ArrayRef> = self
            .cols
            .iter_mut()
            .map(|b| -> ArrayRef {
                match b {
                    Builder::Utf8(b) => Arc::new(b.finish()),
                    Builder::Int64(b) => Arc::new(b.finish()),
                    Builder::Float64(b) => Arc::new(b.finish()),
                    Builder::Bool(b) => Arc::new(b.finish()),
                    Builder::Binary(b) => Arc::new(b.finish()),
                    Builder::UInt64(b) => Arc::new(b.finish()),
                }
            })
            .collect();
        let opts = arrow::array::RecordBatchOptions::new().with_row_count(Some(self.len));
        RecordBatch::try_new_with_options(self.schema, arrays, &opts)
            .expect("builders follow the schema")
    }
}

impl Builder {
    fn append_null(&mut self) {
        match self {
            Self::Utf8(b) => b.append_null(),
            Self::Int64(b) => b.append_null(),
            Self::Float64(b) => b.append_null(),
            Self::Bool(b) => b.append_null(),
            Self::Binary(b) => b.append_null(),
            Self::UInt64(b) => b.append_null(),
        }
    }
}

/// A schema of nullable columns.
pub(crate) fn schema(cols: &[(String, ColType)]) -> SchemaRef {
    Arc::new(Schema::new(
        cols.iter()
            .map(|(n, t)| Field::new(n, t.arrow(), true))
            .collect::<Vec<_>>(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(parse_int("0"), Some(0));
        assert_eq!(parse_int("-42"), Some(-42));
        assert_eq!(parse_int("007"), None);
        assert_eq!(parse_int("+380501234567"), None);
        assert_eq!(parse_int("1234567890123456789"), None);
        assert_eq!(parse_int(""), None);
        assert_eq!(parse_float("1.5"), Some(1.5));
        assert_eq!(parse_float("-0.25"), Some(-0.25));
        assert_eq!(parse_float("3e2"), Some(300.0));
        assert_eq!(parse_float("1.5E-1"), Some(0.15));
        assert_eq!(parse_float("12"), None);
        assert_eq!(parse_float("01.5"), None);
        assert_eq!(parse_float("1."), Some(1.0));
        assert_eq!(parse_float(".5"), None);
        assert_eq!(parse_float("1e"), None);
        assert_eq!(parse_float("1.2.3"), None);
        assert_eq!(parse_float("NaN"), None);
    }

    #[test]
    fn inference() {
        let t = |vals: &[&str]| {
            let mut s = Seen::default();
            vals.iter().for_each(|v| s.text_value(v));
            s.col_type()
        };
        assert_eq!(t(&["1", "2"]), ColType::Int64);
        assert_eq!(t(&["1", "2.5"]), ColType::Float64);
        assert_eq!(t(&["true", "FALSE"]), ColType::Bool);
        assert_eq!(t(&["1", "x"]), ColType::Utf8);
        assert_eq!(t(&["1", "true"]), ColType::Utf8);
        assert_eq!(t(&["0501", "12"]), ColType::Utf8);
        assert_eq!(t(&[]), ColType::Utf8);
    }
}
