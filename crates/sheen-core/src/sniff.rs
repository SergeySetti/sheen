//! What kind of file is this: Parquet, SQLite or text, and for text which format
//! (CSV, JSON Lines, JSON, PostgreSQL COPY). Content decides first, the extension second.

use std::path::Path;

use serde::Serialize;

/// Kind of a file, from its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    /// Apache Parquet (`PAR1`).
    Parquet,
    /// SQLite 3 database.
    Sqlite,
    /// Excel workbook (`.xlsx`, `.xlsm`). It is a zip file, so its first bytes don't tell: see
    /// `container::is_workbook`.
    Xlsx,
    /// Anything else: treated as text.
    Text,
}

impl FileKind {
    /// Detects the kind from the first bytes of a (decompressed) file.
    pub fn detect(magic: &[u8]) -> Self {
        if magic.starts_with(b"PAR1") {
            Self::Parquet
        } else if magic.starts_with(b"SQLite format 3\0") {
            Self::Sqlite
        } else {
            Self::Text
        }
    }
}

/// Format of a text file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TextFormat {
    /// Delimited text: CSV, TSV, `;` or `|`.
    Csv,
    /// One JSON object per line.
    Jsonl,
    /// A JSON array, one object, or concatenated objects.
    Json,
    /// PostgreSQL `COPY ... TO` text: TAB-separated, `\N` for NULL, backslash escapes.
    Pgcopy,
    /// A MySQL or MariaDB dump: SQL with `INSERT` statements.
    Mysql,
}

impl TextFormat {
    /// Name as used by `-f`.
    pub fn flag(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Jsonl => "jsonl",
            Self::Json => "json",
            Self::Pgcopy => "pgcopy",
            Self::Mysql => "mysql",
        }
    }

    /// Name for reports.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Csv => "CSV / delimited text",
            Self::Jsonl => "JSON Lines",
            Self::Json => "JSON",
            Self::Pgcopy => "PostgreSQL COPY text dump",
            Self::Mysql => "MySQL dump",
        }
    }
}

/// Detects the format of decoded text. `complete` says whether `head` is the whole file
/// (otherwise its last line may be cut off and is ignored).
pub fn text_format(path: &Path, head: &str, complete: bool) -> TextFormat {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let name = crate::compress::strip_suffix(&name).to_string();
    let jsonl_ext = name.ends_with(".jsonl") || name.ends_with(".ndjson");
    let s = head.trim_start_matches([' ', '\t', '\r', '\n', '\u{FEFF}']);
    let mut lines: Vec<&str> = head.lines().filter(|l| !l.trim().is_empty()).collect();
    if !complete && lines.len() > 1 {
        lines.pop();
    }
    if s.starts_with('[') {
        return TextFormat::Json;
    }
    if s.starts_with('{') {
        let mut objs = 0;
        for l in lines.iter().take(20) {
            match serde_json_like_object(l) {
                true => objs += 1,
                false => break,
            }
        }
        return if objs >= 2 || (objs == 1 && jsonl_ext) {
            TextFormat::Jsonl
        } else {
            TextFormat::Json
        };
    }
    if is_mysql(&lines, name.ends_with(".sql")) {
        return TextFormat::Mysql;
    }
    // `\.` ends a COPY block; it has no TABs.
    let first: Vec<&str> = lines
        .iter()
        .take(200)
        .copied()
        .filter(|l| l.trim_end() != "\\.")
        .collect();
    let tabbed: Vec<&&str> = first.iter().filter(|l| l.contains('\t')).collect();
    if !tabbed.is_empty() && tabbed.len() as f64 >= (first.len() as f64 * 0.9).max(1.0) {
        let tabs = tabbed[0].matches('\t').count();
        let same = tabbed.iter().all(|l| l.matches('\t').count() == tabs);
        let has_null = first.iter().any(|l| l.split('\t').any(|f| f == "\\N"));
        if same && has_null {
            return TextFormat::Pgcopy;
        }
    }
    if jsonl_ext {
        return TextFormat::Jsonl;
    }
    TextFormat::Csv
}

/// Does a MySQL dump start like this? Its names stand in backticks, which other databases
/// don't write; a `.sql` file with plain `INSERT INTO t` is taken for one too, unless it says
/// that it comes from another database.
fn is_mysql(lines: &[&str], sql_ext: bool) -> bool {
    let lines = &lines[..lines.len().min(200)];
    let starts = |l: &str, p: &str| l.get(..p.len()).is_some_and(|s| s.eq_ignore_ascii_case(p));
    if lines
        .iter()
        .any(|l| l.starts_with("-- PostgreSQL database dump") || starts(l, "PRAGMA foreign_keys"))
    {
        return false;
    }
    const MARKS: [&str; 12] = [
        "-- MySQL dump",
        "-- MariaDB dump",
        "-- phpMyAdmin SQL Dump",
        "/*!40",
        "/*!50",
        "/*M!",
        "INSERT INTO `",
        "INSERT IGNORE INTO `",
        "REPLACE INTO `",
        "CREATE TABLE `",
        "CREATE TABLE IF NOT EXISTS `",
        "DROP TABLE IF EXISTS `",
    ];
    lines.iter().any(|l| {
        let l = l.trim_start();
        MARKS.iter().any(|m| starts(l, m)) || (sql_ext && starts(l, "INSERT INTO "))
    })
}

/// A line that holds exactly one JSON object. A light check (balanced braces outside
/// strings, starts with `{` and ends with `}`), so sniffing needs no JSON parser.
fn serde_json_like_object(line: &str) -> bool {
    let t = line.trim();
    if !(t.starts_with('{') && t.ends_with('}')) {
        return false;
    }
    let (mut depth, mut in_str, mut esc) = (0i64, false, false);
    for (i, c) in t.char_indices() {
        if in_str {
            match (esc, c) {
                (true, _) => esc = false,
                (false, '\\') => esc = true,
                (false, '"') => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth -= 1;
                if depth == 0 && i + 1 != t.len() {
                    return false;
                }
            }
            _ => {}
        }
        if depth < 0 {
            return false;
        }
    }
    depth == 0 && !in_str
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(name: &str, head: &str) -> TextFormat {
        text_format(Path::new(name), head, true)
    }

    #[test]
    fn kinds() {
        assert_eq!(FileKind::detect(b"PAR1\x15\x04"), FileKind::Parquet);
        assert_eq!(FileKind::detect(b"SQLite format 3\0..."), FileKind::Sqlite);
        assert_eq!(FileKind::detect(b"id,name"), FileKind::Text);
    }

    #[test]
    fn json_forms() {
        assert_eq!(f("x.txt", "[{\"a\":1},\n{\"a\":2}]"), TextFormat::Json);
        assert_eq!(
            f("x.txt", "{\"a\":1}\n{\"a\":\"}\"}\n{\"b\":[1,2]}\n"),
            TextFormat::Jsonl
        );
        assert_eq!(f("x.jsonl", "{\"a\":1}\n"), TextFormat::Jsonl);
        assert_eq!(f("x.json", "{\"a\":1}\n"), TextFormat::Json);
        assert_eq!(
            f("x.json", "{\n  \"a\": 1\n}\n{\n  \"a\": 2\n}\n"),
            TextFormat::Json
        );
        assert_eq!(f("x.txt", "{\"a\":1}{\"a\":2}\n"), TextFormat::Json);
    }

    #[test]
    fn pgcopy() {
        let h = "1\talice\t\\N\n2\tbob\tx@y.z\n3\t\\N\t\\N\n\\.\n";
        assert_eq!(f("dump.txt", h), TextFormat::Pgcopy);
        assert_eq!(f("dump.tsv", "a\tb\n1\t2\n"), TextFormat::Csv);
    }

    #[test]
    fn csv_and_ext_fallback() {
        assert_eq!(f("x.csv", "a,b\n1,2\n"), TextFormat::Csv);
        let insert = "insert into `t` values\n(1,'a\tb');\n";
        assert_eq!(f("x.txt", insert), TextFormat::Mysql);
        assert_eq!(f("x.txt", "-- MySQL dump 10.13\n--\n"), TextFormat::Mysql);
        assert_eq!(f("x.sql", "INSERT INTO t VALUES (1);\n"), TextFormat::Mysql);
        assert_eq!(f("x.txt", "INSERT INTO t VALUES (1);\n"), TextFormat::Csv);
        let pg = "-- PostgreSQL database dump\nINSERT INTO t VALUES (1);\n";
        assert_eq!(f("x.sql", pg), TextFormat::Csv);
        assert_eq!(f("x.ndjson.gz", "\n"), TextFormat::Jsonl);
    }
}
