//! Search in lines of text: any encoding, streamed in blocks, for `sheen grep`.

use std::io::{self, Read};
use std::time::Instant;

use memchr::{memchr, memchr_iter, memrchr};
use sheen_core::compress::read_full;
use sheen_core::decode::Decoder;
use sheen_core::encoding::{self, TextEncoding};

use crate::matcher::Matcher;
use crate::{Error, Mode, Query, Result};

/// Bytes the encoding is detected from.
const SAMPLE: usize = 8 << 20;
const BLOCK: usize = 1 << 20;
/// A longer line is searched in pieces, so memory stays bounded.
const MAX_LINE: usize = 64 << 20;

/// A compiled query for lines.
#[derive(Debug)]
pub struct Grep {
    matcher: Matcher,
    from: Option<TextEncoding>,
}

/// What a search went through, and where the time went.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counts {
    pub lines: u64,
    pub matches: u64,
    /// Bytes read, decompressed.
    pub bytes: u64,
    /// Seconds spent reading and decompressing.
    pub read: f64,
    /// Seconds spent decoding to UTF-8.
    pub decode: f64,
    /// Seconds spent searching and writing.
    pub search: f64,
}

impl Counts {
    /// Adds the counts of another file.
    pub fn add(&mut self, o: &Self) {
        self.lines += o.lines;
        self.matches += o.matches;
        self.bytes += o.bytes;
        self.read += o.read;
        self.decode += o.decode;
        self.search += o.search;
    }
}

/// Where a scan is in the text.
struct Place {
    /// Number of the line the next block starts with.
    line: u64,
    matches: u64,
}

impl Grep {
    /// Compiles `query` ([`Mode::Substring`] or [`Mode::Regex`]). `from` is the encoding of
    /// the text; `None` detects it for each file.
    pub fn new(query: &Query, from: Option<TextEncoding>) -> Result<Self> {
        if query.mode != Mode::Regex && query.terms.iter().any(|t| t.contains(['\n', '\r'])) {
            return Err(Error::Query("a term can't hold a line break".into()));
        }
        Ok(Self {
            matcher: Matcher::new(query)?,
            from,
        })
    }

    /// Searches `r` (already decompressed) and calls `hit(line number, line)` for each line
    /// that matches, in order; `false` stops. Lines end at LF, CRLF or a lone CR. `counts`
    /// is right even if reading fails half way.
    pub fn run(
        &self,
        r: &mut dyn Read,
        counts: &mut Counts,
        hit: &mut dyn FnMut(u64, &str) -> bool,
    ) -> io::Result<()> {
        let t = Instant::now();
        let mut head = vec![0; BLOCK];
        let mut n = read_full(r, &mut head)?;
        if n == BLOCK {
            head.resize(SAMPLE, 0);
            n += read_full(r, &mut head[BLOCK..])?;
        }
        head.truncate(n);
        counts.read += t.elapsed().as_secs_f64();
        let t = Instant::now();
        let st = encoding::scan_bytes(&head, n < SAMPLE, self.from);
        let mut dec = Decoder::new(st.encoding);
        counts.decode += t.elapsed().as_secs_f64();
        // Old Mac text, or a mix: make every lone CR a line end first.
        let lone_cr = st.cr > st.crlf;

        let mut raw = vec![0; BLOCK];
        let mut text = String::new();
        let mut at = Place {
            line: 1,
            matches: 0,
        };
        let mut head = Some(head);
        loop {
            let t = Instant::now();
            let n = match &head {
                Some(h) => h.len(),
                None => read_full(r, &mut raw)?,
            };
            counts.read += t.elapsed().as_secs_f64();
            counts.bytes += n as u64;
            let eof = n == 0;

            let t = Instant::now();
            let old = text.len();
            match head.take() {
                Some(h) => dec.decode(&h, &mut text, false),
                None => dec.decode(&raw[..n], &mut text, eof),
            }
            // A CR at the end may be half of a CRLF: it stays for the next round.
            let mut end = match memrchr(b'\n', &text.as_bytes()[old..]) {
                Some(i) => old + i + 1,
                None if text.len() > MAX_LINE => text.len(),
                None => 0,
            };
            if lone_cr && let Some(i) = memrchr(b'\r', &text.as_bytes()[old..]) {
                let i = old + i;
                if i + 1 < text.len() || eof {
                    end = end.max(i + 1);
                }
            }
            if eof {
                end = text.len();
            }
            let cleaned = lone_cr.then(|| text[..end].replace("\r\n", "\n").replace('\r', "\n"));
            counts.decode += t.elapsed().as_secs_f64();

            let t = Instant::now();
            let before = (at.line, at.matches);
            let go_on = self.block(cleaned.as_deref().unwrap_or(&text[..end]), &mut at, hit);
            counts.lines += at.line - before.0;
            counts.matches += at.matches - before.1;
            let open_end = eof && end > 0 && !text[..end].ends_with(['\n', '\r']);
            counts.lines += u64::from(open_end);
            text.drain(..end);
            counts.search += t.elapsed().as_secs_f64();
            // Reading once more at the end gives 0 again, so an empty head is no special case.
            if eof || !go_on {
                return Ok(());
            }
        }
    }

    /// Where in `line` the first match starts.
    pub fn first_match(&self, line: &str) -> Option<usize> {
        match &self.matcher {
            Matcher::Scan(l) => l.find(line.as_bytes(), 0).map(|m| m.0),
            Matcher::Regex(re) => re.find(line.as_bytes()).map(|m| m.start()),
            _ => None,
        }
    }

    /// Searches whole lines.
    fn block(&self, text: &str, at: &mut Place, hit: &mut dyn FnMut(u64, &str) -> bool) -> bool {
        let b = text.as_bytes();
        let line_end = |from: usize| memchr(b'\n', &b[from..]).map_or(b.len(), |i| from + i);
        let shown = |s: usize, e: usize| {
            let l = &text[s..e];
            l.strip_suffix('\r').unwrap_or(l)
        };
        let mut pos = 0;
        match &self.matcher {
            // One scan over the block; only matching lines are looked at.
            Matcher::Scan(l) => {
                let mut counted = 0;
                while pos < b.len()
                    && let Some((s, _)) = l.find(b, pos)
                {
                    let start = memrchr(b'\n', &b[..s]).map_or(0, |i| i + 1);
                    let end = line_end(s);
                    at.line += memchr_iter(b'\n', &b[counted..start]).count() as u64;
                    counted = start;
                    at.matches += 1;
                    if !hit(at.line, shown(start, end)) {
                        return false;
                    }
                    pos = end + 1;
                }
                at.line += memchr_iter(b'\n', &b[counted..]).count() as u64;
            }
            m => {
                while pos < b.len() {
                    let end = line_end(pos);
                    let line = shown(pos, end);
                    if m.is_match(line.as_bytes()) {
                        at.matches += 1;
                        if !hit(at.line, line) {
                            return false;
                        }
                    }
                    at.line += u64::from(end < b.len());
                    pos = end + 1;
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(q: &str, mode: Mode, ic: bool, data: &[u8]) -> (Vec<(u64, String)>, Counts) {
        let g = Grep::new(&Query::parse(q, mode, ic).unwrap(), None).unwrap();
        let (mut v, mut c) = (Vec::new(), Counts::default());
        g.run(&mut &data[..], &mut c, &mut |n, l| {
            v.push((n, l.to_string()));
            true
        })
        .unwrap();
        assert_eq!(v.len() as u64, c.matches);
        (v, c)
    }

    fn own(v: &[(u64, &str)]) -> Vec<(u64, String)> {
        v.iter().map(|(n, s)| (*n, s.to_string())).collect()
    }

    #[test]
    fn line_ends() {
        for (data, lines) in [
            ("ab\nx\nzab ab\n", 3),
            ("ab\r\nx\r\nzab ab", 3),
            ("ab\rx\rzab ab\r", 3),
            ("ab\rx\r\nzab ab", 3),
        ] {
            for mode in [Mode::Substring, Mode::Regex] {
                let (v, c) = run("ab", mode, false, data.as_bytes());
                assert_eq!(v, own(&[(1, "ab"), (3, "zab ab")]), "{data:?} {mode:?}");
                assert_eq!(c.lines, lines, "{data:?} {mode:?}");
            }
        }
        assert_eq!(run("a", Mode::Substring, false, b"").1.lines, 0);
        assert_eq!(
            run("^$", Mode::Regex, false, b"a\n\nb\n").0,
            own(&[(2, "")])
        );
    }

    #[test]
    fn encodings() {
        let text = "id;имя\n1;Иван Петров\n2;Олена Коваль\n3;Пётр Иванов\n".repeat(20);
        let utf16: Vec<u8> = std::iter::once(0xFEFF)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        for b in [text.clone().into_bytes(), utf16] {
            let (v, c) = run("ИВАН", Mode::Substring, true, &b);
            assert_eq!((v.len(), c.lines), (40, 80));
            assert_eq!(v[1], (4, "3;Пётр Иванов".to_string()));
        }
    }

    /// Blocks end inside lines, characters and CRLFs; the result must not depend on it.
    #[test]
    fn agrees_with_a_naive_search_across_blocks() {
        for eol in ["\n", "\r\n", "\r"] {
            let mut text = String::new();
            let mut want = Vec::new();
            for i in 0..700_000u64 {
                let line = format!("{i};żółw{};x", i * 7919 % 1000);
                if line.contains("żółw77") {
                    want.push((i + 1, line.clone()));
                }
                text += &line;
                text += eol;
            }
            assert!(text.len() > SAMPLE);
            let (v, c) = run("żółw77", Mode::Substring, false, text.as_bytes());
            assert_eq!(c.lines, 700_000);
            assert!(v == want, "{eol:?}");
            assert!(run("żółw77", Mode::Regex, false, text.as_bytes()).0 == want);
        }
    }

    #[test]
    fn stops_when_told() {
        let g = Grep::new(&Query::parse("a", Mode::Substring, false).unwrap(), None).unwrap();
        let mut n = 0;
        g.run(
            &mut &b"a\na\na\n"[..],
            &mut Counts::default(),
            &mut |_, _| {
                n += 1;
                n < 2
            },
        )
        .unwrap();
        assert_eq!(n, 2);
    }
}
