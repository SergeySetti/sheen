//! JSON Lines: one object per line. Top-level keys become columns; nested objects and arrays
//! are kept as their JSON text, or with `--flatten` nested objects become `a.b.c` columns. Values that don't fit their column's type, and keys that the
//! sample didn't have, go to the `_extra` column as one JSON object, so nothing is lost.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;

use super::columns::{Cell, ColType, Seen};

/// The top-level members of one object, in file order.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de> serde::Deserialize<'de> for Members<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Members<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> {
                let mut v = Vec::with_capacity(m.size_hint().unwrap_or(8));
                while let Some(kv) = m.next_entry::<String, &'de RawValue>()? {
                    v.push(kv);
                }
                Ok(Members(v))
            }
        }
        d.deserialize_map(V)
    }
}

/// One JSON value, classified.
#[derive(Debug)]
pub(crate) enum JVal<'a> {
    Null,
    Bool(bool),
    /// A number: its text, and its value as an integer if it is one.
    Num(Cow<'a, str>, Option<i64>),
    Str(String),
    /// An object or array, as JSON text.
    Nested(&'a str),
}

impl JVal<'_> {
    fn note(&self, s: &mut Seen) {
        match self {
            Self::Null => {}
            Self::Bool(_) => s.boolean(),
            Self::Num(_, Some(_)) => s.int(),
            Self::Num(t, None) => {
                if t.parse::<f64>().is_ok_and(f64::is_finite) {
                    s.float()
                } else {
                    s.text()
                }
            }
            Self::Str(_) | Self::Nested(_) => s.text(),
        }
    }

    /// The value for a column of type `t`; `None` if it doesn't fit.
    fn cell(&self, t: ColType, nulls: &[String]) -> Option<Cell<'_>> {
        Some(match (self, t) {
            (Self::Null, _) => Cell::Null,
            (Self::Str(s), _) if nulls.iter().any(|n| n == s) => Cell::Null,
            (Self::Str(s), ColType::Utf8) => Cell::Str(Cow::Borrowed(s)),
            (Self::Num(n, _), ColType::Utf8) => Cell::Str(Cow::Borrowed(n)),
            (Self::Bool(b), ColType::Utf8) => {
                Cell::Str(Cow::Borrowed(if *b { "true" } else { "false" }))
            }
            (Self::Nested(r), ColType::Utf8) => Cell::Str(Cow::Borrowed(r)),
            (Self::Num(_, Some(i)), ColType::Int64) => Cell::Int(*i),
            (Self::Num(n, i), ColType::Float64) => match i {
                Some(i) => Cell::Float(*i as f64),
                None => Cell::Float(n.parse::<f64>().ok().filter(|f| f.is_finite())?),
            },
            (Self::Bool(b), ColType::Bool) => Cell::Bool(*b),
            _ => return None,
        })
    }
}

fn classify(raw: &RawValue) -> JVal<'_> {
    let t = raw.get();
    match t.as_bytes().first() {
        Some(b'n') => JVal::Null,
        Some(b't') => JVal::Bool(true),
        Some(b'f') => JVal::Bool(false),
        Some(b'"') => JVal::Str(serde_json::from_str(t).unwrap_or_default()),
        Some(b'{') if maybe_ext(t) => ext_json(t).unwrap_or(JVal::Nested(t)),
        Some(b'{' | b'[') => JVal::Nested(t),
        _ => JVal::Num(Cow::Borrowed(t), t.parse().ok()),
    }
}

/// An object whose first key starts with `$` (pretty-printed or not).
fn maybe_ext(t: &str) -> bool {
    t.strip_prefix('{')
        .is_some_and(|r| r.trim_start().starts_with("\"$"))
}

/// MongoDB Extended JSON wrappers, as the `jsonl_to_parquet.py` draft unwraps them:
/// `{"$numberInt": "1"}` → 1, `{"$oid": "..."}` → text, `{"$date": ...}` → ISO text.
fn ext_json(t: &str) -> Option<JVal<'static>> {
    use serde_json::Value;
    let Ok(Value::Object(m)) = serde_json::from_str::<Value>(t) else {
        return None;
    };
    if m.len() != 1 {
        return None;
    }
    let (k, v) = m.into_iter().next()?;
    let text = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    Some(match k.as_str() {
        "$numberInt" | "$numberLong" => {
            let s = text(&v)?;
            match s.parse::<i64>() {
                Ok(i) => JVal::Num(Cow::Owned(s), Some(i)),
                Err(_) => JVal::Str(s),
            }
        }
        "$numberDouble" => {
            let s = text(&v)?;
            match s.parse::<f64>() {
                Ok(f) if f.is_finite() => JVal::Num(Cow::Owned(s), None),
                _ => JVal::Str(s),
            }
        }
        "$numberDecimal" | "$oid" => JVal::Str(text(&v)?),
        "$date" => match v {
            Value::String(s) => JVal::Str(s),
            Value::Number(n) => JVal::Str(iso_millis(n.as_i64()?)),
            Value::Object(o) if o.len() == 1 => {
                let ms = o.get("$numberLong").and_then(text)?.parse().ok()?;
                JVal::Str(iso_millis(ms))
            }
            _ => return None,
        },
        _ => return None,
    })
}

/// Milliseconds since 1970 as `2020-01-02T03:04:05.678000+00:00` (pandas `isoformat`).
fn iso_millis(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let milli = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let frac = if milli > 0 {
        format!(".{:06}", milli * 1000)
    } else {
        String::new()
    };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}{frac}+00:00",
        sod / 3600,
        sod / 60 % 60,
        sod % 60
    )
}

/// Which part of each record becomes the row, and how.
#[derive(Debug, Clone, Default)]
pub(crate) struct Shape {
    /// Dotted path to the object to keep, e.g. `_source`.
    pub(crate) source_key: Option<String>,
    /// Nested objects become `parent.child` columns.
    pub(crate) flatten: bool,
}

/// A line parsed to its members, or why it was rejected.
fn members<'a>(line: &'a str, shape: &Shape) -> Result<Vec<(String, &'a RawValue)>, String> {
    let mut m: Members<'a> = serde_json::from_str(line).map_err(|e| e.to_string())?;
    if let Some(path) = shape.source_key.as_deref() {
        for key in path.split('.') {
            let raw =
                m.0.iter()
                    .rev()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| *v)
                    .ok_or_else(|| format!("no key `{key}`"))?;
            m = serde_json::from_str(raw.get()).map_err(|_| format!("`{key}` is not an object"))?;
        }
    }
    if !shape.flatten {
        return Ok(m.0);
    }
    let mut out = Vec::with_capacity(m.0.len());
    flatten_into("", m.0, &mut out);
    Ok(out)
}

/// Puts nested objects' members under `parent.child` names. Arrays, empty objects and
/// MongoDB wrappers (`{"$oid": ...}`) stay one value.
fn flatten_into<'a>(
    prefix: &str,
    members: Vec<(String, &'a RawValue)>,
    out: &mut Vec<(String, &'a RawValue)>,
) {
    for (k, raw) in members {
        let name = if prefix.is_empty() {
            k
        } else {
            format!("{prefix}.{k}")
        };
        let t = raw.get();
        let nested = t.starts_with('{') && !(maybe_ext(t) && ext_json(t).is_some());
        match nested
            .then(|| serde_json::from_str::<Members<'a>>(t).ok())
            .flatten()
        {
            Some(inner) if !inner.0.is_empty() => flatten_into(&name, inner.0, out),
            _ => out.push((name, raw)),
        }
    }
}

fn lines(text: &str) -> impl Iterator<Item = (u64, &str)> {
    text.split('\n')
        .enumerate()
        .map(|(k, l)| (k as u64, l.trim()))
        .filter(|(_, l)| !l.is_empty())
}

/// Column order and kinds of the sample.
#[derive(Debug, Default)]
pub(crate) struct Sample {
    names: Vec<String>,
    index: HashMap<String, usize>,
    seen: Vec<Seen>,
}

impl Sample {
    /// Notes the records of `text`, at most `limit`; returns how many it took.
    pub(crate) fn add(&mut self, text: &str, shape: &Shape, limit: usize) -> usize {
        let mut n = 0;
        for (_, line) in lines(text) {
            if n >= limit {
                break;
            }
            let Ok(m) = members(line, shape) else {
                continue;
            };
            n += 1;
            for (k, v) in m {
                let i = match self.index.get(&k) {
                    Some(&i) => i,
                    None => {
                        self.names.push(k.clone());
                        self.seen.push(Seen::default());
                        self.index.insert(k, self.names.len() - 1);
                        self.names.len() - 1
                    }
                };
                classify(v).note(&mut self.seen[i]);
            }
        }
        n
    }

    /// The columns, then `_extra` (renamed if the data has such a key).
    pub(crate) fn columns(&self, all_text: bool) -> Vec<(String, ColType)> {
        let mut cols: Vec<(String, ColType)> = self
            .names
            .iter()
            .zip(&self.seen)
            .map(|(n, s)| {
                (
                    n.clone(),
                    if all_text {
                        ColType::Utf8
                    } else {
                        s.col_type()
                    },
                )
            })
            .collect();
        let mut extra = "_extra".to_string();
        while self.index.contains_key(&extra) {
            extra.insert(0, '_');
        }
        cols.push((extra, ColType::Utf8));
        cols
    }
}

/// Parses JSON lines against fixed columns (the last one is `_extra`).
#[derive(Debug)]
pub(crate) struct Parser {
    pub(crate) types: Vec<ColType>,
    pub(crate) index: HashMap<String, usize>,
    pub(crate) shape: Shape,
    pub(crate) nulls: Vec<String>,
}

impl Parser {
    pub(crate) fn new(cols: &[(String, ColType)], shape: Shape, nulls: Vec<String>) -> Self {
        let n = cols.len() - 1;
        Self {
            types: cols.iter().map(|c| c.1).collect(),
            index: cols[..n]
                .iter()
                .enumerate()
                .map(|(i, c)| (c.0.clone(), i))
                .collect(),
            shape,
            nulls,
        }
    }

    /// Calls `row` with the cells of each good line, and `reject` with each bad one.
    /// Returns the number of values put into `_extra`.
    pub(crate) fn parse(
        &self,
        text: &str,
        row: &mut dyn FnMut(u64, &[Cell<'_>]),
        reject: &mut dyn FnMut(u64, String, &str),
    ) -> u64 {
        let n = self.types.len() - 1;
        let mut extra_values = 0;
        for (k, line) in lines(text) {
            let m = match members(line, &self.shape) {
                Ok(m) => m,
                Err(e) => {
                    reject(k, e, line);
                    continue;
                }
            };
            let vals: Vec<(usize, JVal<'_>, &String, &RawValue)> = m
                .iter()
                .map(|(key, raw)| {
                    (
                        self.index.get(key).copied().unwrap_or(usize::MAX),
                        classify(raw),
                        key,
                        *raw,
                    )
                })
                .collect();
            let mut cells: Vec<Cell<'_>> = vec![Cell::Null; n + 1];
            let mut extra: Vec<(&String, &RawValue)> = Vec::new();
            for (i, v, key, raw) in &vals {
                match (*i < n)
                    .then(|| v.cell(self.types[*i], &self.nulls))
                    .flatten()
                {
                    Some(c) => cells[*i] = c,
                    None => extra.push((key, raw)),
                }
            }
            if !extra.is_empty() {
                extra_values += extra.len() as u64;
                let mut s = String::from("{");
                for (j, (key, raw)) in extra.iter().enumerate() {
                    if j > 0 {
                        s.push(',');
                    }
                    s.push_str(&serde_json::to_string(key).unwrap_or_default());
                    s.push(':');
                    s.push_str(raw.get());
                }
                s.push('}');
                cells[n] = Cell::Str(Cow::Owned(s));
            }
            row(k, &cells);
        }
        extra_values
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_and_parse() {
        let text = concat!(
            r#"{"id": 1, "name": "a", "tags": ["x"], "score": 1}"#,
            "\n",
            r#"{"id": 2, "name": null, "ok": true, "score": 2.5}"#,
            "\n\n",
            r#"{"id": {"$numberLong": "3"}, "name": "NULL"}"#,
            "\n",
        );
        let mut s = Sample::default();
        assert_eq!(s.add(text, &Shape::default(), 100), 3);
        let cols = s.columns(false);
        let names: Vec<_> = cols.iter().map(|c| (c.0.as_str(), c.1)).collect();
        assert_eq!(
            names,
            [
                ("id", ColType::Int64),
                ("name", ColType::Utf8),
                ("tags", ColType::Utf8),
                ("score", ColType::Float64),
                ("ok", ColType::Bool),
                ("_extra", ColType::Utf8),
            ]
        );
        let p = Parser::new(&cols, Shape::default(), vec!["NULL".into()]);
        let later = concat!(
            r#"{"id": "x", "new": {"a": 1}, "tags": [1, 2]}"#,
            "\n",
            "not json\n",
            "[1]\n",
        );
        let mut rows = Vec::new();
        let mut rejects = Vec::new();
        let extra = p.parse(
            &format!("{text}{later}"),
            &mut |_, c| rows.push(format!("{c:?}")),
            &mut |l, why, _| rejects.push((l, why)),
        );
        assert_eq!(rows.len(), 4);
        assert!(rows[2].starts_with("[Int(3), Null,"), "{}", rows[2]);
        assert!(rows[3].contains(r#"Str("[1, 2]")"#), "{}", rows[3]);
        assert!(
            rows[3].contains(r#"{\"id\":\"x\",\"new\":{\"a\": 1}}"#),
            "{}",
            rows[3]
        );
        assert_eq!(extra, 2);
        assert_eq!(rejects.len(), 2);
        assert_eq!(rejects[0].0, 5);
    }

    fn key(k: &str) -> Shape {
        Shape {
            source_key: Some(k.into()),
            flatten: false,
        }
    }

    #[test]
    fn source_key() {
        let m = members(
            r#"{"_id": 1, "_source": {"a": {"b": 2}}}"#,
            &key("_source.a"),
        )
        .unwrap();
        assert_eq!(m[0].0, "b");
        assert!(members(r#"{"x": 1}"#, &key("_source")).is_err());
    }

    #[test]
    fn flatten() {
        let shape = Shape {
            source_key: Some("_source".into()),
            flatten: true,
        };
        let line = r#"{"_source": {"id": 1, "user": {"name": "a", "geo": {"lat": 1.5}},
            "tags": [{"x": 1}], "empty": {}, "oid": {"$oid": "ff"}}}"#;
        let m = members(line, &shape).unwrap();
        let got: Vec<(&str, &str)> = m.iter().map(|(k, v)| (k.as_str(), v.get())).collect();
        assert_eq!(
            got,
            [
                ("id", "1"),
                ("user.name", "\"a\""),
                ("user.geo.lat", "1.5"),
                ("tags", r#"[{"x": 1}]"#),
                ("empty", "{}"),
                ("oid", r#"{"$oid": "ff"}"#),
            ]
        );
    }

    #[test]
    fn dates() {
        assert_eq!(iso_millis(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(
            iso_millis(1_577_934_245_678),
            "2020-01-02T03:04:05.678000+00:00"
        );
        assert_eq!(iso_millis(-1000), "1969-12-31T23:59:59+00:00");
        assert!(
            matches!(ext_json(r#"{"$date": {"$numberLong": "0"}}"#), Some(JVal::Str(s)) if s.starts_with("1970"))
        );
        assert!(matches!(ext_json(r#"{"$oid": "abc"}"#), Some(JVal::Str(s)) if s == "abc"));
        assert!(ext_json(r#"{"$a": 1, "$b": 2}"#).is_none());
        assert!(matches!(
            classify(serde_json::from_str::<&RawValue>("{\n  \"$oid\": \"ab\"\n}").unwrap()),
            JVal::Str(s) if s == "ab"
        ));
    }
}
