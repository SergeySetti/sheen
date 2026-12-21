//! Rows on stdout: a table when it fits the terminal, one record per block when it doesn't,
//! or JSON Lines with `-j`.

use std::io::{IsTerminal, Write};
use std::sync::Arc;

use arrow::array::{ArrayRef, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::util::display::{ArrayFormatter, FormatOptions};

const OPTIONS: FormatOptions<'static> = FormatOptions::new().with_null("NULL");

/// Prints `batches` as a table, as vertical records, or (`jsonl`) as JSON Lines.
pub(crate) fn print_batches(
    out: &mut dyn Write,
    batches: &[RecordBatch],
    jsonl: bool,
) -> anyhow::Result<()> {
    if jsonl {
        let mut w = arrow::json::LineDelimitedWriter::new(out);
        w.write_batches(&batches.iter().collect::<Vec<_>>())?;
        w.finish()?;
        return Ok(());
    }
    if batches.iter().all(|b| b.num_rows() == 0) {
        let cols = batches.first().map_or(0, RecordBatch::num_columns);
        writeln!(out, "(no rows; {cols} columns)")?;
        return Ok(());
    }
    let table =
        arrow::util::pretty::pretty_format_batches_with_options(batches, &OPTIONS)?.to_string();
    let widest = table.lines().map(|l| l.chars().count()).max().unwrap_or(0);
    if terminal_width().is_some_and(|w| widest > w) {
        vertical(out, batches)
    } else {
        writeln!(out, "{table}")?;
        Ok(())
    }
}

/// Width of the terminal stdout goes to; `None` when stdout is not a terminal.
fn terminal_width() -> Option<usize> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    terminal_size::terminal_size().map(|(w, _)| usize::from(w.0))
}

/// `-[ RECORD 1 ]-` blocks with `name | value` lines, as `psql \x` shows them.
fn vertical(out: &mut dyn Write, batches: &[RecordBatch]) -> anyhow::Result<()> {
    let Some(first) = batches.first() else {
        return Ok(());
    };
    let names: Vec<String> = first
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    let w = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let mut n = 0;
    for b in batches {
        let fmts = b
            .columns()
            .iter()
            .map(|c| ArrayFormatter::try_new(c.as_ref(), &OPTIONS))
            .collect::<Result<Vec<_>, _>>()?;
        for row in 0..b.num_rows() {
            n += 1;
            writeln!(out, "-[ RECORD {n} ]{}", "-".repeat(w.saturating_sub(8)))?;
            for (name, f) in names.iter().zip(&fmts) {
                writeln!(out, "{name:<w$} | {}", f.value(row))?;
            }
        }
    }
    Ok(())
}

/// A batch of text columns (for rows that come as strings, e.g. from SQLite).
pub(crate) fn text_batch(
    columns: &[String],
    rows: &[Vec<Option<String>>],
) -> anyhow::Result<RecordBatch> {
    let fields: Vec<Field> = columns
        .iter()
        .map(|c| Field::new(c, DataType::Utf8, true))
        .collect();
    let arrays: Vec<ArrayRef> = (0..columns.len())
        .map(|j| Arc::new(StringArray::from_iter(rows.iter().map(|r| r[j].as_deref()))) as ArrayRef)
        .collect();
    Ok(RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch() -> RecordBatch {
        text_batch(
            &["id".into(), "name".into()],
            &[
                vec![Some("1".into()), Some("Олена".into())],
                vec![Some("2".into()), None],
            ],
        )
        .unwrap()
    }

    #[test]
    fn table_and_jsonl() {
        let mut out = Vec::new();
        print_batches(&mut out, &[batch()], false).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("| id | name  |"), "{s}");
        assert!(s.contains("NULL"));
        let mut out = Vec::new();
        print_batches(&mut out, &[batch()], true).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert_eq!(s, "{\"id\":\"1\",\"name\":\"Олена\"}\n{\"id\":\"2\"}\n");
    }

    #[test]
    fn vertical_records() {
        let mut out = Vec::new();
        vertical(&mut out, &[batch()]).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("-[ RECORD 1 ]"), "{s}");
        assert!(s.contains("name | Олена\n"), "{s}");
        assert!(s.contains("name | NULL\n"), "{s}");
    }
}
