//! Excel workbooks (`.xlsx`, `.xlsm`): the table on each sheet, and its conversion to Parquet.
//!
//! A sheet is read twice as a stream of cells, so only the shared strings of the workbook are
//! in memory. The first pass (`survey`) finds the table: rows above it that are much emptier
//! are a preamble, its first row is the header if it looks like one, and every value below
//! gives the column types: whole numbers → Int64, numbers → Float64, booleans → Bool, any text
//! or a mix → Utf8. Dates are numbers with a date format in Excel; they become ISO 8601 text.
//! Cells with an error (`#N/A`) become NULL and are counted. Formulas give their saved value.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Instant;

use calamine::{DataRef, ExcelDateTime, Reader, SheetType, SheetVisible, Xlsx, XlsxCellReader};
use serde::Serialize;
use sheen_core::dialect::{looks_like_header, unique_names};
use sheen_core::{Error, Result};

use crate::convert::columns::{self, Cell, ColType, Rows, Seen};
use crate::convert::output::Output;
use crate::convert::{ConvertOptions, Progress, Summary, Timings, resume};

/// Rows looked at to find the table.
const SAMPLE: usize = 100;

/// Where the table starts, when the user says so; otherwise it is detected.
#[derive(Debug, Clone, Default)]
pub struct SheetOptions {
    /// Skip exactly this many rows of the sheet.
    pub skip_rows: Option<u64>,
    /// The header is on this row (1-based).
    pub header_row: Option<u64>,
    /// There is no header.
    pub no_header: bool,
    /// The table starts on the first row that isn't empty.
    pub no_preamble: bool,
    /// Column names to use; empty: those of the header.
    pub names: Vec<String>,
    /// Text values read as NULL.
    pub nulls: Vec<String>,
}

/// A column of a sheet's table.
#[derive(Debug, Clone, Serialize)]
pub struct SheetColumn {
    /// Name, from the header or `col_N`.
    pub name: String,
    /// Arrow type.
    #[serde(rename = "type")]
    pub type_name: String,
    #[serde(skip)]
    ty: ColType,
    /// Column of the sheet (0 is A).
    #[serde(skip)]
    at: u32,
}

/// The table on one sheet.
#[derive(Debug, Clone, Serialize)]
pub struct SheetInfo {
    /// Name of the sheet.
    pub name: String,
    /// The sheet is hidden in Excel.
    pub hidden: bool,
    /// Data rows (of those read, if the survey had a limit).
    pub rows: u64,
    /// Row of the header (1-based), if there is one.
    pub header_row: Option<u64>,
    /// First row of the table, header included (1-based).
    pub first_row: u64,
    /// Rows with content above the table, cells separated by TABs.
    pub preamble: Vec<String>,
    /// Columns that have a name or a value.
    pub columns: Vec<SheetColumn>,
    /// Cells holding an error such as `#N/A`; they become NULL.
    pub error_cells: u64,
    /// The first data rows as text, as many as the survey was asked for.
    #[serde(skip)]
    pub head: Vec<Vec<Option<String>>>,
    /// The header cells by column, to recognize repeats of the header.
    #[serde(skip)]
    header: Vec<(u32, String)>,
}

/// An open workbook.
pub struct Workbook {
    path: PathBuf,
    book: Xlsx<BufReader<File>>,
}

impl std::fmt::Debug for Workbook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workbook")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn bad(path: &Path, e: &dyn std::fmt::Display) -> Error {
    Error::Invalid {
        path: path.to_path_buf(),
        reason: format!("Excel workbook: {e}"),
    }
}

/// A row of a sheet: its number (1-based) and its cells that aren't empty, by column.
struct Row<'a> {
    number: u64,
    cells: Vec<(u32, DataRef<'a>)>,
}

/// Groups the cells of a sheet into rows; empty rows are left out.
struct RowReader<'a> {
    cells: XlsxCellReader<'a, BufReader<File>>,
    pending: Option<(u32, u32, DataRef<'a>)>,
    /// The end was reached; reading on would be an error.
    done: bool,
}

impl<'a> RowReader<'a> {
    fn next_cell(
        &mut self,
    ) -> std::result::Result<Option<(u32, u32, DataRef<'a>)>, calamine::XlsxError> {
        if let Some(c) = self.pending.take() {
            return Ok(Some(c));
        }
        while !self.done {
            let Some(c) = self.cells.next_cell()? else {
                self.done = true;
                break;
            };
            let (row, col) = c.get_position();
            let v = c.get_value().clone();
            let empty = match &v {
                DataRef::Empty => true,
                DataRef::String(s) => s.is_empty(),
                DataRef::SharedString(s) => s.is_empty(),
                _ => false,
            };
            if !empty {
                return Ok(Some((row, col, v)));
            }
        }
        Ok(None)
    }

    fn next_row(&mut self) -> std::result::Result<Option<Row<'a>>, calamine::XlsxError> {
        let Some((row, col, v)) = self.next_cell()? else {
            return Ok(None);
        };
        let mut cells = vec![(col, v)];
        while let Some((r, c, v)) = self.next_cell()? {
            if r != row {
                self.pending = Some((r, c, v));
                break;
            }
            cells.push((c, v));
        }
        Ok(Some(Row {
            number: u64::from(row) + 1,
            cells,
        }))
    }
}

/// A date as ISO 8601 text; a time of day or a duration as `HH:MM:SS`.
fn date_text(d: &ExcelDateTime) -> String {
    let v = d.as_f64();
    if v < 0.0 {
        return v.to_string();
    }
    if d.is_duration() || v < 1.0 {
        let ms = (v * 86_400_000.0).round() as u64;
        let (s, ms) = (ms / 1000, ms % 1000);
        let t = format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
        return if ms == 0 { t } else { format!("{t}.{ms:03}") };
    }
    let (y, mo, da, h, mi, s, ms) = d.to_ymd_hms_milli();
    let mut t = format!("{y:04}-{mo:02}-{da:02}");
    if (h, mi, s, ms) != (0, 0, 0, 0) {
        t += &format!(" {h:02}:{mi:02}:{s:02}");
    }
    if ms != 0 {
        t += &format!(".{ms:03}");
    }
    t
}

/// The value of a cell; errors are NULL.
fn value<'v>(v: &'v DataRef<'_>, nulls: &[String]) -> Cell<'v> {
    let text = |s: &'v str| {
        if nulls.iter().any(|n| n == s) {
            Cell::Null
        } else {
            Cell::Str(Cow::Borrowed(s))
        }
    };
    match v {
        DataRef::Empty | DataRef::Error(_) => Cell::Null,
        DataRef::Int(i) => Cell::Int(*i),
        // Excel has only floating point numbers; up to 2^53 a whole one is exact.
        DataRef::Float(f) if f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0 => {
            Cell::Int(*f as i64)
        }
        DataRef::Float(f) => Cell::Float(*f),
        DataRef::Bool(b) => Cell::Bool(*b),
        DataRef::String(s) => text(s),
        DataRef::SharedString(s) => text(s),
        DataRef::DateTime(d) => Cell::Str(Cow::Owned(date_text(d))),
        DataRef::DateTimeIso(s) => Cell::Str(Cow::Owned(s.replacen('T', " ", 1))),
        DataRef::DurationIso(s) => text(s),
    }
}

fn cell_text(c: &Cell<'_>) -> Option<String> {
    match c {
        Cell::Str(s) => Some(s.to_string()),
        Cell::Int(i) => Some(i.to_string()),
        Cell::Float(f) => Some(f.to_string()),
        Cell::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// The cells as names: text on one line, without spaces around it.
fn header_cells(row: &Row<'_>) -> Vec<(u32, String)> {
    row.cells
        .iter()
        .map(|(c, v)| {
            let t = cell_text(&value(v, &[])).unwrap_or_default();
            (*c, t.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect()
}

/// Index of the first sample row that is about as full as the rows usually are.
fn table_start(sample: &VecDeque<Row<'_>>) -> usize {
    let mut filled: Vec<usize> = sample.iter().map(|r| r.cells.len()).collect();
    filled.sort_unstable();
    let usual = filled.get(filled.len() / 2).copied().unwrap_or(1);
    let least = (usual * 7).div_ceil(10).max(usual.min(2));
    sample
        .iter()
        .position(|r| r.cells.len() >= least)
        .unwrap_or(0)
}

/// Does the row look like a header of those below? Columns it has no name for don't count:
/// tables with an unnamed first column are common.
fn is_header(row: &Row<'_>, below: &[&Row<'_>]) -> bool {
    let names = header_cells(row);
    let rows: Vec<Vec<String>> = below
        .iter()
        .map(|r| {
            names
                .iter()
                .map(|(c, _)| {
                    let cell = r.cells.iter().find(|x| x.0 == *c);
                    cell.and_then(|x| cell_text(&value(&x.1, &[])))
                        .unwrap_or_default()
                })
                .collect()
        })
        .collect();
    let fields: Vec<String> = names.into_iter().map(|n| n.1).collect();
    looks_like_header(&fields, &rows)
}

impl Workbook {
    /// Opens the workbook at `path` and reads its list of sheets and its shared strings.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| Error::io(path, e))?;
        let book = Xlsx::new(BufReader::with_capacity(1 << 20, file)).map_err(|e| bad(path, &e))?;
        Ok(Self {
            path: path.to_path_buf(),
            book,
        })
    }

    /// Names of the worksheets, in order. Charts and macros are left out.
    pub fn sheets(&self) -> Vec<String> {
        self.book
            .sheets_metadata()
            .iter()
            .filter(|s| s.typ == SheetType::WorkSheet)
            .map(|s| s.name.clone())
            .collect()
    }

    /// `names`, each of which must exist, or every worksheet.
    pub fn select(&self, names: &[String]) -> Result<Vec<String>> {
        let all = self.sheets();
        if names.is_empty() {
            return Ok(all);
        }
        if let Some(n) = names.iter().find(|n| !all.contains(n)) {
            return Err(bad(
                &self.path,
                &format!("no sheet {n:?}; there are: {}", all.join(", ")),
            ));
        }
        Ok(names.to_vec())
    }

    fn rows(&mut self, sheet: &str) -> Result<RowReader<'_>> {
        let path = &self.path;
        let cells = self
            .book
            .worksheet_cells_reader(sheet)
            .map_err(|e| bad(path, &format!("sheet {sheet:?}: {e}")))?;
        Ok(RowReader {
            cells,
            pending: None,
            done: false,
        })
    }

    /// Finds the table of a sheet, its columns and their types, and keeps its first `head`
    /// rows as text. With `limit`, reads only so many data rows. `None`: the sheet is empty.
    pub fn survey(
        &mut self,
        sheet: &str,
        opts: &SheetOptions,
        head: usize,
        limit: Option<u64>,
    ) -> Result<Option<SheetInfo>> {
        let path = self.path.clone();
        let err = |e: calamine::XlsxError| bad(&path, &format!("sheet {sheet:?}: {e}"));
        let hidden = self
            .book
            .sheets_metadata()
            .iter()
            .any(|s| s.name == sheet && s.visible != SheetVisible::Visible);
        let mut reader = self.rows(sheet)?;
        let mut preamble = Vec::new();
        let above = opts
            .header_row
            .map(|n| n.max(1) - 1)
            .or(opts.skip_rows)
            .unwrap_or(0);
        let mut sample: VecDeque<Row<'_>> = VecDeque::new();
        while sample.len() < SAMPLE {
            match reader.next_row().map_err(err)? {
                Some(r) if r.number <= above => preamble.push(row_text(&r)),
                Some(r) => sample.push_back(r),
                None => break,
            }
        }
        let given = opts.header_row.is_some() || opts.skip_rows.is_some() || opts.no_preamble;
        if !given {
            for _ in 0..table_start(&sample) {
                preamble.extend(sample.pop_front().map(|r| row_text(&r)));
            }
        }
        let Some(first) = sample.front() else {
            if above > 0 && !preamble.is_empty() {
                return Err(bad(
                    &path,
                    &format!("sheet {sheet:?} has nothing below row {above}"),
                ));
            }
            return Ok(None);
        };
        let first_row = first.number;
        if opts.header_row.is_some_and(|n| n != first_row) {
            return Err(bad(
                &path,
                &format!("sheet {sheet:?}: row {} is empty, not a header", above + 1),
            ));
        }
        let has_header = !opts.no_header
            && (opts.header_row.is_some()
                || is_header(first, &sample.iter().skip(1).take(50).collect::<Vec<_>>()));
        let header = if has_header {
            header_cells(&sample.pop_front().expect("checked above"))
        } else {
            Vec::new()
        };

        let mut seen: Vec<Option<Seen>> = Vec::new();
        for (c, _) in &header {
            slot(&mut seen, *c);
        }
        let mut info = SheetInfo {
            name: sheet.to_string(),
            hidden,
            rows: 0,
            header_row: has_header.then_some(first_row),
            first_row,
            preamble,
            columns: Vec::new(),
            error_cells: 0,
            head: Vec::new(),
            header,
        };
        let mut kept: Vec<Vec<(u32, String)>> = Vec::new();
        while limit.is_none_or(|n| info.rows < n) {
            let row = match sample.pop_front() {
                Some(r) => r,
                None => match reader.next_row().map_err(err)? {
                    Some(r) => r,
                    None => break,
                },
            };
            if info.repeats_header(&row) {
                continue;
            }
            info.rows += 1;
            let mut texts = Vec::new();
            for (c, v) in &row.cells {
                let s = slot(&mut seen, *c);
                info.error_cells += u64::from(matches!(v, DataRef::Error(_)));
                let v = value(v, &opts.nulls);
                match &v {
                    Cell::Int(_) => s.int(),
                    Cell::Float(_) => s.float(),
                    Cell::Bool(_) => s.boolean(),
                    Cell::Str(_) => s.text(),
                    _ => {}
                }
                if kept.len() < head {
                    texts.extend(cell_text(&v).map(|t| (*c, t)));
                }
            }
            if kept.len() < head {
                kept.push(texts);
            }
        }

        let used: Vec<(u32, Seen)> = seen
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.map(|s| (i as u32, s)))
            .collect();
        let names = if opts.names.is_empty() {
            let given: Vec<String> = used
                .iter()
                .map(|(c, _)| {
                    let h = info.header.iter().find(|h| h.0 == *c);
                    h.map(|h| h.1.clone()).unwrap_or_default()
                })
                .collect();
            unique_names(&given, used.len())
        } else if opts.names.len() == used.len() {
            opts.names.iter().map(|n| n.trim().to_string()).collect()
        } else {
            return Err(bad(
                &path,
                &format!(
                    "--names gives {} names, but sheet {sheet:?} has {} columns",
                    opts.names.len(),
                    used.len()
                ),
            ));
        };
        info.columns = used
            .iter()
            .zip(names)
            .map(|((at, s), name)| SheetColumn {
                name,
                type_name: s.col_type().arrow().to_string(),
                ty: s.col_type(),
                at: *at,
            })
            .collect();
        info.head = kept
            .into_iter()
            .map(|mut r| {
                info.columns
                    .iter()
                    .map(|c| {
                        let i = r.iter().rposition(|x| x.0 == c.at)?;
                        Some(r.swap_remove(i).1)
                    })
                    .collect()
            })
            .collect();
        Ok(Some(info))
    }

    /// Converts the table that `survey` found (without a limit) into `output` or its parts.
    pub fn convert(
        &mut self,
        info: &SheetInfo,
        sheet_opts: &SheetOptions,
        output: &Path,
        opts: &ConvertOptions,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Summary> {
        let started = Instant::now();
        let path = self.path.clone();
        let err =
            |e: calamine::XlsxError| bad(&path, &format!("sheet {:?}: {e}", info.name.as_str()));
        let meta = std::fs::metadata(&path).map_err(|e| Error::io(&path, e))?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let what = format!(
            "xlsx|{}|{}|{modified}|{}|{sheet_opts:?}|{}|{}|{:?}|{:?}",
            path.display(),
            meta.len(),
            info.name,
            opts.row_group_rows,
            opts.all_text,
            opts.codec,
            opts.partitions
        );
        let start = resume::start(output, opts, &what)?;
        let cols: Vec<(String, ColType)> = info
            .columns
            .iter()
            .map(|c| {
                let t = if opts.all_text { ColType::Utf8 } else { c.ty };
                (c.name.clone(), t)
            })
            .collect();
        let schema = columns::schema(&cols);
        let first_data = info.header_row.map_or(info.first_row, |h| h + 1);
        let from = start
            .checkpoint
            .as_ref()
            .map_or(first_data, |c| c.at.max(first_data));
        let resumed_rows = start.checkpoint.as_ref().map(|c| c.rows);
        let mut kv = vec![
            ("sheen.source".to_string(), "xlsx".to_string()),
            ("sheen.sheet".to_string(), info.name.clone()),
        ];
        if !info.preamble.is_empty() {
            kv.push(("sheen.preamble".into(), info.preamble.join("\n")));
        }
        let mut out = Output::new(
            output,
            schema.clone(),
            opts.codec,
            opts.row_group_rows,
            kv,
            Some(opts.partitions),
            start.tracking(&cols, opts),
            start.checkpoint.as_ref(),
            start.lock,
        )?;

        // Position of each sheet column in the output.
        let mut place: Vec<Option<usize>> = Vec::new();
        for (i, c) in info.columns.iter().enumerate() {
            place.resize(place.len().max(c.at as usize + 1), None);
            place[c.at as usize] = Some(i);
        }
        let chunk = opts.row_group_rows.clamp(1, 8192);
        let mut reader = self.rows(&info.name)?;
        let (mut batch, mut keys) = (Rows::new(schema.clone(), chunk), Vec::new());
        let (mut write_secs, mut repeated, mut end) = (0.0, 0, from);
        let mut last_tick = Instant::now();
        loop {
            let row = reader.next_row().map_err(err)?;
            if batch.len() >= chunk || (row.is_none() && batch.len() > 0) {
                let t = Instant::now();
                let full = std::mem::replace(&mut batch, Rows::new(schema.clone(), chunk));
                out.push(0, &full.finish(), &keys, end, &[])?;
                keys.clear();
                write_secs += t.elapsed().as_secs_f64();
            }
            let Some(row) = row else { break };
            if row.number < from {
                continue;
            }
            end = row.number + 1;
            if info.repeats_header(&row) {
                repeated += 1;
                continue;
            }
            let mut cells = vec![Cell::Null; cols.len()];
            for (c, v) in &row.cells {
                if let Some(Some(i)) = place.get(*c as usize) {
                    cells[*i] = value(v, &sheet_opts.nulls);
                }
            }
            batch.push(&cells);
            keys.push(row.number);
            if last_tick.elapsed().as_millis() >= 250 {
                last_tick = Instant::now();
                progress(Progress {
                    rows: out.rows + batch.len() as u64,
                    rows_total: Some(info.rows),
                    ..Progress::default()
                });
            }
        }
        let rows = out.rows;
        let (files, rejects_file) = out.finish()?;
        progress(Progress {
            rows,
            rows_total: Some(info.rows),
            ..Progress::default()
        });
        let total = started.elapsed().as_secs_f64();
        Ok(Summary {
            output: output.to_path_buf(),
            files,
            resumed_rows,
            rejects_file,
            rows,
            columns: cols.len(),
            schema: schema
                .fields()
                .iter()
                .map(|f| (f.name().clone(), f.data_type().to_string()))
                .collect(),
            rejects: 0,
            repeated_headers: repeated,
            comments: 0,
            extra_values: 0,
            error_cells: info.error_cells,
            replacements: 0,
            forced_cuts: 0,
            bytes_read: meta.len(),
            timings: Timings {
                read: total - write_secs,
                parse: 0.0,
                write: write_secs,
                total,
            },
        })
    }
}

impl SheetInfo {
    /// Is this row the header once more?
    fn repeats_header(&self, row: &Row<'_>) -> bool {
        !self.header.is_empty()
            && row.cells.len() == self.header.len()
            && matches!(
                row.cells[0].1,
                DataRef::String(_) | DataRef::SharedString(_)
            )
            && header_cells(row) == self.header
    }
}

fn slot(seen: &mut Vec<Option<Seen>>, col: u32) -> &mut Seen {
    let i = col as usize;
    if seen.len() <= i {
        seen.resize(i + 1, None);
    }
    seen[i].get_or_insert_default()
}

fn row_text(row: &Row<'_>) -> String {
    let cells: Vec<String> = header_cells(row).into_iter().map(|c| c.1).collect();
    cells.join("\t")
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::ExcelDateTimeType;

    #[test]
    fn dates() {
        let t = |v, kind| date_text(&ExcelDateTime::new(v, kind, false));
        let at = ExcelDateTimeType::DateTime;
        assert_eq!(t(45943.0, at), "2025-10-13");
        assert_eq!(t(45943.5, at), "2025-10-13 12:00:00");
        assert_eq!(t(45943.541, at), "2025-10-13 12:59:02.400");
        assert_eq!(t(0.25, at), "06:00:00");
        assert_eq!(t(1.5, ExcelDateTimeType::TimeDelta), "36:00:00");
        let mac = ExcelDateTime::new(0.0 + 1462.0, at, true);
        assert_eq!(date_text(&mac), "1908-01-02");
    }

    #[test]
    fn numbers() {
        let whole = |v: f64| matches!(value(&DataRef::Float(v), &[]), Cell::Int(_));
        assert!(whole(380_501_234_567.0) && whole(-3.0) && whole(0.0));
        assert!(!whole(1.5) && !whole(1e300) && !whole(f64::NAN));
        let null = value(&DataRef::SharedString("-"), &["-".into()]).clone();
        assert!(matches!(null, Cell::Null));
    }
}
