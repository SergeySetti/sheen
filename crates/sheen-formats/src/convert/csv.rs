//! Records of delimited text (CSV, TSV, `;`, `|`) and of PostgreSQL COPY text.

use std::borrow::Cow;

/// Counters kept while reading records.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Counts {
    pub(crate) repeated_headers: u64,
    pub(crate) comments: u64,
}

/// One record: 0-based line offset in the block, the raw text, the fields (`None` = NULL).
pub(crate) type OnRecord<'a, 'f> = dyn FnMut(u64, &'a str, &[Option<Cow<'a, str>>]) + 'f;

/// Delimited text with RFC 4180 quoting: a quote opens only at the start of a field, `""`
/// inside quotes is one quote, and quoted fields may hold delimiters and line breaks.
#[derive(Debug, Clone)]
pub(crate) struct Delimited {
    pub(crate) delimiter: Option<u8>,
    pub(crate) quote: Option<u8>,
    pub(crate) header: Option<Vec<String>>,
    pub(crate) comment: Option<String>,
    pub(crate) nulls: Vec<String>,
}

impl Delimited {
    /// Calls `f` for each record of `text`. Blank lines, `--comment` lines and repeats of the
    /// header are skipped (and counted). Empty fields and `--null` tokens are NULL.
    pub(crate) fn records<'a>(&self, text: &'a str, counts: &mut Counts, f: &mut OnRecord<'a, '_>) {
        let mut fields: Vec<Option<Cow<'a, str>>> = Vec::new();
        let mut raw_fields: Vec<Cow<'a, str>> = Vec::new();
        let mut i = 0;
        let mut line = 0u64;
        while i < text.len() {
            let start_line = line;
            let (raw, next, lines) = self.record(text, i, &mut raw_fields);
            i = next;
            line += lines;
            if raw.trim().is_empty() {
                continue;
            }
            if self.comment.as_deref().is_some_and(|c| raw.starts_with(c)) {
                counts.comments += 1;
                continue;
            }
            if let Some(h) = &self.header
                && h.len() == raw_fields.len()
                && h.iter().zip(&raw_fields).all(|(h, v)| h == v.trim())
            {
                counts.repeated_headers += 1;
                continue;
            }
            fields.clear();
            fields.extend(raw_fields.drain(..).map(|v| {
                if v.is_empty() || self.nulls.iter().any(|n| *n == v) {
                    None
                } else {
                    Some(v)
                }
            }));
            f(start_line, raw, &fields);
        }
    }

    /// Reads the record at `i`: returns its raw text (without the line end), where the next
    /// record starts, and how many line feeds it took.
    fn record<'a>(
        &self,
        text: &'a str,
        mut i: usize,
        out: &mut Vec<Cow<'a, str>>,
    ) -> (&'a str, usize, u64) {
        out.clear();
        let b = text.as_bytes();
        let n = b.len();
        let start = i;
        let mut lines = 0u64;
        let end_of_field = |from: usize| -> usize {
            let rest = &b[from..];
            let k = match self.delimiter {
                Some(d) => memchr::memchr3(d, b'\n', b'\r', rest),
                None => memchr::memchr2(b'\n', b'\r', rest),
            };
            from + k.unwrap_or(rest.len())
        };
        loop {
            if let Some(q) = self.quote
                && i < n
                && b[i] == q
            {
                i += 1;
                let mut owned = String::new();
                let mut seg = i;
                loop {
                    match memchr::memchr(q, &b[i..]) {
                        None => {
                            lines += memchr::memchr_iter(b'\n', &b[i..]).count() as u64;
                            owned.push_str(&text[seg..]);
                            i = n;
                            break;
                        }
                        Some(k) => {
                            let j = i + k;
                            lines += memchr::memchr_iter(b'\n', &b[i..j]).count() as u64;
                            if j + 1 < n && b[j + 1] == q {
                                owned.push_str(&text[seg..=j]);
                                i = j + 2;
                                seg = i;
                            } else {
                                owned.push_str(&text[seg..j]);
                                i = j + 1;
                                break;
                            }
                        }
                    }
                }
                // Characters after the closing quote belong to the field.
                let e = if i < n { end_of_field(i) } else { n };
                owned.push_str(&text[i..e]);
                i = e;
                out.push(Cow::Owned(owned));
            } else {
                let e = end_of_field(i);
                out.push(Cow::Borrowed(&text[i..e]));
                i = e;
            }
            if i < n && Some(b[i]) == self.delimiter {
                i += 1;
                continue;
            }
            let raw_end = i;
            if i < n && b[i] == b'\r' {
                i += 1;
            }
            if i < n && b[i] == b'\n' {
                i += 1;
                lines += 1;
            }
            return (&text[start..raw_end], i, lines);
        }
    }
}

/// PostgreSQL `COPY ... TO` text format: TAB between fields, `\N` is NULL, backslash
/// escapes, no quoting. The `\.` end marker is dropped.
#[derive(Debug, Clone)]
pub(crate) struct Pgcopy {
    pub(crate) nulls: Vec<String>,
}

impl Pgcopy {
    pub(crate) fn records<'a>(&self, text: &'a str, f: &mut OnRecord<'a, '_>) {
        let mut fields: Vec<Option<Cow<'a, str>>> = Vec::new();
        for (k, line) in text.split('\n').enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.is_empty() || line == "\\." {
                continue;
            }
            fields.clear();
            fields.extend(line.split('\t').map(|v| {
                if v == "\\N" || self.nulls.iter().any(|n| n == v) {
                    None
                } else {
                    Some(unescape(v))
                }
            }));
            f(k as u64, line, &fields);
        }
    }
}

/// Decodes COPY text escapes: `\\` `\n` `\r` `\t` `\b` `\f` `\v`. Other backslashes stay.
pub(crate) fn unescape(v: &str) -> Cow<'_, str> {
    if !v.contains('\\') {
        return Cow::Borrowed(v);
    }
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let r = chars.clone().next();
        let mapped = match r {
            Some('\\') => Some('\\'),
            Some('n') => Some('\n'),
            Some('r') => Some('\r'),
            Some('t') => Some('\t'),
            Some('b') => Some('\u{8}'),
            Some('f') => Some('\u{c}'),
            Some('v') => Some('\u{b}'),
            _ => None,
        };
        match mapped {
            Some(m) => {
                chars.next();
                out.push(m);
            }
            None => out.push('\\'),
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    type Row = (u64, String, Vec<Option<String>>);

    fn csv(d: &Delimited, text: &str) -> (Vec<Row>, Counts) {
        let mut out = Vec::new();
        let mut c = Counts::default();
        d.records(text, &mut c, &mut |l, raw, f| {
            out.push((
                l,
                raw.to_string(),
                f.iter()
                    .map(|v| v.as_ref().map(|s| s.to_string()))
                    .collect(),
            ));
        });
        (out, c)
    }

    fn comma() -> Delimited {
        Delimited {
            delimiter: Some(b','),
            quote: Some(b'"'),
            header: Some(vec!["id".into(), "name".into()]),
            comment: Some("#".into()),
            nulls: vec!["NULL".into()],
        }
    }

    fn s(v: &str) -> Option<String> {
        Some(v.into())
    }

    #[test]
    fn quoting_and_line_ends() {
        let text = "1,\"a,b\"\r\n2,\"x\n\"\"y\"\"\"\n\n3,\"q\"tail\r4,\n# note\nid , name\n5,NULL";
        let (rows, c) = csv(&comma(), text);
        assert_eq!(
            rows,
            vec![
                (0, "1,\"a,b\"".into(), vec![s("1"), s("a,b")]),
                (1, "2,\"x\n\"\"y\"\"\"".into(), vec![s("2"), s("x\n\"y\"")]),
                (4, "3,\"q\"tail".into(), vec![s("3"), s("qtail")]),
                (4, "4,".into(), vec![s("4"), None]),
                (7, "5,NULL".into(), vec![s("5"), None]),
            ]
        );
        assert_eq!((c.comments, c.repeated_headers), (1, 1));
    }

    #[test]
    fn stray_quote_inside_a_field_is_literal() {
        let (rows, _) = csv(&comma(), "1,ab\"c\n2,\"open\n");
        assert_eq!(rows[0].2, vec![s("1"), s("ab\"c")]);
        assert_eq!(rows[1].2, vec![s("2"), s("open\n")]);
    }

    #[test]
    fn whole_line_as_one_field() {
        let d = Delimited {
            delimiter: None,
            quote: None,
            header: None,
            comment: None,
            nulls: vec![],
        };
        let (rows, _) = csv(&d, "a,b\n\"c\"\n");
        assert_eq!(rows[0].2, vec![s("a,b")]);
        assert_eq!(rows[1].2, vec![s("\"c\"")]);
    }

    #[test]
    fn pgcopy_lines() {
        let p = Pgcopy { nulls: vec![] };
        let mut out = Vec::new();
        p.records("1\ta\\tb\t\\N\r\n2\t\\\\N\t\n\\.\n", &mut |l, _, f| {
            out.push((
                l,
                f.iter()
                    .map(|v| v.as_ref().map(|s| s.to_string()))
                    .collect::<Vec<_>>(),
            ))
        });
        assert_eq!(
            out,
            vec![
                (0, vec![s("1"), s("a\tb"), None]),
                (1, vec![s("2"), s("\\N"), s("")]),
            ]
        );
    }

    #[test]
    fn escapes() {
        assert_eq!(unescape("plain"), "plain");
        assert_eq!(unescape("a\\nb\\\\c\\x\\"), "a\nb\\c\\x\\");
    }
}
