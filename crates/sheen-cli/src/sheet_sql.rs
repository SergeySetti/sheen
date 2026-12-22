//! Writes the cheat sheet: DuckDB SQL for one Parquet file and its real column names.
//!
//! Paths and column names come from files the user did not make, so they are always quoted in
//! SQL, and control characters are taken out of comments: a line break in a column name must
//! not turn the rest of the name into a statement.

use clap::ValueEnum;
use sheen_core::fmt::{bytes, thousands};
use sheen_formats::parquet_info::{Column, ParquetInfo};

use crate::cli::Section;
use crate::history::Picks;

/// DuckDB 1.5 keywords that can't be used as a column name everywhere, and a few that read
/// badly unquoted (`duckdb_keywords()`, all but the unreserved).
const RESERVED: &str = " all analyse analyze and anti any array as asc asof asymmetric at \
authorization between bigint binary bit boolean both by case cast char character check coalesce \
collate collation column columns concurrently constraint create cross date dec decimal default \
deferrable desc describe distinct do else end except exists extract false fetch float for foreign \
freeze from full generated glob group grouping grouping_id having ilike in initially inner inout \
int integer intersect interval into is isnull join key lambda lateral leading left like limit map \
name national natural nchar none not notnull null nullif numeric offset on only or order out outer \
overlaps overlay pivot pivot_longer pivot_wider placing position positional precision primary \
qualify real references returning right row select semi setof show similar smallint some struct \
substring summarize symmetric table tablesample then time timestamp to trailing treat trim true \
try_cast type union unique unpack unpivot user using value values varchar variadic verbose when \
where window with xmlattributes xmlconcat xmlelement xmlexists xmlforest xmlnamespaces xmlparse \
xmlpi xmlroot xmlserialize xmltable ";

/// An invisible separator, so a match can't span two columns.
const SEP: &str = "chr(31)";

/// Columns spelled out in the all-columns example.
const SPELLED_OUT: usize = 30;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Line {
    /// A comment, without its `-- `.
    Note(String),
    /// One statement, without its `;`, and a note after it.
    Sql(String, String),
    /// A command of the DuckDB shell.
    Dot(&'static str),
    /// A line for the terminal.
    Shell(String),
}

#[derive(Debug)]
pub(crate) struct Part {
    pub(crate) section: Section,
    pub(crate) title: String,
    pub(crate) lines: Vec<Line>,
}

impl Part {
    /// The lines of the section as text, without the title.
    pub(crate) fn body(&self) -> String {
        let mut s = String::new();
        for l in &self.lines {
            match l {
                Line::Note(n) => s += &format!("-- {}", one_line(n)),
                Line::Sql(q, n) if n.is_empty() => s += &format!("{q};"),
                Line::Sql(q, n) => s += &format!("{q};  -- {}", one_line(n)),
                Line::Dot(d) => s += d,
                Line::Shell(c) => s += c,
            }
            s.push('\n');
        }
        s
    }
}

/// The name of a section as `-s` takes it.
pub(crate) fn key(s: Section) -> String {
    s.to_possible_value()
        .expect("no skipped values")
        .get_name()
        .to_string()
}

fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub(crate) fn ident(name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain && !RESERVED.contains(&format!(" {} ", name.to_ascii_lowercase())) {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn esc(s: &str) -> String {
    s.replace('\'', "''")
}

fn lit(s: &str) -> String {
    format!("'{}'", esc(s))
}

/// A path as a literal for `read_parquet`, which takes globs: `x[1].parquet` alone would read
/// `x1.parquet`.
fn path_lit(path: &str) -> String {
    let mut s = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '[' | '*' | '?' => {
                s.push('[');
                s.push(c);
                s.push(']');
            }
            c => s.push(c),
        }
    }
    lit(&s)
}

/// The body of a LIKE pattern for `term`, and the ESCAPE clause if it needs one.
fn like(term: &str) -> (String, &'static str) {
    if term.contains(['%', '_', '\\']) {
        let t = term
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        (esc(&t), " ESCAPE '\\'")
    } else {
        (esc(term), "")
    }
}

/// `term` as a regex (RE2) that matches it literally, for use inside a SQL literal.
fn rx(term: &str) -> String {
    let mut s = String::with_capacity(term.len());
    for c in term.chars() {
        if ".^$|?*+()[]{}\\".contains(c) {
            s.push('\\');
        }
        s.push(c);
    }
    esc(&s)
}

fn as_text(c: &Column) -> String {
    if c.is_text() {
        ident(&c.name)
    } else {
        format!("{}::VARCHAR", ident(&c.name))
    }
}

fn is_nested(c: &Column) -> bool {
    c.type_name.ends_with(']')
        || c.type_name.starts_with("STRUCT(")
        || c.type_name.starts_with("MAP(")
}

/// A piece of a column name to show matching by name with: `customer_id` → `customer`.
/// Letters and digits only, so it needs no escaping. `None` for a name of symbols.
fn fragment(name: &str) -> Option<String> {
    let parts = || {
        name.split(|c: char| !c.is_alphanumeric())
            .filter(|p| !p.is_empty())
    };
    parts()
        .find(|p| p.chars().count() >= 3)
        .or_else(|| parts().next())
        .map(str::to_lowercase)
}

/// The main column (the first text column, else the first) and up to three for the
/// several-columns examples.
pub(crate) fn default_columns(info: &ParquetInfo) -> (String, Vec<String>) {
    let mut names: Vec<String> = info
        .columns
        .iter()
        .filter(|c| c.is_text())
        .map(|c| c.name.clone())
        .collect();
    if names.is_empty() {
        names = info.columns.iter().map(|c| c.name.clone()).collect();
    }
    names.truncate(3);
    (names.first().cloned().unwrap_or_default(), names)
}

/// The comment lines at the top. No date, so the same file gives the same sheet.
pub(crate) fn header(path: &str, name: &str, info: &ParquetInfo) -> String {
    let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    let mut facts = vec![
        format!("{} rows", thousands(info.num_rows.max(0) as u64)),
        count(info.columns.len(), "column"),
        count(info.row_groups, "row group"),
        bytes(info.size_bytes),
    ];
    if let Some(w) = &info.created_by {
        facts.push(format!("written by {w}"));
    }
    format!(
        "-- sheen sheet · {}\n-- {}\n-- {}\n",
        one_line(name),
        one_line(path),
        one_line(&facts.join(" · "))
    )
}

/// The statement that names the file `t`; every query needs it.
pub(crate) fn view(path: &str) -> String {
    format!(
        "CREATE OR REPLACE VIEW t AS SELECT * FROM read_parquet({})",
        path_lit(path)
    )
}

/// All sections for the file at `path`. `picks` must name columns of the file, which must have
/// at least one.
pub(crate) fn parts(path: &str, info: &ParquetInfo, picks: &Picks) -> Vec<Part> {
    let cols = &info.columns;
    let find = |n: &str| cols.iter().find(|c| c.name == n);
    let sel = find(&picks.column).unwrap_or(&cols[0]);
    let mut many: Vec<&Column> = picks.multi.iter().filter_map(|n| find(n)).collect();
    if many.is_empty() {
        many.push(sel);
    }
    let ctx = Ctx {
        s: as_text(sel),
        sel,
        many,
        cols,
        term1: &picks.term1,
        term2: &picks.term2,
    };
    let part = |section, title: String, lines| Part {
        section,
        title,
        lines,
    };
    vec![
        part(
            Section::Start,
            "Start: open the DuckDB shell and make a short name for the file".into(),
            start(path),
        ),
        part(
            Section::Columns,
            format!("Columns ({})", cols.len()),
            columns(cols),
        ),
        part(Section::Basics, "Basics".into(), ctx.basics()),
        part(
            Section::Wide,
            "Wide tables: seeing many columns".into(),
            ctx.wide(),
        ),
        part(
            Section::Exact,
            format!("Exact substring in {} (case-sensitive)", sel.name),
            ctx.exact(),
        ),
        part(
            Section::All,
            "Exact substring in all columns".into(),
            ctx.all(),
        ),
        part(
            Section::Like,
            "LIKE (case-sensitive) and ILIKE (any case) with %wildcards%".into(),
            ctx.like(),
        ),
        part(
            Section::Regex,
            format!("Regex (RE2) with OR / AND in {}", sel.name),
            ctx.regex(),
        ),
        part(
            Section::Multi,
            format!("Regex across several columns ({})", ctx.names()),
            ctx.multi(),
        ),
        part(Section::Save, "Save what you found".into(), ctx.save()),
    ]
}

fn note(s: impl Into<String>) -> Line {
    Line::Note(s.into())
}

fn sql(q: impl Into<String>, n: impl Into<String>) -> Line {
    Line::Sql(q.into(), n.into())
}

/// `SELECT * FROM t WHERE ...`
fn rows(cond: impl std::fmt::Display, n: impl Into<String>) -> Line {
    sql(format!("SELECT * FROM t WHERE {cond}"), n)
}

fn start(path: &str) -> Vec<Line> {
    let mut v = vec![Line::Shell("duckdb".into()), sql(view(path), "")];
    // Inside double quotes a shell would act on these characters; then leave the line out.
    if !path.contains(['"', '$', '`', '!', '%']) && !path.chars().any(char::is_control) {
        v.push(note(
            "or one query from a terminal, without the DuckDB shell:",
        ));
        v.push(Line::Shell(format!(
            "duckdb -c \"SELECT count(*) FROM read_parquet({})\"",
            path_lit(path)
        )));
    }
    v
}

fn columns(cols: &[Column]) -> Vec<Line> {
    let w = cols
        .iter()
        .map(|c| c.name.chars().count())
        .max()
        .unwrap_or(0);
    cols.iter()
        .enumerate()
        .map(|(i, c)| note(format!("{:>4}  {:<w$}  {}", i + 1, c.name, c.type_name)))
        .collect()
}

struct Ctx<'a> {
    /// The main column as text.
    s: String,
    sel: &'a Column,
    many: Vec<&'a Column>,
    cols: &'a [Column],
    term1: &'a str,
    term2: &'a str,
}

impl Ctx<'_> {
    fn names(&self) -> String {
        let n: Vec<&str> = self.many.iter().map(|c| c.name.as_str()).collect();
        n.join(", ")
    }

    fn basics(&self) -> Vec<Line> {
        vec![
            sql("DESCRIBE t", ""),
            sql("SELECT count(*) FROM t", ""),
            sql("SELECT * FROM t LIMIT 20", ""),
            sql(
                format!(
                    "SELECT {}, count(*) AS n FROM t GROUP BY ALL ORDER BY n DESC LIMIT 20",
                    ident(&self.sel.name)
                ),
                "top values",
            ),
        ]
    }

    fn wide(&self) -> Vec<Line> {
        let mut v = vec![
            note("shell display: these commands go on their own line, without ; or a comment"),
            note("one row per column, best for wide tables; .rows flips back"),
            Line::Dot(".columns"),
            note("or one 'column = value' per line; .mode duckbox goes back"),
            Line::Dot(".mode line"),
            note("the previous result again, without hidden columns"),
            Line::Dot(".last"),
            note("use the whole width of the terminal before hiding columns"),
            Line::Dot(".maxwidth 0"),
            note("open the next result in your spreadsheet app"),
            Line::Dot(".excel"),
            note("pick columns by name instead of typing them all"),
        ];
        let pick = |what: String, n: &str| sql(format!("SELECT {what} FROM t LIMIT 5"), n);

        let mut bulky: Vec<&Column> = self
            .cols
            .iter()
            .filter(|c| is_nested(c) || matches!(c.type_name.as_str(), "BLOB" | "UUID"))
            .take(4)
            .collect();
        if bulky.is_empty() {
            bulky.extend(self.cols.last());
        }
        // A query that leaves no column is an error in DuckDB.
        if bulky.len() < self.cols.len() {
            let ids: Vec<String> = bulky.iter().map(|c| ident(&c.name)).collect();
            let lits: Vec<String> = bulky.iter().map(|c| lit(&c.name)).collect();
            v.push(pick(format!("* EXCLUDE ({})", ids.join(", ")), ""));
            v.push(pick(
                format!("COLUMNS(lambda c: c NOT IN ({}))", lits.join(", ")),
                "exclude a list",
            ));
        }
        let names: Vec<String> = self.many.iter().map(|c| rx(&c.name)).collect();
        v.push(pick(
            format!("COLUMNS('^({})$')", names.join("|")),
            "names matching a regex",
        ));
        if let Some(f) = fragment(&self.sel.name) {
            if self
                .cols
                .iter()
                .any(|c| !c.name.to_lowercase().contains(&f))
            {
                v.push(pick(
                    format!("COLUMNS(lambda c: c NOT ILIKE '%{f}%')"),
                    "exclude by a name pattern",
                ));
            }
            v.push(pick(
                format!("* ILIKE '%{f}%'"),
                "names matching a LIKE pattern",
            ));
            v.push(pick(
                format!("COLUMNS(lambda c: c ILIKE '%{f}%')"),
                "any condition on the name",
            ));
            v.push(pick(
                format!("COLUMNS('(?i){f}') AS 'my_\\0'"),
                "rename what matched",
            ));
            v.push(note("find columns by name or type"));
            v.push(sql(
                format!(
                    "SELECT column_name, column_type FROM (DESCRIBE t) \
                     WHERE column_name ILIKE '%{f}%'"
                ),
                "",
            ));
        }
        v.push(sql(
            format!(
                "SELECT column_name, column_type FROM (DESCRIBE t) WHERE column_type = {}",
                lit(&self.sel.type_name)
            ),
            "",
        ));
        v.push(note(
            "null counts, min and max of every column; a sample keeps it fast on big files",
        ));
        v.push(sql("SUMMARIZE (FROM t USING SAMPLE 1%)", ""));

        let st = self
            .cols
            .iter()
            .find(|c| c.type_name.starts_with("STRUCT(") && !c.type_name.ends_with(']'));
        let list = self.cols.iter().find(|c| c.type_name.ends_with("[]"));
        if st.is_some() || list.is_some() {
            v.push(note("nested columns are wide: take just a part"));
        }
        if let Some(c) = st {
            v.push(pick(
                format!("unnest({})", ident(&c.name)),
                "struct fields as columns",
            ));
        }
        if let Some(c) = list {
            let c = ident(&c.name);
            v.push(pick(
                format!("{c}[1] AS first_item, len({c}) AS n"),
                "list: first item, length",
            ));
        }
        v
    }

    fn exact(&self) -> Vec<Line> {
        let (s, t) = (&self.s, lit(self.term1));
        vec![
            rows(format!("contains({s}, {t})"), ""),
            rows(format!("{s} = {t}"), "the whole value is exactly that"),
            sql(
                format!("SELECT count(*) FROM t WHERE contains({s}, {t})"),
                "",
            ),
            rows(
                format!("contains(lower({s}), lower({t}))"),
                "same, ignoring case",
            ),
        ]
    }

    fn all(&self) -> Vec<Line> {
        let t = lit(self.term1);
        let every = format!("contains(concat_ws({SEP}, *COLUMNS(*)), {t})");
        let each: Vec<String> = self
            .cols
            .iter()
            .take(SPELLED_OUT)
            .map(|c| format!("contains({}, {t})", as_text(c)))
            .collect();
        let mut v = vec![
            rows(&every, ""),
            sql(format!("SELECT count(*) FROM t WHERE {every}"), ""),
            note("spelled out (drop the lines you don't need):"),
            sql(
                format!("SELECT * FROM t WHERE\n     {}", each.join("\n  OR ")),
                "",
            ),
        ];
        if self.cols.len() > SPELLED_OUT {
            v.push(note(format!(
                "... and {} more columns",
                self.cols.len() - SPELLED_OUT
            )));
        }
        v
    }

    fn like(&self) -> Vec<Line> {
        let s = &self.s;
        let ((a, ea), (b, eb)) = (like(self.term1), like(self.term2));
        let both = if ea.is_empty() { eb } else { ea };
        let each: Vec<String> = self
            .many
            .iter()
            .map(|c| format!("{} ILIKE '%{a}%'{ea}", as_text(c)))
            .collect();
        vec![
            rows(format!("{s} LIKE '%{a}%'{ea}"), "contains"),
            rows(format!("{s} ILIKE '%{a}%'{ea}"), "contains, any case"),
            rows(format!("{s} ILIKE '{a}%'{ea}"), "starts with"),
            rows(format!("{s} ILIKE '%{a}'{ea}"), "ends with"),
            rows(
                format!("{s} ILIKE '%{a}%{b}%'{both}"),
                format!("{} ... then later {}", self.term1, self.term2),
            ),
            rows(format!("{s} NOT ILIKE '%{a}%'{ea}"), "does not contain"),
            rows(
                format!("{s} LIKE '%50\\%%' ESCAPE '\\'"),
                "a literal % or _: escape it",
            ),
            note(format!("several columns ({}):", self.names())),
            rows(each.join("\n   OR "), ""),
            note("all columns:"),
            rows(
                format!("concat_ws({SEP}, *COLUMNS(*)) ILIKE '%{a}%'{ea}"),
                "",
            ),
        ]
    }

    fn regex(&self) -> Vec<Line> {
        let s = &self.s;
        let (t1, t2) = (self.term1, self.term2);
        let (a, b) = (rx(t1), rx(t2));
        // \b and \w know only ASCII letters in RE2: \bиван\b never matches.
        let (whole, more) = if t1.is_ascii() {
            (format!("\\b{a}\\b"), "\\w*")
        } else {
            (
                format!("(^|[^\\pL\\pN_]){a}($|[^\\pL\\pN_])"),
                "[\\pL\\pN_]*",
            )
        };
        let m = |p: &str, o: &str| format!("regexp_matches({s}, '{p}'{o})");
        const I: &str = ", 'i'";
        vec![
            rows(m(&format!("{a}|{b}"), ""), format!("{t1} OR {t2}")),
            rows(m(&format!("{a}|{b}"), I), "same, any case"),
            rows(
                format!("{}\n  AND {}", m(&a, I), m(&b, I)),
                format!("{t1} AND {t2}, any order"),
            ),
            rows(m(&format!("{a}.*{b}"), I), format!("{t1} then {t2}")),
            rows(m(&whole, I), "whole word only"),
            rows(m(&format!("^{a}"), ""), "starts with"),
            sql(
                format!(
                    "SELECT regexp_extract({s}, '{a}{more}', 0) AS hit, * FROM t WHERE {}",
                    m(&a, "")
                ),
                "show what matched",
            ),
        ]
    }

    fn multi(&self) -> Vec<Line> {
        let (t1, t2) = (self.term1, self.term2);
        let (a, b) = (rx(t1), rx(t2));
        let texts: Vec<String> = self.many.iter().map(|c| as_text(c)).collect();
        let any: Vec<String> = texts
            .iter()
            .map(|c| format!("regexp_matches({c}, '{a}|{b}', 'i')"))
            .collect();
        let joined = format!("concat_ws({SEP}, {})", texts.join(", "));
        let mut v = vec![rows(
            any.join("\n   OR "),
            format!("any of them has {t1} OR {t2}"),
        )];
        if let [x, y, ..] = self.many[..] {
            v.push(rows(
                format!(
                    "regexp_matches({}, '{a}', 'i')\n  AND regexp_matches({}, '{b}', 'i')",
                    as_text(x),
                    as_text(y)
                ),
                format!("{} has {t1} AND {} has {t2}", x.name, y.name),
            ));
        }
        v.push(rows(
            format!(
                "regexp_matches({joined}, '{a}', 'i')\n  AND regexp_matches({joined}, '{b}', 'i')"
            ),
            format!("{t1} AND {t2} anywhere in these"),
        ));
        v.push(note("all columns:"));
        v.push(rows(
            format!("regexp_matches(concat_ws({SEP}, *COLUMNS(*)), '{a}|{b}', 'i')"),
            "",
        ));
        v
    }

    fn save(&self) -> Vec<Line> {
        let found = format!(
            "COPY (SELECT * FROM t WHERE contains({}, {}))",
            self.s,
            lit(self.term1)
        );
        vec![
            sql(format!("{found} TO '{}' (HEADER)", SAVED[0]), ""),
            sql(format!("{found} TO '{}' (FORMAT parquet)", SAVED[1]), ""),
        ]
    }
}

/// The files the `save` section writes, in the current folder.
pub(crate) const SAVED: [&str; 2] = ["found.csv", "found.parquet"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(ident("city"), "city");
        assert_eq!(ident("Name"), "\"Name\"");
        assert_eq!(ident("order"), "\"order\"");
        assert_eq!(ident("2nd"), "\"2nd\"");
        assert_eq!(ident("имя"), "\"имя\"");
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(ident(""), "\"\"");
        assert_eq!(lit("o'neil"), "'o''neil'");
        assert_eq!(path_lit("d/x[1]*.parquet"), "'d/x[[]1][*].parquet'");
        assert_eq!(like("o'n"), ("o''n".into(), ""));
        assert_eq!(like("50%_\\"), ("50\\%\\_\\\\".into(), " ESCAPE '\\'"));
        assert_eq!(rx("a.b+c d'"), "a\\.b\\+c d''");
    }

    #[test]
    fn fragments() {
        assert_eq!(fragment("customer_id").as_deref(), Some("customer"));
        assert_eq!(fragment("id_Customer").as_deref(), Some("customer"));
        assert_eq!(fragment("id").as_deref(), Some("id"));
        assert_eq!(fragment("%_"), None);
    }

    #[test]
    fn comments_stay_on_one_line() {
        let p = Part {
            section: Section::Basics,
            title: String::new(),
            lines: vec![note("a\nDROP TABLE x;"), sql("SELECT 1", "b\r\nSELECT 2;")],
        };
        assert_eq!(p.body(), "-- a DROP TABLE x;\nSELECT 1;  -- b  SELECT 2;\n");
    }
}
