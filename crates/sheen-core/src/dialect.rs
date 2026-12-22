//! Dialect, preamble and header detection for delimited text (`docs/PLAN.md` §3,
//! "Preamble and header detection").
//!
//! Dumps often start with junk before the header: URLs, banners, `#` comments, blank lines.
//! The rule that finds the data is field-count stability: the earliest line from which a run
//! of lines shares one field count `F ≥ 2`. Everything before it is the preamble. The first
//! line of the run is then scored as a header against the rows below it.

use std::collections::HashSet;

use serde::Serialize;

/// Delimiters tried, in tie-break order.
pub const DELIMITERS: [u8; 4] = *b"\t,;|";

const MAX_LINES: usize = 1000;
const MAX_BYTES: usize = 1 << 20;
/// Lines looked at to accept a run.
const RUN_WINDOW: usize = 40;
/// Share of those lines that may have another field count. Real dumps have rows broken over
/// two lines by an unquoted line break (`docs/test.txt`: about 10 %), so this can't be tight.
const RUN_SLACK: f64 = 0.25;

/// Overrides from the command line.
#[derive(Debug, Clone, Default)]
pub struct DialectOptions {
    /// `-d`: only this delimiter.
    pub delimiter: Option<u8>,
    /// `--skip-lines N`: exactly N lines of preamble.
    pub skip_lines: Option<u64>,
    /// `--header-line N` (1-based): the header is there.
    pub header_line: Option<u64>,
    /// `--no-header`.
    pub no_header: bool,
    /// `--comment PREFIX`: such lines are skipped anywhere.
    pub comment: Option<String>,
    /// `--preamble none`: the first line is where the data starts.
    pub no_preamble: bool,
}

/// What the lines before the data look like.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Preamble {
    /// Lines before the header (or before the first data line without a header).
    pub lines: u64,
    /// Empty or whitespace-only lines.
    pub blank: u64,
    /// Lines that are only a URL or `t.me/...` link.
    pub urls: u64,
    /// Lines starting with `#`, `//`, `--`, `;` or the `--comment` prefix.
    pub comments: u64,
    /// Lines made mostly of `-=+|[]*~_` or box-drawing characters.
    pub banner: u64,
    /// Anything else.
    pub other: u64,
}

impl Preamble {
    /// `lines 1–23: 8 URLs, banner (4), 3 blank, 8 other`, or `none`.
    pub fn describe(&self) -> String {
        if self.lines == 0 {
            return "none".into();
        }
        let range = if self.lines == 1 {
            "line 1".to_string()
        } else {
            format!("lines 1–{}", self.lines)
        };
        let mut parts = Vec::new();
        let mut add = |n: u64, one: &str, many: &str| {
            if n > 0 {
                parts.push(format!("{n} {}", if n == 1 { one } else { many }));
            }
        };
        add(self.urls, "URL", "URLs");
        add(self.banner, "banner line", "banner lines");
        add(self.comments, "comment", "comments");
        add(self.blank, "blank", "blank");
        add(self.other, "other", "other");
        format!("{range}: {}", parts.join(", "))
    }
}

/// The detected dialect of delimited text.
#[derive(Debug, Clone, Serialize)]
pub struct Dialect {
    /// Field delimiter.
    #[serde(serialize_with = "ser_delim")]
    pub delimiter: u8,
    /// Quote character.
    #[serde(serialize_with = "ser_delim")]
    pub quote: u8,
    /// Fields per row.
    pub columns: usize,
    /// The line at `header_line` is a header.
    pub header: bool,
    /// 1-based line of the header (or of the first data row when there is no header).
    pub start_line: u64,
    /// Column names: from the header, or `col_1 ... col_N`.
    pub names: Vec<String>,
    /// The lines before `start_line`.
    pub preamble: Preamble,
    /// No delimiter gives a stable field count: one column per line.
    pub single_column: bool,
    /// Sample lines (after `start_line`) with another field count.
    pub deviating: u64,
    /// Pairs of neighbouring lines whose fields add up to one row: a row broken in two by an
    /// unquoted line break inside a field.
    pub split_rows: u64,
    /// Tokens that fill much of a column and look like NULL markers (`\N`, `NULL`, ...).
    pub null_tokens: Vec<String>,
    /// Why the guess is what it is, for `analyze`.
    pub reasons: Vec<String>,
}

fn ser_delim<S: serde::Serializer>(d: &u8, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&(*d as char).to_string())
}

impl Dialect {
    /// Lines to skip before the header (the value for `--skip-lines`).
    pub fn skip_lines(&self) -> u64 {
        self.start_line - 1
    }
}

/// Name for reports: `TAB`, `comma`, `semicolon`, `pipe`, or the character.
pub fn delimiter_name(d: u8) -> String {
    match d {
        b'\t' => "TAB".into(),
        b',' => "comma".into(),
        b';' => "semicolon".into(),
        b'|' => "pipe".into(),
        _ => format!("'{}'", d as char),
    }
}

/// The delimiter as typed in a command: `'\t'`, `','`.
pub fn delimiter_arg(d: u8) -> String {
    match d {
        b'\t' => "'\\t'".into(),
        _ => format!("'{}'", d as char),
    }
}

/// Parses a `-d` value: one character, or `\t`, `tab`, `comma`, ...
pub fn parse_delimiter(s: &str) -> Option<u8> {
    match s {
        "\\t" | "\t" | "tab" | "TAB" => Some(b'\t'),
        "comma" => Some(b','),
        "semicolon" => Some(b';'),
        "pipe" => Some(b'|'),
        _ if s.len() == 1 && s.is_ascii() => Some(s.as_bytes()[0]),
        _ => None,
    }
}

/// Detects the dialect of `head` (decoded text). `complete` says whether `head` is the whole
/// file; otherwise its last line may be cut off and is ignored.
pub fn detect(head: &str, complete: bool, opts: &DialectOptions) -> Dialect {
    let lines = sample_lines(head, complete);
    let skip: Vec<bool> = lines
        .iter()
        .map(|l| is_blank(l) || opts.comment.as_deref().is_some_and(|c| l.starts_with(c)))
        .collect();
    let delims: Vec<u8> = opts.delimiter.map_or(DELIMITERS.to_vec(), |d| vec![d]);
    let mut reasons = Vec::new();

    let forced_start = if let Some(n) = opts.header_line {
        Some((n.max(1) - 1) as usize)
    } else if let Some(n) = opts.skip_lines {
        Some(n as usize)
    } else if opts.no_preamble {
        Some(0)
    } else {
        None
    };

    let found = match forced_start {
        Some(start) => {
            reasons.push(format!("data starts on line {} (given)", start + 1));
            best_at(&lines, &skip, &delims, start)
        }
        None => earliest_run(&lines, &skip, &delims),
    };

    let (delimiter, columns, start, run, single) = match found {
        Some(c) => (c.delim, c.fields, c.line, c.run, false),
        None => {
            let start = forced_start.unwrap_or_else(|| single_column_start(&lines, &skip));
            (opts.delimiter.unwrap_or(b','), 1, start, 0, true)
        }
    };
    if single {
        reasons.push("no delimiter gives a stable field count: one column per line".into());
    } else if forced_start.is_none() {
        reasons.push(format!(
            "{} {} fields from line {} on ({} of the sample lines)",
            delimiter_name(delimiter),
            columns,
            start + 1,
            run
        ));
    }

    let start = if single || forced_start.is_some() || opts.no_header {
        start
    } else {
        let back = header_above(&lines, &skip, delimiter, columns, start);
        if let Some(b) = back {
            reasons.push(format!(
                "line {} above it has as many fields and looks like the header",
                b + 1
            ));
        }
        back.unwrap_or(start)
    };

    let preamble = classify_preamble(&lines[..start.min(lines.len())], opts);
    // Records from the start on: (first line, fields).
    let recs: Vec<(usize, usize)> = if single {
        (start..lines.len())
            .filter(|&i| !skip[i])
            .map(|i| (i, 1))
            .collect()
    } else {
        record_counts(&lines, &skip, delimiter)
            .into_iter()
            .filter(|r| r.0 >= start)
            .collect()
    };
    let deviating = recs.iter().filter(|r| r.1 != columns).count() as u64;
    let split_rows = count_split_rows(&recs.iter().map(|r| r.1).collect::<Vec<_>>(), columns);
    let first = lines.get(start).copied().unwrap_or_default();
    let header_fields = split_fields(first, delimiter);
    let rows: Vec<Vec<String>> = recs
        .iter()
        .filter(|r| r.0 > start)
        .take(50)
        .map(|r| split_fields(lines[r.0], delimiter))
        .filter(|r| r.len() == columns)
        .collect();

    let header = if opts.no_header {
        false
    } else if opts.header_line.is_some() {
        true
    } else if single {
        false
    } else {
        let (score, why) = header_score(&header_fields, &rows);
        reasons.push(format!(
            "line {} {} a header (score {score}: {why})",
            start + 1,
            if score >= 2 {
                "looks like"
            } else {
                "doesn't look like"
            }
        ));
        score >= 2
    };
    let names = if header {
        unique_names(&header_fields, columns)
    } else {
        (1..=columns).map(|i| format!("col_{i}")).collect()
    };
    let data_rows: Vec<Vec<String>> = if header {
        rows
    } else {
        std::iter::once(header_fields).chain(rows).collect()
    };

    Dialect {
        delimiter,
        quote: b'"',
        columns,
        header,
        start_line: start as u64 + 1,
        names,
        preamble,
        single_column: single,
        deviating,
        split_rows,
        null_tokens: null_tokens(&data_rows),
        reasons,
    }
}

/// Junk right below the header cuts it off from the rows, and it would be skipped as part of
/// the preamble, with any rows next to it. So if the rows at `start` have no header, look for
/// it above. Two columns are not enough: a banner may well hold one delimiter.
fn header_above(
    lines: &[&str],
    skip: &[bool],
    delim: u8,
    columns: usize,
    start: usize,
) -> Option<usize> {
    if columns < 3 {
        return None;
    }
    let rows: Vec<Vec<String>> = record_counts(lines, skip, delim)
        .into_iter()
        .filter(|r| r.0 >= start && r.1 == columns)
        .take(51)
        .map(|r| split_fields(lines[r.0], delim))
        .filter(|r| r.len() == columns)
        .collect();
    let (first, rest) = rows.split_first()?;
    if header_score(first, rest).0 >= 2 {
        return None;
    }
    (0..start).find(|&i| {
        !skip[i]
            && line_kind(lines[i], None) == LineKind::Other
            && field_count(lines[i], delim) == columns
            && header_score(&split_fields(lines[i], delim), &rows).0 >= 2
    })
}

/// Neighbouring lines with `a` and `b` fields where `a + b - 1 == columns`.
fn count_split_rows(counts: &[usize], columns: usize) -> u64 {
    if columns < 3 {
        return 0;
    }
    let mut n = 0;
    let mut i = 0;
    while i + 1 < counts.len() {
        let (a, b) = (counts[i], counts[i + 1]);
        if a < columns && b < columns && a + b == columns + 1 {
            n += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    n
}

fn sample_lines(head: &str, complete: bool) -> Vec<&str> {
    let mut text = &head[..floor_char_boundary(head, MAX_BYTES)];
    let cut = text.len() < head.len() || !complete;
    if cut {
        // The last line may be cut off.
        if let Some(i) = text.rfind('\n') {
            text = &text[..=i];
        }
    }
    let mut lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if text.ends_with('\n') || text.is_empty() {
        lines.pop();
    }
    lines.truncate(MAX_LINES);
    lines
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn is_blank(l: &str) -> bool {
    l.trim().is_empty()
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    delim: u8,
    fields: usize,
    line: usize,
    run: usize,
}

/// For each delimiter, the earliest line that starts a stable run. Then the earliest of those;
/// ties go to the longer run, then more fields, then delimiter order.
fn earliest_run(lines: &[&str], skip: &[bool], delims: &[u8]) -> Option<Candidate> {
    let mut best: Option<Candidate> = None;
    for &d in delims {
        let recs = record_counts(lines, skip, d);
        let idx: Vec<usize> = recs.iter().map(|r| r.0).collect();
        let counts: Vec<usize> = recs.iter().map(|r| r.1).collect();
        for k in 0..idx.len() {
            let f = counts[k];
            if f < 2 {
                continue;
            }
            let rest = &counts[k..];
            if rest.len() < 2 {
                break;
            }
            let w = rest.len().min(RUN_WINDOW);
            let allowed = (w as f64 * RUN_SLACK).floor() as usize;
            let dev = rest[..w].iter().filter(|&&c| c != f).count();
            if dev <= allowed {
                let run = rest.iter().filter(|&&c| c == f).count();
                let c = Candidate {
                    delim: d,
                    fields: f,
                    line: idx[k],
                    run,
                };
                if best.is_none_or(|b| better(&c, &b)) {
                    best = Some(c);
                }
                break;
            }
        }
    }
    best
}

fn better(c: &Candidate, b: &Candidate) -> bool {
    (
        c.line,
        std::cmp::Reverse(c.run),
        std::cmp::Reverse(c.fields),
    ) < (
        b.line,
        std::cmp::Reverse(b.run),
        std::cmp::Reverse(b.fields),
    )
}

/// The data starts at `start` (given): pick the delimiter with the longest run from there.
fn best_at(lines: &[&str], skip: &[bool], delims: &[u8], start: usize) -> Option<Candidate> {
    let mut best: Option<Candidate> = None;
    lines.get(start)?;
    for &d in delims {
        let recs = record_counts(lines, skip, d);
        let Some(first) = recs.iter().find(|r| r.0 >= start) else {
            continue;
        };
        let f = first.1;
        if f < 2 && delims.len() > 1 {
            continue;
        }
        let run = recs.iter().filter(|r| r.0 >= start && r.1 == f).count();
        let c = Candidate {
            delim: d,
            fields: f,
            line: start,
            run,
        };
        if best.is_none_or(|b| (c.run, c.fields) > (b.run, b.fields)) {
            best = Some(c);
        }
    }
    best
}

/// Quoted fields can hold line breaks. Longer runs are taken to be a stray quote.
const MAX_RECORD_LINES: usize = 50;

/// `(first line, fields)` of each record that starts at a line not in `skip`; a record whose
/// quoted field holds a line break takes the lines that follow it.
fn record_counts(lines: &[&str], skip: &[bool], delim: u8) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if skip[i] {
            i += 1;
            continue;
        }
        let start = i;
        let (mut n, mut open) = scan(lines[i], delim, false);
        while open && i + 1 < lines.len() && i - start < MAX_RECORD_LINES {
            i += 1;
            let (m, o) = scan(lines[i], delim, true);
            n += m - 1;
            open = o;
        }
        if open {
            // It never closes: a stray quote, which takes no lines.
            i = start;
            n = scan(lines[i], delim, false).0;
        }
        out.push((start, n));
        i += 1;
    }
    out
}

/// Fields in `line`, and whether it ends inside quotes. `quoted`: it starts inside quotes
/// (a line break in a quoted field). A quote opens only at the start of a field; `""` in
/// quotes is a quote.
fn scan(line: &str, delim: u8, quoted: bool) -> (usize, bool) {
    #[derive(PartialEq)]
    enum S {
        Start,
        Field,
        Quoted,
        AfterQuote,
    }
    let mut s = if quoted { S::Quoted } else { S::Start };
    let mut n = 1;
    for &b in line.as_bytes() {
        s = match s {
            S::Quoted if b == b'"' => S::AfterQuote,
            S::Quoted => S::Quoted,
            S::Start | S::AfterQuote if b == b'"' => S::Quoted,
            _ if b == delim => {
                n += 1;
                S::Start
            }
            _ => S::Field,
        };
    }
    (n, s == S::Quoted)
}

/// One column per line: field counts can't tell junk from data, so only skip blank lines,
/// comments and banner lines at the very top.
fn single_column_start(lines: &[&str], skip: &[bool]) -> usize {
    lines
        .iter()
        .enumerate()
        .position(|(i, l)| {
            !(skip[i] || matches!(line_kind(l, None), LineKind::Comment | LineKind::Banner))
        })
        .unwrap_or(0)
}

#[derive(Debug, PartialEq, Eq)]
enum LineKind {
    Blank,
    Url,
    Comment,
    Banner,
    Other,
}

fn line_kind(l: &str, comment: Option<&str>) -> LineKind {
    let t = l.trim();
    if t.is_empty() {
        return LineKind::Blank;
    }
    if comment.is_some_and(|c| l.starts_with(c))
        || (["#", "//", "--", ";"].iter().any(|p| t.starts_with(p)) && !is_banner(t))
    {
        return LineKind::Comment;
    }
    if is_banner(t) {
        return LineKind::Banner;
    }
    let low = t.to_ascii_lowercase();
    if !t.contains(char::is_whitespace)
        && ["http://", "https://", "www.", "t.me/", "tg://"]
            .iter()
            .any(|p| low.starts_with(p))
    {
        return LineKind::Url;
    }
    LineKind::Other
}

fn is_art(c: char) -> bool {
    "-=+|[]*~_#/\\<>.:".contains(c) || ('\u{2500}'..='\u{259F}').contains(&c)
}

/// Mostly art characters, or framed by box-drawing characters (`║  BEST DUMPS  ║`).
fn is_banner(t: &str) -> bool {
    let chars: Vec<char> = t.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.len() < 3 {
        return false;
    }
    let art = chars.iter().filter(|&&c| is_art(c)).count();
    let boxed = |c: char| ('\u{2500}'..='\u{259F}').contains(&c);
    // `*** emails ***`, `=== Contacts ===`: two or more art characters at both ends.
    let framed = chars.len() >= 5
        && chars[..2].iter().all(|&c| is_art(c) && c != '.')
        && chars[chars.len() - 2..]
            .iter()
            .all(|&c| is_art(c) && c != '.');
    art as f64 >= chars.len() as f64 * 0.6
        || (boxed(chars[0]) && boxed(chars[chars.len() - 1]))
        || framed
}

fn classify_preamble(lines: &[&str], opts: &DialectOptions) -> Preamble {
    let mut p = Preamble {
        lines: lines.len() as u64,
        ..Default::default()
    };
    for l in lines {
        match line_kind(l, opts.comment.as_deref()) {
            LineKind::Blank => p.blank += 1,
            LineKind::Url => p.urls += 1,
            LineKind::Comment => p.comments += 1,
            LineKind::Banner => p.banner += 1,
            LineKind::Other => p.other += 1,
        }
    }
    p
}

/// Fields in `line`, quote-aware within the line (a quote opens only at the start of a field).
pub fn field_count(line: &str, delim: u8) -> usize {
    scan(line, delim, false).0
}

/// Splits `line` into fields (quote-aware, quotes removed, `""` → `"`, trimmed).
pub fn split_fields(line: &str, delim: u8) -> Vec<String> {
    let delim = delim as char;
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut at_start = true;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_q {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_q = false;
                }
            } else {
                cur.push(c);
            }
            continue;
        }
        if c == delim {
            out.push(std::mem::take(&mut cur).trim().to_string());
            at_start = true;
            continue;
        }
        if c == '"' && at_start && cur.trim().is_empty() {
            cur.clear();
            in_q = true;
        } else {
            cur.push(c);
        }
        at_start = false;
    }
    out.push(cur.trim().to_string());
    out
}

fn is_number(s: &str) -> bool {
    let t = s.trim().trim_start_matches(['+', '-']);
    !t.is_empty()
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == ',')
        && t.matches(['.', ',']).count() <= 1
}

fn is_date(s: &str) -> bool {
    let t = s.trim();
    let digits = t.chars().filter(char::is_ascii_digit).count();
    let seps = t.chars().filter(|c| "-./: T".contains(*c)).count();
    digits >= 6
        && seps >= 2
        && t.chars()
            .all(|c| c.is_ascii_digit() || "-./: TZ+".contains(c))
}

fn is_typed(s: &str) -> bool {
    is_number(s) || is_date(s)
}

fn looks_like_data(s: &str) -> bool {
    let t = s.trim();
    let low = t.to_ascii_lowercase();
    is_typed(t)
        || (t.contains('@') && t.contains('.') && !t.contains(' '))
        || low.starts_with("http://")
        || low.starts_with("https://")
        || (t.starts_with('+') && t[1..].chars().filter(char::is_ascii_digit).count() >= 7)
}

fn is_identifier_like(s: &str) -> bool {
    let mut cs = s.chars();
    let Some(first) = cs.next() else {
        return false;
    };
    s.chars().count() <= 64
        && (first.is_alphabetic() || first == '_')
        && s.chars()
            .all(|c| c.is_alphanumeric() || " _-.#/()".contains(c))
}

/// Scores `fields` as a header against `rows` below it. `≥ 2` means header.
/// Do `fields` look like the header of `rows`? Each row has as many fields.
pub fn looks_like_header(fields: &[String], rows: &[Vec<String>]) -> bool {
    header_score(fields, rows).0 >= 2
}

fn header_score(fields: &[String], rows: &[Vec<String>]) -> (i32, String) {
    let mut score = 0;
    let mut why = Vec::new();
    if fields.iter().all(|f| !f.is_empty()) {
        score += 1;
    } else {
        score -= 2;
        why.push("empty names");
    }
    let uniq: HashSet<String> = fields.iter().map(|f| f.to_lowercase()).collect();
    if uniq.len() == fields.len() {
        score += 1;
    } else {
        score -= 2;
        why.push("repeated names");
    }
    let data_like = fields.iter().filter(|f| looks_like_data(f)).count() as i32;
    if data_like > 0 {
        score -= (2 * data_like).min(4);
        why.push("values that look like data");
    }
    let ident = fields.iter().filter(|f| is_identifier_like(f)).count();
    if !fields.is_empty() && ident as f64 >= fields.len() as f64 * 0.8 {
        score += 1;
        why.push("names look like identifiers");
    }
    if !rows.is_empty() {
        let mut typed_cols = 0;
        let mut seen_below = 0;
        for (j, f) in fields.iter().enumerate() {
            let col: Vec<&str> = rows.iter().map(|r| r[j].as_str()).collect();
            let non_empty: Vec<&&str> = col.iter().filter(|v| !v.is_empty()).collect();
            let typed = non_empty.iter().filter(|v| is_typed(v)).count();
            if !non_empty.is_empty() && typed as f64 >= non_empty.len() as f64 * 0.8 && !is_typed(f)
            {
                typed_cols += 1;
            }
            if !f.is_empty() && col.contains(&f.as_str()) {
                seen_below += 1;
            }
        }
        if typed_cols > 0 {
            score += (2 * typed_cols).min(4);
            why.push("text above number or date columns");
        }
        if seen_below > 0 {
            score -= seen_below.min(3);
            why.push("names repeat as values below");
        }
    }
    (score, why.join(", "))
}

/// Column names from header fields: `col_N` for an empty one, `_2`, `_3`, ... for repeats.
pub fn unique_names(fields: &[String], columns: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    (0..columns)
        .map(|i| {
            let base = fields
                .get(i)
                .filter(|f| !f.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("col_{}", i + 1));
            let mut name = base.clone();
            let mut k = 2;
            while !seen.insert(name.to_lowercase()) {
                name = format!("{base}_{k}");
                k += 1;
            }
            name
        })
        .collect()
}

fn null_tokens(rows: &[Vec<String>]) -> Vec<String> {
    const TOKENS: [&str; 6] = ["\\N", "\\Z", "NULL", "null", "None", "-"];
    if rows.len() < 5 {
        return Vec::new();
    }
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut found = Vec::new();
    for t in TOKENS {
        let hit = (0..cols).any(|j| {
            let n = rows
                .iter()
                .filter(|r| r.get(j).is_some_and(|v| v == t))
                .count();
            n as f64 >= rows.len() as f64 * 0.2
        });
        if hit {
            found.push(t.to_string());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Dialect {
        detect(text, true, &DialectOptions::default())
    }

    fn rows(header: &str, n: usize, row: impl Fn(usize) -> String) -> String {
        let mut s = format!("{header}\n");
        for i in 0..n {
            s += &row(i);
            s.push('\n');
        }
        s
    }

    fn tsv_dump() -> String {
        rows("user_id\temail\tphone\tcity", 40, |i| {
            format!("{}\tu{i}@mail.test\t+38050{:07}\tKyiv", 1000 + i, i)
        })
    }

    #[test]
    fn plain_csv_with_header() {
        let t = rows("id,name,email", 30, |i| format!("{i},Name {i},n{i}@x.test"));
        let x = d(&t);
        assert_eq!(x.delimiter, b',');
        assert_eq!(x.columns, 3);
        assert!(x.header);
        assert_eq!(x.start_line, 1);
        assert_eq!(x.names, ["id", "name", "email"]);
        assert_eq!(x.preamble.lines, 0);
    }

    #[test]
    fn no_header() {
        let t = rows("1,John,j@x.test", 30, |i| {
            format!("{},N{i},n{i}@x.test", i + 2)
        });
        let x = d(&t);
        assert!(!x.header);
        assert_eq!(x.names, ["col_1", "col_2", "col_3"]);
    }

    #[test]
    fn url_list_and_banner_before_a_tab_header() {
        let mut t = String::new();
        for i in 0..8 {
            t += &format!("https://leak{i}.example/dump\n");
        }
        t += "\n╔══════════════════════╗\n║   BEST  DUMPS  2024  ║\n╚══════════════════════╝\n\n";
        t += "t.me/some_channel\n";
        t += "Downloaded from our site, have fun, share with friends\n";
        t += "#############################\n";
        let pre_lines = t.lines().count() as u64;
        t += &tsv_dump();
        let x = d(&t);
        assert_eq!(x.delimiter, b'\t');
        assert_eq!(x.columns, 4);
        assert!(x.header, "{:?}", x.reasons);
        assert_eq!(x.start_line, pre_lines + 1);
        assert_eq!(x.skip_lines(), pre_lines);
        assert_eq!(x.preamble.urls, 9);
        assert_eq!(x.preamble.banner, 4);
        assert_eq!(x.preamble.blank, 2);
        assert_eq!(x.preamble.other, 1);
        assert!(
            x.preamble
                .describe()
                .starts_with(&format!("lines 1–{pre_lines}: 9 URLs"))
        );
    }

    #[test]
    fn banner_with_the_delimiter_in_it() {
        let t = format!(
            "| site | tg | year |\n| a | b | c |\n|---|---|---|\n{}",
            tsv_dump()
        );
        let x = d(&t);
        assert_eq!(x.delimiter, b'\t');
        assert_eq!(x.start_line, 4);
    }

    #[test]
    fn comments_before_semicolon_csv() {
        let t = format!(
            "# exported 2024-01-01\n# source: test\n{}",
            rows("id;name;amount", 25, |i| format!(
                "{i};Name {i};{}.50",
                i * 10
            ))
        );
        let x = d(&t);
        assert_eq!(x.delimiter, b';');
        assert_eq!(x.start_line, 3);
        assert_eq!(x.preamble.comments, 2);
        assert!(x.header);
    }

    #[test]
    fn quoted_delimiters_dont_count() {
        let t = rows("id,comment", 30, |i| format!("{i},\"hello, world, {i}\""));
        let x = d(&t);
        assert_eq!((x.delimiter, x.columns), (b',', 2));
        assert_eq!(x.deviating, 0);
    }

    #[test]
    fn a_few_bad_rows_are_tolerated() {
        let mut t = tsv_dump();
        t = t.replacen("1005\t", "1005\tEXTRA\t", 1);
        let x = d(&t);
        assert_eq!((x.delimiter, x.columns, x.start_line), (b'\t', 4, 1));
        assert_eq!(x.deviating, 1);
    }

    #[test]
    fn rows_broken_over_two_lines() {
        // Like docs/test.txt: every ~9th row is broken in two by a line break in a field.
        let mut t = String::from("https://x.example\n\n");
        t += "a\tb\tc\td\te\tf\n";
        for i in 0..60 {
            if i % 9 == 4 {
                t += &format!("{i}\tx\n\ty\tz\tw\tv\n");
            } else {
                t += &format!("{i}\tx\ty\tz\tw\tv\n");
            }
        }
        let x = d(&t);
        assert_eq!((x.delimiter, x.columns, x.start_line), (b'\t', 6, 3));
        assert!(x.header);
        assert_eq!(x.split_rows, 7);
        assert_eq!(x.deviating, 14);
    }

    #[test]
    fn single_column() {
        let t = "# list\n\nalice@x.test\nbob@x.test\ncarol@x.test\n";
        let x = d(t);
        assert!(x.single_column);
        assert_eq!(x.columns, 1);
        assert_eq!(x.start_line, 3);
    }

    #[test]
    fn overrides() {
        let t = format!("junk line\n{}", tsv_dump());
        let x = detect(
            &t,
            true,
            &DialectOptions {
                skip_lines: Some(1),
                ..Default::default()
            },
        );
        assert_eq!((x.start_line, x.delimiter, x.header), (2, b'\t', true));
        let x = detect(
            &t,
            true,
            &DialectOptions {
                header_line: Some(2),
                no_header: false,
                ..Default::default()
            },
        );
        assert!(x.header);
        let x = detect(
            &t,
            true,
            &DialectOptions {
                no_header: true,
                ..Default::default()
            },
        );
        assert!(!x.header);
        assert_eq!(x.names[0], "col_1");
        let x = detect(
            &t,
            true,
            &DialectOptions {
                delimiter: Some(b','),
                ..Default::default()
            },
        );
        assert_eq!(x.delimiter, b',');
    }

    #[test]
    fn comment_option_skips_lines_everywhere() {
        let mut t = tsv_dump();
        t.insert_str(0, "%% header comment\n");
        t += "%% trailer\n";
        let x = detect(
            &t,
            true,
            &DialectOptions {
                comment: Some("%%".into()),
                ..Default::default()
            },
        );
        assert_eq!(x.start_line, 2);
        assert_eq!(x.deviating, 0);
    }

    #[test]
    fn cut_last_line_is_ignored() {
        let t = tsv_dump();
        let cut = &t[..t.len() - 8];
        let x = detect(cut, false, &DialectOptions::default());
        assert_eq!(x.deviating, 0);
    }

    #[test]
    fn null_markers_are_reported() {
        let t = rows("id\tnote", 30, |i| {
            format!("{i}\t{}", if i % 2 == 0 { "\\N" } else { "x" })
        });
        assert_eq!(d(&t).null_tokens, ["\\N"]);
    }

    #[test]
    fn fields() {
        assert_eq!(field_count("a,\"b,c\",d", b','), 3);
        assert_eq!(field_count("a,b\"c,d", b','), 3);
        assert_eq!(
            split_fields(" a ,\"b \"\"q\"\" c\",", b','),
            ["a", "b \"q\" c", ""]
        );
        assert_eq!(parse_delimiter("\\t"), Some(b'\t'));
        assert_eq!(parse_delimiter("ab"), None);
    }

    #[test]
    fn junk_right_below_the_header() {
        let rows = "Ivan|+0001|x\nOlha|+0002|\"y z\n".repeat(60);
        let text = format!(
            "#####\nsee a.example | b.example\n\nname|phone|note\nAnna|+0003|w\nERROR 1\n\
             two|fields\nhttps://example.com\n-----\nmore junk\n{rows}"
        );
        let d = detect(&text, true, &DialectOptions::default());
        assert_eq!((d.start_line, d.columns, d.header), (4, 3, true));
        assert_eq!(d.names, ["name", "phone", "note"]);
    }
}
