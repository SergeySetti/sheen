//! MySQL and MariaDB dumps (`mysqldump`, phpMyAdmin, mydumper) to Parquet: one file per table,
//! all written in one pass over the dump.
//!
//! The reader finds the `INSERT INTO ... VALUES` statements and copies whole tuples into a
//! block for their table; workers parse the tuples. Types come from `CREATE TABLE`, or, in a
//! dump without it, from the values of the first block: quoted is text, unquoted a number.
//! Everything else (comments, `SET`, `ALTER`, triggers and routines) is stepped over, never
//! run.

use std::borrow::Cow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arrow::array::RecordBatch;
use arrow::datatypes::SchemaRef;
use crossbeam_channel::{RecvTimeoutError, bounded, unbounded};
use memchr::{memchr, memchr_iter, memchr2, memmem};
use serde::Serialize;
use sheen_core::compress::{self, read_full};
use sheen_core::decode::Decoder;
use sheen_core::path::safe_file_name;
use sheen_core::{Error, Result};

use super::columns::{self, Cell, ColType, Rows};
use super::output::{Output, Reject};
use super::{ConvertOptions, Progress, Summary, TableInfo, TextInput, Timings};

/// A value or statement that runs on for longer than this means a damaged file.
const MAX_CARRY: usize = 1 << 30;

/// Where the tables of a dump go.
#[derive(Debug, Clone)]
pub enum MysqlTarget {
    /// `<folder>/<table>.parquet` for each.
    Folder(PathBuf),
    /// One table into this file.
    File(PathBuf),
}

/// What to convert, and to where.
#[derive(Debug, Clone)]
pub struct MysqlJob {
    /// The dumps. A table that several of them hold goes into one file.
    pub inputs: Vec<TextInput>,
    /// The outputs.
    pub target: MysqlTarget,
    /// Only these tables (`name` or `database.name`, any case); empty: all.
    pub tables: Vec<String>,
    /// Column names for a table that the dump gives none for.
    pub names: Vec<String>,
    /// Overwrite existing files.
    pub force: bool,
}

// ------------------------------------------------------------------------------- reading

#[derive(Debug, Clone, PartialEq)]
struct Column {
    name: String,
    ty: ColType,
    /// BIT: its values may be written as raw bytes.
    bit: bool,
}

/// A column of a dump, as its `CREATE TABLE` declares it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MysqlColumn {
    /// Column name.
    pub name: String,
    /// The type as written, e.g. `int(11) unsigned`. `None`: the dump has no `CREATE TABLE`.
    pub declared_type: Option<String>,
    /// Can it be NULL? `None`: not known.
    pub nullable: Option<bool>,
}

/// A table of a dump.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MysqlTable {
    /// Name; `database.name` in a second database.
    pub name: String,
    /// Rows in the dump.
    pub rows: u64,
    /// Columns in order; empty when the dump doesn't name them.
    pub columns: Vec<MysqlColumn>,
}

/// A table with its final columns, as workers and the writer use it.
#[derive(Debug)]
struct TableDef {
    index: usize,
    label: String,
    cols: Vec<Column>,
    schema: SchemaRef,
}

#[derive(Debug)]
struct Table {
    label: String,
    wanted: bool,
    /// Empty until known.
    cols: Vec<Column>,
    /// The types come from `CREATE TABLE`.
    declared: bool,
    /// What `CREATE TABLE` says, for `mysql_schema`.
    declaration: Vec<MysqlColumn>,
    def: Option<Arc<TableDef>>,
    rows: u64,
    acc: Acc,
    last_map: Option<(Vec<String>, InsertMap)>,
}

/// Tuples collected for one table.
#[derive(Debug, Default)]
struct Acc {
    text: String,
    runs: Vec<Run>,
}

/// Tuples from one place of a dump.
#[derive(Debug)]
struct Run {
    /// Start in the block's text.
    at: usize,
    file: usize,
    line: u64,
    map: InsertMap,
}

/// How the values of an `INSERT` with a column list map to the table's columns: for each of
/// them, the place in the tuple. `None`: in table order. `Err`: why it can't be used.
type InsertMap = Option<Arc<std::result::Result<Vec<Option<usize>>, String>>>;

#[derive(Debug)]
struct Block {
    def: Arc<TableDef>,
    text: String,
    runs: Vec<Run>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    /// At the start of a statement (or in the space before it).
    Statement,
    /// After `VALUES`, between tuples.
    Between,
    /// Inside a tuple.
    Tuple,
}

/// Finds the tables and tuples of dumps, fed piece by piece.
struct Splitter<'j> {
    job: &'j MysqlJob,
    block_size: usize,
    infer_rows: usize,
    all_text: bool,
    nulls: Vec<String>,
    /// Only count: collect no tuples.
    count_only: bool,

    tables: Vec<Table>,
    by_key: HashMap<(String, String), usize>,
    first_db: Option<String>,
    /// Blocks ready to be parsed.
    ready: Vec<Block>,
    collected: usize,

    // Where the reading is; reset for each file.
    file: usize,
    text: String,
    pos: usize,
    /// Line number at `line_pos`.
    line: u64,
    line_pos: usize,
    db: String,
    delimiter: String,
    state: State,
    table: usize,
    map: InsertMap,
    /// Start of the current tuple, and how far it was looked at.
    start: usize,
    scan: usize,
    quote: u8,
    depth: u32,
    /// Whole tuples that were not copied yet.
    run: Option<(usize, usize)>,
}

impl<'j> Splitter<'j> {
    fn new(job: &'j MysqlJob, opts: &ConvertOptions, count_only: bool) -> Self {
        Self {
            job,
            block_size: opts.block_size,
            infer_rows: opts.infer_rows,
            all_text: opts.all_text,
            nulls: opts.nulls.clone(),
            count_only,
            tables: Vec::new(),
            by_key: HashMap::new(),
            first_db: None,
            ready: Vec::new(),
            collected: 0,
            file: 0,
            text: String::new(),
            pos: 0,
            line: 1,
            line_pos: 0,
            db: String::new(),
            delimiter: ";".into(),
            state: State::Statement,
            table: 0,
            map: None,
            start: 0,
            scan: 0,
            quote: 0,
            depth: 0,
            run: None,
        }
    }

    fn start_file(&mut self, file: usize) {
        self.file = file;
        self.text.clear();
        self.pos = 0;
        self.line = 1;
        self.line_pos = 0;
        self.db.clear();
        self.delimiter = ";".into();
        self.state = State::Statement;
        self.run = None;
    }

    fn error(&self, reason: impl Into<String>) -> Error {
        Error::Invalid {
            path: self.job.inputs[self.file].path.clone(),
            reason: reason.into(),
        }
    }

    /// Works through what is in `text`, up to the last thing that is complete.
    fn advance(&mut self, eof: bool) -> Result<()> {
        while match self.state {
            State::Statement => self.statement(eof)?,
            State::Between => self.between(eof)?,
            State::Tuple => self.tuple(eof)?,
        } {}
        self.copy_run()?;
        let keep = if self.state == State::Tuple {
            self.start
        } else {
            self.pos
        };
        if self.text.len() - keep > MAX_CARRY {
            let line = self.line_at(keep);
            return Err(self.error(format!(
                "what starts on line {line} runs on for over 1 GiB: damaged, or not a MySQL dump"
            )));
        }
        self.line_at(keep);
        self.text.drain(..keep);
        self.line_pos = 0;
        self.pos = self.pos.saturating_sub(keep);
        self.start = 0;
        self.scan = self.scan.saturating_sub(keep);
        Ok(())
    }

    /// The line number of `pos`, which never goes back.
    fn line_at(&mut self, pos: usize) -> u64 {
        if pos > self.line_pos {
            self.line +=
                memchr_iter(b'\n', &self.text.as_bytes()[self.line_pos..pos]).count() as u64;
            self.line_pos = pos;
        }
        self.line
    }

    /// Reads the start of a statement, or steps over it. `false`: more text is needed.
    fn statement(&mut self, eof: bool) -> Result<bool> {
        let Some(i) = skip_space(&self.text, self.pos, eof) else {
            return Ok(false);
        };
        self.pos = i;
        let s = &self.text;
        if i == s.len() {
            return Ok(false);
        }
        let word_end = i + s.as_bytes()[i..]
            .iter()
            .take_while(|b| b.is_ascii_alphabetic())
            .count();
        if word_end == s.len() && !eof {
            return Ok(false);
        }
        let word = s[i..word_end].to_ascii_uppercase();
        if word == "DELIMITER" {
            let end = match memchr(b'\n', &s.as_bytes()[i..]) {
                Some(n) => i + n,
                None if eof => s.len(),
                None => return Ok(false),
            };
            let d = s[word_end..end].trim();
            self.delimiter = if d.is_empty() { ";" } else { d }.to_string();
            self.pos = end;
            return Ok(true);
        }
        if self.delimiter != ";" {
            // The body of a trigger or routine. Its INSERTs are code, not data.
            let found = memmem::find(&s.as_bytes()[i..], self.delimiter.as_bytes());
            return Ok(match found {
                Some(n) => {
                    self.pos = i + n + self.delimiter.len();
                    true
                }
                None if eof => {
                    self.pos = s.len();
                    true
                }
                None => false,
            });
        }
        if word == "INSERT" || word == "REPLACE" {
            match insert_header(s, word_end) {
                Header::Values {
                    db,
                    table,
                    columns,
                    at,
                } => {
                    self.table = self.table_index(db, table)?;
                    self.map = self.insert_map(columns);
                    self.pos = at;
                    self.state = State::Between;
                    return Ok(true);
                }
                Header::More if !eof => return Ok(false),
                _ => {}
            }
        }
        let end = match statement_end(s, i) {
            Some(e) => e,
            None if eof => s.len(),
            None => return Ok(false),
        };
        let body = s[word_end..end].to_string();
        self.pos = end;
        match word.as_str() {
            "USE" => {
                if let Some((t, _)) = token(&body, 0)
                    && let Some(n) = t.name()
                {
                    self.db = n;
                }
            }
            "CREATE" => {
                if let Some((db, table, cols)) = create_table(&body, self.all_text) {
                    self.declare(db, table, cols)?;
                }
            }
            _ => {}
        }
        Ok(true)
    }

    /// Finds or adds a table.
    fn table_index(&mut self, db: Option<String>, name: String) -> Result<usize> {
        let db = db.unwrap_or_else(|| self.db.clone());
        let key = (db, name);
        if let Some(&i) = self.by_key.get(&key) {
            return Ok(i);
        }
        let (db, name) = key.clone();
        let first = self.first_db.get_or_insert_with(|| db.clone());
        let label = if db.is_empty() || *first == db {
            name.clone()
        } else {
            format!("{db}.{name}")
        };
        let full = format!("{db}.{name}");
        let wanted = self.job.tables.is_empty()
            || self
                .job
                .tables
                .iter()
                .any(|t| same_name(t, &name) || same_name(t, &full));
        if wanted
            && !self.count_only
            && matches!(self.job.target, MysqlTarget::File(_))
            && let Some(other) = self.tables.iter().find(|t| t.wanted)
        {
            return Err(self.error(format!(
                "-o FILE takes one table, but the dump has more ({}, {label}); give --table NAME, \
                 or -o a folder",
                other.label
            )));
        }
        let i = self.tables.len();
        self.tables.push(Table {
            label,
            wanted,
            cols: Vec::new(),
            declared: false,
            declaration: Vec::new(),
            def: None,
            rows: 0,
            acc: Acc::default(),
            last_map: None,
        });
        self.by_key.insert(key, i);
        Ok(i)
    }

    fn declare(
        &mut self,
        db: Option<String>,
        name: String,
        cols: Vec<(Column, MysqlColumn)>,
    ) -> Result<()> {
        let (cols, declaration): (Vec<_>, Vec<_>) = cols.into_iter().unzip();
        let i = self.table_index(db, name)?;
        let t = &mut self.tables[i];
        if t.declared && t.cols != cols {
            let label = t.label.clone();
            return Err(self.error(format!(
                "table {label} is defined twice, with different columns; convert the dumps to \
                 separate folders"
            )));
        }
        // Rows that came before their CREATE TABLE have fixed the columns already.
        if t.def.is_none() && t.acc.runs.is_empty() {
            t.cols = cols;
            t.declared = true;
            t.declaration = declaration;
        }
        Ok(())
    }

    fn insert_map(&mut self, columns: Option<Vec<String>>) -> InsertMap {
        let list = columns?;
        let t = &mut self.tables[self.table];
        if let Some((l, m)) = &t.last_map
            && *l == list
        {
            return m.clone();
        }
        if t.cols.is_empty() && t.def.is_none() && t.acc.runs.is_empty() {
            t.cols = list
                .iter()
                .map(|n| Column {
                    name: n.clone(),
                    ty: ColType::Utf8,
                    bit: false,
                })
                .collect();
        }
        let same = t.cols.len() == list.len()
            && t.cols.iter().zip(&list).all(|(c, n)| same_name(&c.name, n));
        let map = if same {
            None
        } else {
            let unknown = list
                .iter()
                .find(|n| !t.cols.iter().any(|c| same_name(&c.name, n)));
            Some(Arc::new(match unknown {
                Some(n) => Err(format!("the table has no column {n}")),
                None => {
                    let mut at: Vec<Option<usize>> = t
                        .cols
                        .iter()
                        .map(|c| list.iter().position(|n| same_name(&c.name, n)))
                        .collect();
                    // The tuple's length, checked against each tuple.
                    at.push(Some(list.len()));
                    Ok(at)
                }
            }))
        };
        t.last_map = Some((list, map.clone()));
        map
    }

    /// Between tuples: the next one, or the end of the statement.
    fn between(&mut self, eof: bool) -> Result<bool> {
        let Some(i) = skip_space(&self.text, self.pos, eof) else {
            return Ok(false);
        };
        self.pos = i;
        match self.text.as_bytes().get(i) {
            None => {
                if eof {
                    self.copy_run()?;
                    self.state = State::Statement;
                }
                Ok(false)
            }
            Some(b',') => {
                self.pos += 1;
                Ok(true)
            }
            Some(b'(') => {
                self.state = State::Tuple;
                self.start = i;
                self.scan = i + 1;
                self.depth = 1;
                self.quote = 0;
                Ok(true)
            }
            // `;`, or `ON DUPLICATE KEY UPDATE ...`, which is stepped over as a statement.
            Some(_) => {
                self.copy_run()?;
                self.state = State::Statement;
                Ok(true)
            }
        }
    }

    /// Looks for the end of the current tuple. A doubled quote closes and opens again, which
    /// comes to the same thing here.
    fn tuple(&mut self, eof: bool) -> Result<bool> {
        let b = self.text.as_bytes();
        let mut i = self.scan;
        let mut whole = false;
        while i < b.len() {
            if self.quote != 0 {
                let Some(n) = memchr2(self.quote, b'\\', &b[i..]) else {
                    i = b.len();
                    break;
                };
                i += n;
                if b[i] == b'\\' {
                    if i + 1 == b.len() {
                        break; // what it escapes is in the next piece
                    }
                    i += 2;
                } else {
                    self.quote = 0;
                    i += 1;
                }
                continue;
            }
            match b[i] {
                q @ (b'\'' | b'"' | b'`') => self.quote = q,
                b'(' => self.depth += 1,
                b')' => {
                    self.depth -= 1;
                    if self.depth == 0 {
                        whole = true;
                        i += 1;
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        self.scan = i;
        if !whole {
            if !eof {
                return Ok(false);
            }
            // The dump is cut off: the piece is handed on, and rejected there.
            self.scan = b.len();
        }
        let run_start = self.run.map_or(self.start, |r| r.0);
        self.run = Some((run_start, self.scan));
        self.pos = self.scan;
        self.tables[self.table].rows += u64::from(whole);
        self.state = State::Between;
        Ok(true)
    }

    /// Copies the whole tuples found so far to their table.
    fn copy_run(&mut self) -> Result<()> {
        let Some((a, b)) = self.run.take() else {
            return Ok(());
        };
        let line = self.line_at(a);
        let t = &mut self.tables[self.table];
        if !t.wanted || self.count_only {
            return Ok(());
        }
        t.acc.runs.push(Run {
            at: t.acc.text.len(),
            file: self.file,
            line,
            map: self.map.clone(),
        });
        t.acc.text.push_str(&self.text[a..b]);
        self.collected += b - a;
        if t.acc.text.len() >= self.block_size {
            self.emit(self.table);
        } else if self.collected >= 4 * self.block_size {
            self.emit_all();
        }
        Ok(())
    }

    fn emit_all(&mut self) {
        for i in 0..self.tables.len() {
            self.emit(i);
        }
    }

    fn emit(&mut self, i: usize) {
        if self.tables[i].acc.runs.is_empty() {
            return;
        }
        let acc = std::mem::take(&mut self.tables[i].acc);
        self.collected -= acc.text.len();
        let def = self.def(i, &acc);
        self.ready.push(Block {
            def,
            text: acc.text,
            runs: acc.runs,
        });
    }

    /// The final columns of a table; without a `CREATE TABLE`, from the tuples in `acc`.
    fn def(&mut self, index: usize, acc: &Acc) -> Arc<TableDef> {
        if let Some(d) = &self.tables[index].def {
            return d.clone();
        }
        let t = &mut self.tables[index];
        if !t.declared {
            infer(
                &mut t.cols,
                acc,
                &self.job.names,
                self.infer_rows,
                self.all_text,
                &self.nulls,
            );
        }
        let cols: Vec<(String, ColType)> = t.cols.iter().map(|c| (c.name.clone(), c.ty)).collect();
        let d = Arc::new(TableDef {
            index,
            label: t.label.clone(),
            cols: t.cols.clone(),
            schema: columns::schema(&cols),
        });
        t.def = Some(d.clone());
        d
    }
}

/// Reads the dumps and hands on blocks. `send` returns `false` to stop.
fn read(
    sp: &mut Splitter<'_>,
    counter: &Arc<AtomicU64>,
    mut send: impl FnMut(Block) -> bool,
) -> Result<(u64, f64)> {
    let mut raw = vec![0u8; sp.block_size];
    let mut replacements = 0;
    let mut secs = 0.0;
    let inputs = &sp.job.inputs;
    for (file, input) in inputs.iter().enumerate() {
        let path = &input.path;
        let mut opened = compress::open_counted(path, Some(counter.clone()))?;
        let mut dec = Decoder::new(input.encoding);
        sp.start_file(file);
        let mut eof = false;
        while !eof {
            let t = Instant::now();
            let n = read_full(&mut opened.reader, &mut raw).map_err(|e| Error::io(path, e))?;
            eof = n == 0;
            dec.decode(&raw[..n], &mut sp.text, eof);
            sp.advance(eof)?;
            if eof && file + 1 == inputs.len() {
                sp.emit_all();
            }
            secs += t.elapsed().as_secs_f64();
            for b in sp.ready.drain(..) {
                if !send(b) {
                    return Ok((replacements, secs));
                }
            }
        }
        replacements += dec.replacements();
    }
    Ok((replacements, secs))
}

// ------------------------------------------------------------------------ SQL statements

/// Names are compared without case, as MySQL does for columns.
fn same_name(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

/// Steps over space and comments. `/*!40101 ... */`, which MySQL runs, is a comment here: it
/// holds settings, views and triggers, not rows. `None`: a comment goes on past the end.
fn skip_space(s: &str, mut i: usize, eof: bool) -> Option<usize> {
    let b = s.as_bytes();
    let line = |i: usize| match memchr(b'\n', &b[i..]) {
        Some(n) => Some(i + n + 1),
        None => eof.then_some(b.len()),
    };
    loop {
        i = match (b.get(i), b.get(i + 1)) {
            (Some(b' ' | b'\t' | b'\r' | b'\n'), _) => i + 1,
            (Some(b'#'), _) | (Some(b'-'), Some(b'-')) => line(i)?,
            (Some(b'/'), Some(b'*')) => match memmem::find(&b[i + 2..], b"*/") {
                Some(n) => i + n + 4,
                None => return eof.then_some(b.len()),
            },
            (Some(b'/' | b'-'), None) if !eof => return None,
            _ => return Some(i),
        };
    }
}

/// The place after the `;` that ends the statement, not counting those in strings and comments.
fn statement_end(s: &str, mut i: usize) -> Option<usize> {
    let b = s.as_bytes();
    while i < b.len() {
        match b[i] {
            b';' => return Some(i + 1),
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                loop {
                    i += memchr2(q, b'\\', &b[i..])?;
                    if b[i] == q {
                        break;
                    }
                    // A backslash means nothing in a `name`.
                    i += if q == b'`' { 1 } else { 2 };
                    if i >= b.len() {
                        return None;
                    }
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => i += memmem::find(&b[i..], b"*/")? + 1,
            b'-' if b[i..].starts_with(b"-- ") => i += memchr(b'\n', &b[i..])?,
            b'#' => i += memchr(b'\n', &b[i..])?,
            _ => {}
        }
        i += 1;
    }
    None
}

#[derive(Debug, PartialEq)]
enum Token<'a> {
    /// `` `name` `` or `"name"`.
    Quoted(String),
    Word(&'a str),
    Symbol(u8),
}

impl Token<'_> {
    fn name(&self) -> Option<String> {
        match self {
            Self::Quoted(s) => Some(s.clone()),
            Self::Word(w) => Some(w.to_string()),
            Self::Symbol(_) => None,
        }
    }

    fn is(&self, word: &str) -> bool {
        matches!(self, Self::Word(w) if w.eq_ignore_ascii_case(word))
    }
}

/// The token at `i` and the place after it. `None`: the text ends before the token does.
fn token(s: &str, i: usize) -> Option<(Token<'_>, usize)> {
    let i = skip_space(s, i, false)?;
    let b = s.as_bytes();
    let c = *b.get(i)?;
    if c == b'`' || c == b'"' {
        let mut name = String::new();
        let mut from = i + 1;
        loop {
            let end = from + memchr(c, &b[from..])?;
            name += &s[from..end];
            if b.get(end + 1) != Some(&c) {
                return Some((Token::Quoted(name), end + 1));
            }
            name.push(c as char);
            from = end + 2;
        }
    }
    let n = b[i..]
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | 0x80..))
        .count();
    if n == 0 {
        return Some((Token::Symbol(c), i + 1));
    }
    (i + n < b.len() || s.ends_with(';')).then(|| (Token::Word(&s[i..i + n]), i + n))
}

/// `name` or `database.name`.
fn table_name(s: &str, i: usize) -> Option<(Option<String>, String, usize)> {
    let (t, i) = token(s, i)?;
    let first = t.name()?;
    match token(s, i) {
        Some((Token::Symbol(b'.'), j)) => {
            let (t, k) = token(s, j)?;
            Some((Some(first), t.name()?, k))
        }
        _ => Some((None, first, i)),
    }
}

enum Header {
    /// The text ends inside it.
    More,
    /// `INSERT ... SELECT`, `INSERT ... SET`: no rows to take.
    Other,
    Values {
        db: Option<String>,
        table: String,
        columns: Option<Vec<String>>,
        /// The place after `VALUES`.
        at: usize,
    },
}

/// Reads `[IGNORE ...] [INTO] table [(columns)] VALUES`, after the word `INSERT`.
fn insert_header(s: &str, mut i: usize) -> Header {
    loop {
        match token(s, i) {
            None => return Header::More,
            Some((t, n))
                if ["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE", "INTO"]
                    .iter()
                    .any(|w| t.is(w)) =>
            {
                i = n;
            }
            Some((Token::Symbol(_), _)) => return Header::Other,
            Some(_) => break,
        }
    }
    // A name at the very end may go on (`db`.`table`).
    let Some((db, table, mut i)) = table_name(s, i) else {
        return Header::More;
    };
    let mut columns = None;
    loop {
        let Some((t, n)) = token(s, i) else {
            return Header::More;
        };
        i = n;
        if t == Token::Symbol(b'(') && columns.is_none() {
            let mut list = Vec::new();
            loop {
                match token(s, i) {
                    None => return Header::More,
                    Some((Token::Symbol(b')'), n)) => {
                        i = n;
                        break;
                    }
                    Some((Token::Symbol(b','), n)) => i = n,
                    Some((Token::Symbol(_), _)) => return Header::Other,
                    Some((t, n)) => {
                        list.push(t.name().expect("not a symbol"));
                        i = n;
                    }
                }
            }
            columns = Some(list);
        } else if t.is("VALUES") || t.is("VALUE") {
            return Header::Values {
                db,
                table,
                columns: columns.filter(|c| !c.is_empty()),
                at: i,
            };
        } else {
            return Header::Other;
        }
    }
}

/// Reads `TABLE [IF NOT EXISTS] name (columns and keys) options;`, after the word `CREATE`.
type Created = (Option<String>, String, Vec<(Column, MysqlColumn)>);

fn create_table(s: &str, all_text: bool) -> Option<Created> {
    let mut i = 0;
    loop {
        let (t, n) = token(s, i)?;
        i = n;
        if t.is("TABLE") {
            break;
        }
        if !(t.is("TEMPORARY") || t.is("OR") || t.is("REPLACE")) {
            return None;
        }
    }
    while let Some((t, n)) = token(s, i)
        && (t.is("IF") || t.is("NOT") || t.is("EXISTS"))
    {
        i = n;
    }
    let (db, table, i) = table_name(s, i)?;
    let (Token::Symbol(b'('), mut i) = token(s, i)? else {
        return None;
    };
    let mut cols = Vec::new();
    loop {
        let (end, last) = item_end(s, i);
        if let Some(c) = column(&s[i..end], all_text) {
            cols.push(c);
        }
        i = end + 1;
        if last {
            break;
        }
    }
    (!cols.is_empty()).then_some((db, table, cols))
}

/// The end of a comma-separated item of a parenthesized list, and whether it is the last.
fn item_end(s: &str, mut i: usize) -> (usize, bool) {
    let b = s.as_bytes();
    let mut depth = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += if b[i] == b'\\' && q != b'`' { 2 } else { 1 };
                }
            }
            b'(' => depth += 1,
            b')' if depth == 0 => return (i, true),
            b')' => depth -= 1,
            b',' if depth == 0 => return (i, false),
            _ => {}
        }
        i += 1;
    }
    (s.len(), true)
}

/// A column definition; `None` for keys and constraints.
fn column(def: &str, all_text: bool) -> Option<(Column, MysqlColumn)> {
    let def = format!("{} ", def.trim());
    let (name, i) = token(&def, 0)?;
    const KEYS: [&str; 11] = [
        "PRIMARY",
        "KEY",
        "UNIQUE",
        "INDEX",
        "CONSTRAINT",
        "FULLTEXT",
        "SPATIAL",
        "FOREIGN",
        "CHECK",
        "PERIOD",
        "VECTOR",
    ];
    if KEYS.iter().any(|k| name.is(k)) {
        return None;
    }
    let name = name.name()?;
    let (ty, i) = token(&def, i)?;
    let ty = ty.name()?;
    let (declared_type, attributes) = declared_type(&ty, &def[i..]);
    let declared = MysqlColumn {
        name: name.clone(),
        declared_type: Some(declared_type),
        nullable: Some(!is_not_null(attributes)),
    };
    let ty = ty.to_ascii_uppercase();
    let rest = def[i..].trim_start();
    let args: Vec<u32> = rest
        .strip_prefix('(')
        .and_then(|r| r.split_once(')'))
        .map(|(a, _)| a.split(',').filter_map(|n| n.trim().parse().ok()).collect())
        .unwrap_or_default();
    // The words right after the type, e.g. `unsigned zerofill`.
    let after = rest.split_once(')').map_or(rest, |(_, r)| r);
    let mut words = after
        .split_whitespace()
        .take(2)
        .map(str::to_ascii_uppercase);
    let (w1, w2) = (words.next(), words.next());
    let has = |w: &str| w1.as_deref() == Some(w) || w2.as_deref() == Some(w);
    let zerofill = has("ZEROFILL");
    let t = match ty.as_str() {
        _ if all_text => ColType::Utf8,
        // The zeros in front are part of the value.
        _ if zerofill => ColType::Utf8,
        "BIGINT" if has("UNSIGNED") => ColType::UInt64,
        "SERIAL" => ColType::UInt64,
        "BIT" if args.first().is_some_and(|n| *n > 63) => ColType::UInt64,
        "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "INTEGER" | "BIGINT" | "YEAR" | "BOOL"
        | "BOOLEAN" | "INT1" | "INT2" | "INT3" | "INT4" | "INT8" | "BIT" => ColType::Int64,
        "FLOAT" | "DOUBLE" | "REAL" => ColType::Float64,
        // Up to 15 digits a double holds the exact value; more stay text.
        "DECIMAL" | "NUMERIC" | "DEC" | "FIXED" if args.first().is_none_or(|p| *p <= 15) => {
            ColType::Float64
        }
        "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB" | "GEOMETRY"
        | "POINT" | "LINESTRING" | "POLYGON" | "MULTIPOINT" | "MULTILINESTRING"
        | "MULTIPOLYGON" | "GEOMETRYCOLLECTION" => ColType::Binary,
        _ => ColType::Utf8,
    };
    let column = Column {
        name,
        ty: t,
        bit: ty == "BIT",
    };
    Some((column, declared))
}

/// The whole type as written, e.g. `int(11) unsigned`, and the attributes after it. `rest` is
/// what follows its first word.
fn declared_type<'a>(first: &str, mut rest: &'a str) -> (String, &'a str) {
    let mut ty = first.to_string();
    loop {
        rest = rest.trim_start();
        if rest.starts_with('(') {
            let mut end = 1;
            loop {
                let (e, last) = item_end(rest, end);
                end = (e + 1).min(rest.len());
                if last {
                    break;
                }
            }
            ty += &rest[..end];
            rest = &rest[end..];
            continue;
        }
        let n = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        const PARTS: [&str; 5] = ["UNSIGNED", "SIGNED", "ZEROFILL", "PRECISION", "VARYING"];
        if !PARTS.iter().any(|p| rest[..n].eq_ignore_ascii_case(p)) {
            return (ty, rest);
        }
        ty.push(' ');
        ty += &rest[..n];
        rest = &rest[n..];
    }
}

/// Do the attributes of a column say `NOT NULL` or `PRIMARY KEY`? Words in strings (`COMMENT
/// 'not null'`) and in parentheses don't count.
fn is_not_null(attributes: &str) -> bool {
    let (mut plain, mut depth, mut quote, mut escaped) = (String::new(), 0, None, false);
    for c in attributes.chars() {
        match (quote, c) {
            (Some(_), _) if escaped => escaped = false,
            (Some(q), '\\') if q != '`' => escaped = true,
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => {
                quote = Some(c);
                plain.push(' ');
            }
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                plain.push(' ');
            }
            (None, _) if depth == 0 => plain.push(c.to_ascii_uppercase()),
            (None, _) => {}
        }
    }
    let words: Vec<&str> = plain.split_whitespace().collect();
    words
        .windows(2)
        .any(|w| w == ["NOT", "NULL"] || w == ["PRIMARY", "KEY"])
}

// ------------------------------------------------------------------------------- values

#[derive(Debug, Clone, PartialEq)]
enum Value<'a> {
    Null,
    /// A quoted string.
    Str(Cow<'a, str>),
    /// Anything unquoted: a number, `TRUE`, or an expression, as written.
    Bare(&'a str),
    /// `0xFF`, `x'FF'`, `b'101'`.
    Bytes(Vec<u8>),
}

/// Reads the tuple at `i` (at its `(`) into `out`; returns the place after it, or `None` if
/// it is cut off.
fn values<'a>(s: &'a str, i: usize, out: &mut Vec<Value<'a>>) -> Option<usize> {
    let b = s.as_bytes();
    out.clear();
    let mut i = i + 1;
    loop {
        while b.get(i)?.is_ascii_whitespace() {
            i += 1;
        }
        if b[i] == b')' && out.is_empty() {
            return Some(i + 1);
        }
        let start = i;
        let (mut v, mut end) = value(s, i)?;
        while b.get(end)?.is_ascii_whitespace() {
            end += 1;
        }
        if !matches!(b[end], b',' | b')') {
            // Something follows the literal: an expression, kept as it is written.
            end = item_end(s, start).0;
            b.get(end)?;
            v = Value::Bare(s[start..end].trim_end());
        }
        out.push(v);
        i = end + 1;
        if b[end] == b')' {
            return Some(i);
        }
    }
}

fn value(s: &str, i: usize) -> Option<(Value<'_>, usize)> {
    let b = s.as_bytes();
    let at = |k: usize| b.get(i + k).copied();
    match (at(0)?, at(1)) {
        (b'\'' | b'"', _) => string(s, i).map(|(v, n)| (Value::Str(v), n)),
        (b'0', Some(b'x' | b'X')) => {
            let n = b[i + 2..]
                .iter()
                .take_while(|c| c.is_ascii_hexdigit())
                .count();
            Some((Value::Bytes(hex(&b[i + 2..i + 2 + n])), i + 2 + n))
        }
        (b'0', Some(b'b')) => {
            let n = b[i + 2..]
                .iter()
                .take_while(|c| matches!(c, b'0' | b'1'))
                .count();
            Some((Value::Bytes(bits(&b[i + 2..i + 2 + n])), i + 2 + n))
        }
        (c @ (b'x' | b'X' | b'b' | b'B' | b'n' | b'N'), Some(b'\'')) => {
            let (v, n) = string(s, i + 1)?;
            let v = match c {
                b'x' | b'X' => Value::Bytes(hex(v.as_bytes())),
                b'b' | b'B' => Value::Bytes(bits(v.as_bytes())),
                _ => Value::Str(v),
            };
            Some((v, n))
        }
        // _utf8mb4 'text', _binary 'bytes', _binary 0xFF
        (b'_', _) => {
            let mut j = i + b[i..]
                .iter()
                .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
                .count();
            while b.get(j)?.is_ascii_whitespace() {
                j += 1;
            }
            if b[j] == b'_' { None } else { value(s, j) }
        }
        _ => {
            let n = b[i..]
                .iter()
                .position(|c| matches!(c, b',' | b')' | b'(' | b'\'' | b'"'))?;
            let raw = s[i..i + n].trim_end();
            let v = if raw.eq_ignore_ascii_case("NULL") {
                Value::Null
            } else {
                Value::Bare(raw)
            };
            Some((v, i + n))
        }
    }
}

/// The string literal at `i`, with its escapes decoded.
fn string(s: &str, i: usize) -> Option<(Cow<'_, str>, usize)> {
    let b = s.as_bytes();
    let q = b[i];
    let mut from = i + 1;
    let mut out = String::new();
    loop {
        let end = from + memchr2(q, b'\\', &b[from..])?;
        if b[end] == q && b.get(end + 1) != Some(&q) {
            let last = &s[from..end];
            return Some(if out.is_empty() {
                (Cow::Borrowed(last), end + 1)
            } else {
                (Cow::Owned(out + last), end + 1)
            });
        }
        out += &s[from..end];
        if b[end] == q {
            out.push(q as char);
            from = end + 2;
            continue;
        }
        let c = s[end + 1..].chars().next()?;
        match c {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            'b' => out.push('\u{8}'),
            'Z' => out.push('\u{1a}'),
            // For LIKE patterns: MySQL keeps the backslash.
            '%' | '_' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
        from = end + 1 + c.len_utf8();
    }
}

/// Hex digits as bytes; an odd one out stands alone at the front.
fn hex(digits: &[u8]) -> Vec<u8> {
    let d = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
    let (first, rest) = digits.split_at(digits.len() % 2);
    first
        .iter()
        .map(|c| d(*c))
        .chain(
            rest.as_chunks::<2>()
                .0
                .iter()
                .map(|p| d(p[0]) << 4 | d(p[1])),
        )
        .collect()
}

fn bits(digits: &[u8]) -> Vec<u8> {
    digits
        .rchunks(8)
        .rev()
        .map(|c| c.iter().fold(0, |n, d| n << 1 | u8::from(*d == b'1')))
        .collect()
}

/// Bytes as a big-endian number, as MySQL reads them.
fn number(b: &[u8]) -> Option<u64> {
    let zeros = b.iter().take_while(|x| **x == 0).count();
    let b = &b[zeros..];
    (b.len() <= 8).then(|| b.iter().fold(0, |n, x| n << 8 | u64::from(*x)))
}

fn bytes_text(b: Vec<u8>) -> String {
    String::from_utf8(b).unwrap_or_else(|e| {
        e.as_bytes().iter().fold("\\x".to_string(), |mut s, x| {
            s += &format!("{x:02x}");
            s
        })
    })
}

/// A value for a column; `None` if it doesn't fit.
fn cell<'a>(v: Value<'a>, c: &Column) -> Option<Cell<'a>> {
    let as_number = |v: &Value<'_>| -> Option<u64> {
        match v {
            Value::Bytes(b) => number(b),
            Value::Str(s) if c.bit => number(s.as_bytes()),
            Value::Bare(b) if b.eq_ignore_ascii_case("TRUE") => Some(1),
            Value::Bare(b) if b.eq_ignore_ascii_case("FALSE") => Some(0),
            _ => None,
        }
    };
    let text = |v: &Value<'a>| match v {
        Value::Str(s) => s.trim().to_string(),
        Value::Bare(b) => b.to_string(),
        _ => String::new(),
    };
    Some(match (v, c.ty) {
        (Value::Null, _) => Cell::Null,
        (Value::Str(s), ColType::Utf8) => Cell::Str(s),
        (Value::Bare(b), ColType::Utf8) => Cell::Str(Cow::Borrowed(b)),
        (Value::Bytes(b), ColType::Utf8) => Cell::Str(Cow::Owned(bytes_text(b))),
        (Value::Bytes(b), ColType::Binary) => Cell::Bytes(Cow::Owned(b)),
        (Value::Str(s), ColType::Binary) => Cell::Bytes(match s {
            Cow::Borrowed(s) => Cow::Borrowed(s.as_bytes()),
            Cow::Owned(s) => Cow::Owned(s.into_bytes()),
        }),
        (Value::Bare(b), ColType::Binary) => Cell::Bytes(Cow::Borrowed(b.as_bytes())),
        (v, ColType::Int64) => Cell::Int(match as_number(&v) {
            Some(n) => i64::try_from(n).ok()?,
            None => text(&v).parse().ok()?,
        }),
        (v, ColType::UInt64) => Cell::UInt(match as_number(&v) {
            Some(n) => n,
            None => text(&v).parse().ok()?,
        }),
        (v, ColType::Float64) => Cell::Float(match as_number(&v) {
            Some(n) => n as f64,
            None => text(&v).parse().ok().filter(|f: &f64| f.is_finite())?,
        }),
        (_, ColType::Bool) => return None,
    })
}

/// Names and types for a table without `CREATE TABLE`, from its first tuples.
fn infer(
    cols: &mut Vec<Column>,
    acc: &Acc,
    names: &[String],
    limit: usize,
    all_text: bool,
    nulls: &[String],
) {
    #[derive(Default, Clone)]
    struct Kinds {
        text: bool,
        int: bool,
        float: bool,
        bytes: bool,
    }
    let mut kinds: Vec<Kinds> = vec![Kinds::default(); cols.len()];
    let mut row = Vec::new();
    let mut seen = 0;
    each_tuple(acc.text.as_str(), &acc.runs, &mut row, |t| {
        let Tuple::Whole(row, _) = t.tuple else {
            return true;
        };
        if cols.is_empty() {
            let given = names.len() == row.len();
            *cols = (0..row.len())
                .map(|i| Column {
                    name: if given {
                        names[i].trim().to_string()
                    } else {
                        format!("col_{}", i + 1)
                    },
                    ty: ColType::Utf8,
                    bit: false,
                })
                .collect();
            kinds = vec![Kinds::default(); cols.len()];
        }
        if t.run.map.is_some() || row.len() != cols.len() {
            return true;
        }
        for (k, v) in kinds.iter_mut().zip(row.iter()) {
            match v {
                Value::Null => {}
                Value::Str(s) if nulls.iter().any(|n| n == s) => {}
                Value::Str(_) => k.text = true,
                Value::Bytes(_) => k.bytes = true,
                Value::Bare(b) if b.parse::<i64>().is_ok() => k.int = true,
                Value::Bare(b)
                    if b.starts_with(|c: char| c.is_ascii_digit() || "-.".contains(c))
                        && b.contains(['.', 'e', 'E'])
                        && b.parse::<f64>().is_ok_and(f64::is_finite) =>
                {
                    k.float = true;
                }
                Value::Bare(_) => k.text = true,
            }
        }
        seen += 1;
        seen < limit
    });
    for (c, k) in cols.iter_mut().zip(kinds) {
        c.ty = match (k.text, k.bytes, k.int, k.float) {
            _ if all_text => ColType::Utf8,
            (false, true, false, false) => ColType::Binary,
            (false, false, true, false) => ColType::Int64,
            (false, false, _, true) => ColType::Float64,
            _ => ColType::Utf8,
        };
    }
}

enum Tuple<'t, 'a> {
    /// Its values and its text.
    Whole(&'t mut Vec<Value<'a>>, &'a str),
    /// The rest of the text, where the dump is cut off.
    CutOff(&'a str),
}

struct Found<'t, 'a> {
    run: &'t Run,
    line: u64,
    tuple: Tuple<'t, 'a>,
}

/// Calls `f` for each tuple until it returns `false`.
fn each_tuple<'a>(
    text: &'a str,
    runs: &[Run],
    row: &mut Vec<Value<'a>>,
    mut f: impl FnMut(Found<'_, 'a>) -> bool,
) {
    for (k, run) in runs.iter().enumerate() {
        let end = runs.get(k + 1).map_or(text.len(), |r| r.at);
        let s = &text[run.at..end];
        let (mut i, mut line, mut counted) = (0, run.line, 0);
        while let Some(n) = memchr(b'(', &s.as_bytes()[i..]) {
            let start = i + n;
            line += memchr_iter(b'\n', &s.as_bytes()[counted..start]).count() as u64;
            counted = start;
            let next = values(s, start, row);
            let tuple = match next {
                Some(e) => Tuple::Whole(row, &s[start..e]),
                None => Tuple::CutOff(&s[start..]),
            };
            if !f(Found { run, line, tuple }) {
                return;
            }
            match next {
                Some(e) => i = e,
                None => break,
            }
        }
    }
}

struct Parsed {
    seq: u64,
    def: Arc<TableDef>,
    batch: RecordBatch,
    keys: Vec<u64>,
    /// File, line, reason and text of each bad tuple.
    rejects: Vec<(usize, u64, String, String)>,
    secs: f64,
}

fn parse(seq: u64, b: &Block, nulls: &[String]) -> Parsed {
    let t = Instant::now();
    let def = b.def.clone();
    let mut rows = Rows::new(def.schema.clone(), b.text.len() / 64 + 16);
    let mut rejects = Vec::new();
    let mut keys = Vec::new();
    let mut row = Vec::new();
    each_tuple(&b.text, &b.runs, &mut row, |t| {
        let mut bad = |reason: String, raw: &str| {
            rejects.push((t.run.file, t.line, reason, raw.replace(['\r', '\n'], " ")));
            true
        };
        let (row, raw) = match t.tuple {
            Tuple::Whole(r, raw) => (r, raw),
            Tuple::CutOff(raw) => return bad("the dump is cut off here".into(), raw),
        };
        let map = match t.run.map.as_deref() {
            None => None,
            Some(Ok(m)) => Some(m),
            Some(Err(e)) => return bad(e.clone(), raw),
        };
        let expected = map.map_or(def.cols.len(), |m| m[def.cols.len()].unwrap_or(0));
        if row.len() != expected {
            return bad(format!("{} values, expected {expected}", row.len()), raw);
        }
        let mut cells = Vec::with_capacity(def.cols.len());
        for (i, c) in def.cols.iter().enumerate() {
            let v = match map.map_or(Some(i), |m| m[i]) {
                Some(k) => std::mem::replace(&mut row[k], Value::Null),
                None => Value::Null,
            };
            let v = match v {
                Value::Str(s) if nulls.iter().any(|n| *n == s) => Value::Null,
                v => v,
            };
            match cell(v, c) {
                Some(c) => cells.push(c),
                None => {
                    return bad(
                        format!(
                            "column {}: the value is not {} (--all-text keeps every value)",
                            c.name,
                            c.ty.arrow()
                        ),
                        raw,
                    );
                }
            }
        }
        rows.push(&cells);
        keys.push(t.line);
        true
    });
    Parsed {
        seq,
        def,
        batch: rows.finish(),
        keys,
        rejects,
        secs: t.elapsed().as_secs_f64(),
    }
}

// ------------------------------------------------------------------------------- running

/// Gives each table its output file.
struct Files<'j> {
    job: &'j MysqlJob,
    partitioned: bool,
    taken: HashSet<String>,
}

impl Files<'_> {
    fn path(&mut self, label: &str) -> Result<PathBuf> {
        let path = match &self.job.target {
            MysqlTarget::File(f) => f.clone(),
            MysqlTarget::Folder(d) => {
                // `Users` and `users` are two tables, but one file on Windows and macOS.
                let name = safe_file_name(label);
                let mut unique = name.clone();
                let mut n = 2;
                while !self.taken.insert(unique.to_lowercase()) {
                    unique = format!("{name}_{n}");
                    n += 1;
                }
                d.join(format!("{unique}.parquet"))
            }
        };
        let first = if self.partitioned {
            super::part_name(&path, 0)
        } else {
            path.clone()
        };
        if first.exists() && !self.job.force {
            return Err(Error::Invalid {
                path: first,
                reason: "exists; add --force to overwrite it".into(),
            });
        }
        if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(d).map_err(|e| Error::io(d, e))?;
        }
        Ok(path)
    }
}

/// Converts the tables of `job`, and returns a summary of each. Read and parse times are those
/// of the whole run. An interrupted run can't be resumed.
pub fn run_mysql(
    job: &MysqlJob,
    opts: &ConvertOptions,
    progress: &mut dyn FnMut(Progress),
) -> Result<Vec<Summary>> {
    let started = Instant::now();
    let workers = opts.workers.max(1);
    let in_flight = 2 * workers + 2;
    let bytes_total: u64 = job.inputs.iter().map(|i| compress::stat(&i.path).0).sum();
    let counter = Arc::new(AtomicU64::new(0));
    let (token_tx, token_rx) = bounded::<()>(in_flight);
    for _ in 0..in_flight {
        token_tx.send(()).expect("room for every token");
    }
    let (block_tx, block_rx) = bounded::<(u64, Block)>(in_flight);
    let mut files = Files {
        job,
        partitioned: opts.partitions != super::Partitions::default(),
        taken: HashSet::new(),
    };
    let create = |files: &mut Files<'_>, d: &TableDef| -> Result<(PathBuf, Output)> {
        let path = files.path(&d.label)?;
        let out = Output::new(
            &path,
            d.schema.clone(),
            opts.codec,
            opts.row_group_rows,
            vec![
                ("sheen.source".into(), "mysql".into()),
                ("sheen.table".into(), d.label.clone()),
            ],
            Some(opts.partitions),
            None,
            None,
            None,
        )?;
        Ok((path, out))
    };

    std::thread::scope(|scope| {
        let reader = {
            let counter = counter.clone();
            scope.spawn(move || -> Result<_> {
                let mut sp = Splitter::new(job, opts, false);
                let mut seq = 0;
                let stats = read(&mut sp, &counter, |b| {
                    let ok = token_rx.recv().is_ok() && block_tx.send((seq, b)).is_ok();
                    seq += 1;
                    ok
                })?;
                drop(block_tx);
                // Tables without rows still get a file, if their columns are known.
                let none = Acc::default();
                let mut defs: Vec<Arc<TableDef>> = Vec::new();
                for i in 0..sp.tables.len() {
                    if sp.tables[i].wanted && !sp.tables[i].cols.is_empty() {
                        defs.push(sp.def(i, &none));
                    }
                }
                let labels: Vec<String> = sp.tables.iter().map(|t| t.label.clone()).collect();
                Ok((stats, defs, labels))
            })
        };
        let (res_tx, res_rx) = unbounded::<Parsed>();
        for _ in 0..workers {
            let (block_rx, res_tx) = (block_rx.clone(), res_tx.clone());
            scope.spawn(move || {
                for (seq, b) in block_rx {
                    if res_tx.send(parse(seq, &b, &opts.nulls)).is_err() {
                        return;
                    }
                }
            });
        }
        drop((block_rx, res_tx));

        let mut outs: BTreeMap<usize, (Arc<TableDef>, PathBuf, Output)> = BTreeMap::new();
        let mut pending: BTreeMap<u64, Parsed> = BTreeMap::new();
        let mut next = 0;
        let (mut parse_secs, mut write_secs) = (0.0, 0.0);
        let mut done = (0u64, 0u64);
        let mut last_tick = Instant::now();
        let mut write = || -> Result<()> {
            loop {
                match res_rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(p) => {
                        pending.insert(p.seq, p);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
                while let Some(p) = pending.remove(&next) {
                    let t = Instant::now();
                    let out = match outs.entry(p.def.index) {
                        Entry::Occupied(e) => &mut e.into_mut().2,
                        Entry::Vacant(e) => {
                            let (path, out) = create(&mut files, &p.def)?;
                            &mut e.insert((p.def.clone(), path, out)).2
                        }
                    };
                    let rejects: Vec<Reject> = p
                        .rejects
                        .into_iter()
                        .map(|(file, line, reason, raw)| Reject {
                            key: line,
                            at: if job.inputs.len() > 1 {
                                format!("{}:{line}", file_name(&job.inputs[file].path))
                            } else {
                                line.to_string()
                            },
                            reason,
                            raw,
                        })
                        .collect();
                    out.push(0, &p.batch, &p.keys, u64::MAX, &rejects)?;
                    done.0 += p.batch.num_rows() as u64;
                    done.1 += rejects.len() as u64;
                    write_secs += t.elapsed().as_secs_f64();
                    parse_secs += p.secs;
                    next += 1;
                    let _ = token_tx.send(());
                }
                if last_tick.elapsed() >= Duration::from_millis(250) {
                    last_tick = Instant::now();
                    progress(Progress {
                        bytes_read: counter.load(Ordering::Relaxed),
                        bytes_total,
                        rows: done.0,
                        rows_total: None,
                        rejects: done.1,
                    });
                }
            }
        };
        let written = write();
        // On an error, stop the reader: it waits for tokens that no longer come.
        drop(token_tx);
        drop(res_rx);
        let read = reader.join().expect("reader thread panicked");
        written?;
        let ((replacements, read_secs), defs, labels) = read?;
        for d in defs {
            if let Entry::Vacant(e) = outs.entry(d.index) {
                let (path, out) = create(&mut files, &d)?;
                e.insert((d, path, out));
            }
        }
        let missing: Vec<&str> = job
            .tables
            .iter()
            .filter(|t| {
                !labels.iter().any(|l| {
                    same_name(l, t)
                        || l.rsplit_once('.').is_some_and(|(_, n)| same_name(n, t))
                        || t.rsplit_once('.').is_some_and(|(_, n)| same_name(n, l))
                })
            })
            .map(String::as_str)
            .collect();
        if !missing.is_empty() || outs.is_empty() {
            let reason = if labels.is_empty() {
                "no tables found: not a MySQL dump?".to_string()
            } else {
                format!(
                    "no table {}; the dump has {}",
                    missing.join(", "),
                    labels.join(", ")
                )
            };
            return Err(Error::Invalid {
                path: job.inputs[0].path.clone(),
                reason,
            });
        }
        let t = Instant::now();
        let mut summaries = Vec::new();
        for (def, path, out) in outs.into_values() {
            let (rows, rejects) = (out.rows, out.rejects.count);
            let (files, rejects_file) = out.finish()?;
            summaries.push(Summary {
                output: path,
                files,
                resumed_rows: None,
                rejects_file,
                rows,
                columns: def.cols.len(),
                schema: def
                    .cols
                    .iter()
                    .map(|c| (c.name.clone(), c.ty.arrow().to_string()))
                    .collect(),
                rejects,
                repeated_headers: 0,
                comments: 0,
                extra_values: 0,
                error_cells: 0,
                replacements: 0,
                forced_cuts: 0,
                bytes_read: counter.load(Ordering::Relaxed),
                timings: Timings::default(),
            });
        }
        write_secs += t.elapsed().as_secs_f64();
        // Which table a bad byte was in isn't known: the last summary carries the count.
        if let Some(s) = summaries.last_mut() {
            s.replacements = replacements;
        }
        for s in &mut summaries {
            s.timings = Timings {
                read: read_secs,
                parse: parse_secs,
                write: write_secs,
                total: started.elapsed().as_secs_f64(),
            };
        }
        Ok(summaries)
    })
}

fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(
        || p.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// The tables of a dump with their row counts. Reads all of it.
pub fn list_mysql_tables(input: &TextInput) -> Result<Vec<TableInfo>> {
    scan(input, infos)
}

/// The tables of a dump with their row counts and declared columns. Reads all of it.
pub fn mysql_schema(input: &TextInput) -> Result<Vec<MysqlTable>> {
    scan(input, |sp| {
        sp.tables
            .iter()
            .map(|t| MysqlTable {
                name: t.label.clone(),
                rows: t.rows,
                columns: if t.declared {
                    t.declaration.clone()
                } else {
                    // Named by an INSERT.
                    t.cols
                        .iter()
                        .map(|c| MysqlColumn {
                            name: c.name.clone(),
                            declared_type: None,
                            nullable: None,
                        })
                        .collect()
                },
            })
            .collect()
    })
}

/// Reads a whole dump without keeping its rows, then takes what `f` wants.
fn scan<T>(input: &TextInput, f: impl FnOnce(&Splitter<'_>) -> T) -> Result<T> {
    let job = MysqlJob {
        inputs: vec![input.clone()],
        target: MysqlTarget::Folder(PathBuf::new()),
        tables: Vec::new(),
        names: Vec::new(),
        force: false,
    };
    let mut sp = Splitter::new(&job, &ConvertOptions::default(), true);
    read(&mut sp, &Arc::default(), |_| true)?;
    Ok(f(&sp))
}

/// The tables that show up in `head`, the start of a dump, with their column counts (0: not
/// known) and the rows seen so far.
pub fn mysql_tables_in(head: &str) -> Vec<TableInfo> {
    let job = MysqlJob {
        inputs: vec![TextInput {
            path: PathBuf::new(),
            encoding: sheen_core::encoding::TextEncoding::Utf8,
            skip_lines: 0,
        }],
        target: MysqlTarget::Folder(PathBuf::new()),
        tables: Vec::new(),
        names: Vec::new(),
        force: false,
    };
    let mut sp = Splitter::new(&job, &ConvertOptions::default(), true);
    sp.text.push_str(head);
    // An error can only come from later parts of a dump; what was found still holds.
    let _ = sp.advance(false);
    infos(&sp)
}

fn infos(sp: &Splitter<'_>) -> Vec<TableInfo> {
    sp.tables
        .iter()
        .map(|t| TableInfo {
            name: t.label.clone(),
            kind: "table".into(),
            rows: t.rows,
            columns: t.cols.len(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> MysqlJob {
        MysqlJob {
            inputs: vec![TextInput {
                path: "x.sql".into(),
                encoding: sheen_core::encoding::TextEncoding::Utf8,
                skip_lines: 0,
            }],
            target: MysqlTarget::Folder(PathBuf::new()),
            tables: vec![],
            names: vec![],
            force: false,
        }
    }

    /// Splits `sql` in pieces of `step` characters and shows what comes out of each table.
    fn split(sql: &str, step: usize, block_size: usize) -> Vec<String> {
        let job = job();
        let opts = ConvertOptions {
            block_size,
            ..Default::default()
        };
        let mut sp = Splitter::new(&job, &opts, false);
        let chars: Vec<char> = sql.chars().collect();
        for c in chars.chunks(step) {
            sp.text.extend(c);
            sp.advance(false).unwrap();
        }
        sp.advance(true).unwrap();
        sp.emit_all();
        let mut out = Vec::new();
        for b in &sp.ready {
            let p = parse(0, b, &[]);
            let mut batch = Vec::new();
            for r in 0..p.batch.num_rows() {
                let v: Vec<String> = p
                    .batch
                    .columns()
                    .iter()
                    .map(|c| arrow::util::display::array_value_to_string(c, r).unwrap())
                    .collect();
                batch.push((
                    p.keys[r],
                    format!("{}@{} {}", b.def.label, p.keys[r], v.join("|")),
                ));
            }
            for (_, line, why, _) in p.rejects {
                batch.push((line, format!("{}@{line} !{why}", b.def.label)));
            }
            batch.sort_by_key(|b| b.0);
            out.extend(batch.into_iter().map(|b| b.1));
        }
        out
    }

    const DUMP: &str = r#"-- MySQL dump 10.13; it's fine
/*!40101 SET NAMES utf8mb4 */;
CREATE TABLE `a;b` (
  `id` int(11) NOT NULL AUTO_INCREMENT COMMENT 'the; "id", (really)',
  `name` varchar(20) DEFAULT 'x,y',
  `big` bigint(20) unsigned DEFAULT NULL,
  `price` decimal(10,2) DEFAULT NULL,
  `zip` int(5) unsigned zerofill,
  `flag` bit(1) DEFAULT b'0',
  `data` blob,
  PRIMARY KEY (`id`), KEY `k` (`name`,`big`)
) ENGINE=InnoDB;
INSERT INTO `a;b` VALUES (1,'O\'Neil; (x), ''q'' \\',18446744073709551615,1.50,00042,b'1',0x6869),
(2,'два
рядки',NULL,-3,7,_binary '\0','raw');
INSERT INTO `a;b` (`NAME`,`id`) VALUES ('only',3) ON DUPLICATE KEY UPDATE `name`='(9,9)';
INSERT INTO `a;b` VALUES (4,'few'),('no',NULL,1,1,1,0,'');
DELIMITER ;;
CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN INSERT INTO `a;b` VALUES (99); END ;;
DELIMITER ;
INSERT INTO other (k, v) VALUES (-5, 'a'), (6, 'b' COLLATE utf8_bin), (7, NOW());
INSERT INTO `other` SELECT * FROM x;
"#;

    #[test]
    fn declared_types() {
        let show = |def: &str| {
            let c = column(def, false).unwrap().1;
            let nn = if c.nullable == Some(false) { " !" } else { "" };
            format!("{}: {}{nn}", c.name, c.declared_type.unwrap())
        };
        assert_eq!(
            show("`a` int(11) unsigned NOT NULL"),
            "a: int(11) unsigned !"
        );
        assert_eq!(show("a INT PRIMARY KEY"), "a: INT !");
        assert_eq!(show("`a` text"), "a: text");
        assert_eq!(
            show("`a` enum('x)','it''s, y') NOT NULL DEFAULT 'x)'"),
            "a: enum('x)','it''s, y') !"
        );
        assert_eq!(
            show("`a` decimal(10,2) DEFAULT NULL COMMENT 'it\\'s not null'"),
            "a: decimal(10,2)"
        );
        assert_eq!(
            show("a double precision AS (b is not null) VIRTUAL"),
            "a: double precision"
        );
        assert_eq!(
            show("a character varying(20) NOT  null"),
            "a: character varying(20) !"
        );
    }

    #[test]
    fn reads_a_dump_however_it_is_cut() {
        let want = [
            "a;b@13 1|O'Neil; (x), 'q' \\|18446744073709551615|1.5|00042|1|6869",
            "a;b@14 2|два\nрядки||-3.0|7|0|726177",
            "a;b@16 3|only|||||",
            "a;b@17 !2 values, expected 7",
            "a;b@17 !column id: the value is not Int64 (--all-text keeps every value)",
            "other@21 -5|a",
            "other@21 6|'b' COLLATE utf8_bin",
            "other@21 7|NOW()",
        ];
        for step in [1, 2, 3, 7, 50, 10_000] {
            assert_eq!(split(DUMP, step, 1 << 20), want, "step {step}");
            let mut small = split(DUMP, step, 1);
            small.sort();
            let mut w = want.to_vec();
            w.sort_unstable();
            assert_eq!(small, w, "small blocks, step {step}");
        }
    }

    #[test]
    fn a_cut_off_dump_keeps_the_whole_rows() {
        let sql = "INSERT INTO `t` VALUES (1,'a'),(2,'b'),(3,'c";
        for step in [1, 100] {
            assert_eq!(
                split(sql, step, 1 << 20),
                ["t@1 1|a", "t@1 2|b", "t@1 !the dump is cut off here"]
            );
        }
        assert_eq!(split("INSERT INTO `t` VAL", 3, 9), [""; 0]);
    }

    #[test]
    fn databases() {
        let sql = "USE `one`; INSERT INTO t VALUES (1); USE two; INSERT INTO t VALUES (2);\n\
                   INSERT INTO `one`.`t` VALUES (3);";
        assert_eq!(split(sql, 5, 1 << 20), ["t@1 1", "t@2 3", "two.t@1 2"]);
    }

    #[test]
    fn escapes_and_literals() {
        let s = |x: &str| match value(x, 0).unwrap().0 {
            Value::Str(s) => s.into_owned(),
            v => panic!("{v:?}"),
        };
        assert_eq!(s(r"'a\n\t\0\Z\%\_\q\\' "), "a\n\t\0\u{1a}\\%\\_q\\");
        assert_eq!(s(r#""it's ""so"" " "#), "it's \"so\" ");
        assert_eq!(s("_utf8mb4 'є' "), "є");
        assert_eq!(value("x'0F1' ", 0).unwrap().0, Value::Bytes(vec![0, 0xf1]));
        assert_eq!(
            value("b'100000001' ", 0).unwrap().0,
            Value::Bytes(vec![1, 1])
        );
        assert_eq!(number(&[0, 1, 1]), Some(257));
        assert_eq!(bytes_text(vec![0xff, 1]), "\\xff01");
    }

    /// Any text at all: no panic, and never a tuple lost between two ways of cutting it.
    #[test]
    fn random_damage() {
        let mut seed = 7u64;
        let mut rnd = |n: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % n
        };
        let base: Vec<char> = DUMP.chars().collect();
        for _ in 0..1500 {
            let mut c = base.clone();
            for _ in 0..=rnd(4) {
                if c.is_empty() {
                    break;
                }
                let i = rnd(c.len());
                match rnd(3) {
                    0 => c[i] = ['\'', '(', ')', '\\', ';', '`', '/', '*', '-', ','][rnd(10)],
                    1 => {
                        c.remove(i);
                    }
                    _ => c.truncate(i.max(1)),
                }
            }
            let s: String = c.into_iter().collect();
            let run =
                |step| std::panic::catch_unwind(|| split(&s, step, 1 << 20)).map_err(|_| s.clone());
            assert_eq!(run(10_000), run(11), "{s}");
        }
    }
}
