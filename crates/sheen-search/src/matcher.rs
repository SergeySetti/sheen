//! Matchers: which values of a string array match the query.
//!
//! Substring search runs one scan over the array's whole value buffer, not one call per value,
//! and maps match positions back to values through the offsets (docs/PLAN.md §3, Search).

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, Input, MatchKind};
use arrow::array::{Array, GenericByteArray, OffsetSizeTrait};
use arrow::datatypes::{ArrowNativeType, ByteArrayType};
use regex::bytes::{Regex, RegexBuilder};

use crate::{Error, Mode, Query, Result};

/// A compiled query.
#[derive(Debug)]
pub(crate) enum Matcher {
    /// Literal terms found anywhere in a value, scanned over the whole value buffer.
    Scan(Literal),
    /// A regular expression, run on each value (anchors apply per value).
    Regex(Regex),
    /// Whole-value equality.
    Exact(Terms),
    /// The value starts with a term.
    Prefix(Terms),
}

/// A literal search over a buffer: Aho-Corasick, or a regex of escaped terms for `-i` with
/// non-ASCII terms (Unicode simple case folding).
#[derive(Debug)]
pub(crate) enum Literal {
    Ac(AhoCorasick),
    Re(Regex),
}

impl Literal {
    /// The first match in `hay[from..]`, as (start, end).
    pub(crate) fn find(&self, hay: &[u8], from: usize) -> Option<(usize, usize)> {
        match self {
            Self::Ac(ac) => ac
                .find(Input::new(hay).range(from..))
                .map(|m| (m.start(), m.end())),
            Self::Re(re) => re.find_at(hay, from).map(|m| (m.start(), m.end())),
        }
    }

    fn is_match(&self, value: &[u8]) -> bool {
        match self {
            Self::Ac(ac) => ac.is_match(value),
            Self::Re(re) => re.is_match(value),
        }
    }
}

/// Terms for exact and prefix matches.
#[derive(Debug)]
pub(crate) struct Terms {
    terms: Vec<Vec<u8>>,
    /// ASCII case folding (all terms are ASCII).
    fold: bool,
    /// `-i` with a non-ASCII term: an anchored regex does the work.
    re: Option<Regex>,
}

impl Terms {
    fn new(q: &Query, anchored_end: bool) -> Result<Self> {
        let ascii = q.terms.iter().all(|t| t.is_ascii());
        let re = if q.ignore_case && !ascii {
            let alt = alternation(&q.terms);
            let pat = if anchored_end {
                format!(r"\A(?:{alt})\z")
            } else {
                format!(r"\A(?:{alt})")
            };
            Some(build_regex(&pat, true)?)
        } else {
            None
        };
        Ok(Self {
            terms: q.terms.iter().map(|t| t.as_bytes().to_vec()).collect(),
            fold: q.ignore_case,
            re,
        })
    }

    fn exact(&self, v: &[u8]) -> bool {
        if let Some(re) = &self.re {
            return re.is_match(v);
        }
        self.terms.iter().any(|t| {
            t.len() == v.len()
                && if self.fold {
                    t.eq_ignore_ascii_case(v)
                } else {
                    t == v
                }
        })
    }

    fn prefix(&self, v: &[u8]) -> bool {
        if let Some(re) = &self.re {
            return re.is_match(v);
        }
        self.terms.iter().any(|t| {
            v.len() >= t.len()
                && if self.fold {
                    t.eq_ignore_ascii_case(&v[..t.len()])
                } else {
                    v.starts_with(t)
                }
        })
    }

    /// The terms as given (for statistics and bloom filters).
    pub(crate) fn raw(&self) -> &[Vec<u8>] {
        &self.terms
    }
}

fn alternation(terms: &[String]) -> String {
    terms
        .iter()
        .map(|t| regex::escape(t))
        .collect::<Vec<_>>()
        .join("|")
}

fn build_regex(pattern: &str, ignore_case: bool) -> Result<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .size_limit(256 << 20)
        .build()
        .map_err(|e| Error::Query(format!("bad regular expression: {e}")))
}

impl Matcher {
    pub(crate) fn new(q: &Query) -> Result<Self> {
        if q.terms.is_empty() {
            return Err(Error::Query("empty query".into()));
        }
        Ok(match q.mode {
            Mode::Regex => Self::Regex(build_regex(&q.terms[0], q.ignore_case)?),
            Mode::Exact => Self::Exact(Terms::new(q, true)?),
            Mode::Prefix => Self::Prefix(Terms::new(q, false)?),
            Mode::Substring => {
                if q.ignore_case && !q.terms.iter().all(|t| t.is_ascii()) {
                    Self::Scan(Literal::Re(build_regex(&alternation(&q.terms), true)?))
                } else {
                    let ac = AhoCorasickBuilder::new()
                        .match_kind(MatchKind::Standard)
                        .ascii_case_insensitive(q.ignore_case)
                        .build(&q.terms)
                        .map_err(|e| Error::Query(format!("query too large: {e}")))?;
                    Self::Scan(Literal::Ac(ac))
                }
            }
        })
    }

    /// Exact and prefix terms, for row-group pruning.
    pub(crate) fn terms(&self) -> Option<&Terms> {
        match self {
            Self::Exact(t) | Self::Prefix(t) => Some(t),
            _ => None,
        }
    }

    /// Does one value match?
    pub(crate) fn is_match(&self, v: &[u8]) -> bool {
        match self {
            Self::Scan(l) => l.is_match(v),
            Self::Regex(re) => re.is_match(v),
            Self::Exact(t) => t.exact(v),
            Self::Prefix(t) => t.prefix(v),
        }
    }

    /// Calls `hit(i)` once for each value `i` of `a` that matches, in order. Nulls are passed
    /// too when their (usually empty) bytes match; the caller drops them.
    pub(crate) fn each_hit<T: ByteArrayType>(
        &self,
        a: &GenericByteArray<T>,
        hit: &mut impl FnMut(usize),
    ) {
        match self {
            Self::Scan(l) => scan(l, a.value_offsets(), a.value_data(), hit),
            _ => {
                let offs = a.value_offsets();
                let data = a.value_data();
                for i in 0..a.len() {
                    let (s, e) = (offs[i].as_usize(), offs[i + 1].as_usize());
                    if self.is_match(&data[s..e]) {
                        hit(i);
                    }
                }
            }
        }
    }
}

/// One literal scan over the value buffer. A match that starts in value `r` and ends inside
/// it is a hit for `r`, and the scan goes on after `r`. A match that runs past the end of `r`
/// joins two values, so `r` is checked on its own and the scan goes on after `r`.
fn scan<O: OffsetSizeTrait>(l: &Literal, offsets: &[O], data: &[u8], hit: &mut impl FnMut(usize)) {
    let n = offsets.len() - 1;
    if n == 0 {
        return;
    }
    let first = offsets[0].as_usize();
    let last = offsets[n].as_usize();
    let hay = &data[..last];
    let mut pos = first;
    // `r` only moves forward, so finding the value of a match is a short forward search.
    let mut r = 0;
    while pos < last {
        let Some((s, e)) = l.find(hay, pos) else {
            break;
        };
        // The value that holds byte `s`: the last r with offsets[r] <= s < offsets[r + 1].
        // (Empty values are skipped over: they hold no bytes.)
        r += offsets[r + 1..=n].partition_point(|o| o.as_usize() <= s);
        let end = offsets[r + 1].as_usize();
        if e <= end || l.is_match(&hay[offsets[r].as_usize()..end]) {
            hit(r);
        }
        pos = end;
        r += 1;
        if r >= n {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use arrow::array::StringArray;

    use super::*;

    fn q(terms: &[&str], mode: Mode, ignore_case: bool) -> Query {
        Query {
            terms: terms.iter().map(|s| s.to_string()).collect(),
            mode,
            ignore_case,
        }
    }

    fn hits(m: &Matcher, a: &StringArray) -> Vec<usize> {
        let mut v = Vec::new();
        m.each_hit(a, &mut |i| v.push(i));
        v
    }

    fn naive(a: &StringArray, f: impl Fn(&str) -> bool) -> Vec<usize> {
        (0..a.len()).filter(|&i| f(a.value(i))).collect()
    }

    #[test]
    fn matches_never_join_two_values() {
        let a = StringArray::from(vec!["xa", "bab", "", "ab", "a", "b", "zzab"]);
        let m = Matcher::new(&q(&["ab"], Mode::Substring, false)).unwrap();
        assert_eq!(hits(&m, &a), vec![1, 3, 6]);
        let m = Matcher::new(&q(&["aba"], Mode::Substring, false)).unwrap();
        assert_eq!(hits(&m, &a), Vec::<usize>::new());
        // A match across values first, then a real one later in the same value.
        let a = StringArray::from(vec!["qa", "bxxab", "c"]);
        let m = Matcher::new(&q(&["abc", "ab"], Mode::Substring, false)).unwrap();
        assert_eq!(hits(&m, &a), vec![1]);
    }

    #[test]
    fn scan_agrees_with_a_naive_search() {
        // Every short string over {a, b}, many layouts, several queries.
        let mut words = vec![String::new()];
        for len in 1..=4 {
            for k in 0..(1u32 << len) {
                words.push(
                    (0..len)
                        .map(|i| if k >> i & 1 == 1 { 'a' } else { 'b' })
                        .collect(),
                );
            }
        }
        for start in 0..words.len() {
            let mut vals: Vec<&str> = Vec::new();
            for k in 0..12 {
                vals.push(&words[(start * 7 + k * 5) % words.len()]);
            }
            let a = StringArray::from(vals.clone());
            // A sliced array: offsets don't start at 0.
            let sliced = a.slice(3, 6);
            for terms in [
                vec!["ab"],
                vec!["aa", "bab"],
                vec!["abba", "b"],
                vec!["aba"],
            ] {
                let m = Matcher::new(&q(&terms, Mode::Substring, false)).unwrap();
                let f = |v: &str| terms.iter().any(|t| v.contains(t));
                assert_eq!(hits(&m, &a), naive(&a, f), "{vals:?} {terms:?}");
                assert_eq!(hits(&m, &sliced), naive(&sliced, f), "{vals:?} {terms:?}");
            }
        }
    }

    #[test]
    fn case_folding() {
        let a = StringArray::from(vec!["John@Gmail.com", "ОЛЕНА", "олена", "x"]);
        let m = Matcher::new(&q(&["gmail"], Mode::Substring, true)).unwrap();
        assert_eq!(hits(&m, &a), vec![0]);
        let m = Matcher::new(&q(&["Олена"], Mode::Substring, true)).unwrap();
        assert_eq!(hits(&m, &a), vec![1, 2]);
        let m = Matcher::new(&q(&["Олена"], Mode::Substring, false)).unwrap();
        assert_eq!(hits(&m, &a), Vec::<usize>::new());
        let m = Matcher::new(&q(&["john@gmail.com"], Mode::Exact, true)).unwrap();
        assert_eq!(hits(&m, &a), vec![0]);
        let m = Matcher::new(&q(&["олена"], Mode::Exact, true)).unwrap();
        assert_eq!(hits(&m, &a), vec![1, 2]);
        let m = Matcher::new(&q(&["ол"], Mode::Prefix, true)).unwrap();
        assert_eq!(hits(&m, &a), vec![1, 2]);
    }

    #[test]
    fn exact_prefix_and_regex() {
        let a = StringArray::from(vec!["abc", "ab", "xabc", "abcd"]);
        let m = Matcher::new(&q(&["abc"], Mode::Exact, false)).unwrap();
        assert_eq!(hits(&m, &a), vec![0]);
        let m = Matcher::new(&q(&["abc", "ab"], Mode::Prefix, false)).unwrap();
        assert_eq!(hits(&m, &a), vec![0, 1, 3]);
        // Anchors apply to each value, not to the buffer.
        let m = Matcher::new(&q(&["^abc"], Mode::Regex, false)).unwrap();
        assert_eq!(hits(&m, &a), vec![0, 3]);
        let m = Matcher::new(&q(&["c$"], Mode::Regex, false)).unwrap();
        assert_eq!(hits(&m, &a), vec![0, 2]);
        assert!(Matcher::new(&q(&["("], Mode::Regex, false)).is_err());
    }
}
