//! The reader side of the pipeline: reads each input (decompressing it), decodes it to UTF-8,
//! drops the preamble, and cuts the text into blocks that end on a record boundary.
//!
//! JSON (an array of records, or values one after another) is rewritten on the way into one
//! record per line, so it is parsed as JSON Lines. Its "line" numbers are then record
//! numbers; `Block::lines` keeps the line each record started on, for the rejects file.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use sheen_core::compress::{self, read_full};
use sheen_core::decode::Decoder;
use sheen_core::{Error, Result};

use super::TextInput;
use super::csv::{Quoted, quoted_end};

/// A piece of decoded text that starts and ends on a record boundary.
#[derive(Debug)]
pub(crate) struct Block {
    /// Position in the stream of blocks, from 0.
    pub(crate) seq: u64,
    /// Index of the input it came from.
    pub(crate) file: usize,
    /// 1-based line number of its first line in that input (record number for JSON).
    pub(crate) first_line: u64,
    /// The line number just past the block: where reading resumes after it.
    pub(crate) end: u64,
    /// JSON: the line in the file each record started on.
    pub(crate) lines: Option<Vec<u64>>,
    pub(crate) text: String,
}

/// Where a record may end.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Cut {
    /// At any line feed.
    Lines,
    /// At a line feed outside a quoted field.
    Quoted {
        delimiter: u8,
        quote: u8,
        columns: usize,
    },
    /// After a whole JSON value (rewritten to one per line).
    Json,
}

#[derive(Debug, Default)]
pub(crate) struct ReadStats {
    pub(crate) replacements: u64,
    pub(crate) forced_cuts: u64,
    pub(crate) secs: f64,
}

/// Reads all `inputs` in order and hands each block to `send`. `send` returns `false` to
/// stop early (the consumer failed).
pub(crate) fn read_all(
    inputs: &[TextInput],
    cut: Cut,
    block_size: usize,
    counter: &Arc<AtomicU64>,
    mut send: impl FnMut(Block) -> bool,
) -> Result<ReadStats> {
    let mut stats = ReadStats::default();
    let mut seq = 0;
    // A quoted field that runs on longer than this is taken to be a stray quote.
    let max_carry = block_size.saturating_mul(8).max(64 << 20);
    let mut raw = vec![0u8; block_size];
    for (file, input) in inputs.iter().enumerate() {
        let path = &input.path;
        let mut opened = compress::open_counted(path, Some(counter.clone()))?;
        let mut dec = Decoder::new(input.encoding);
        if let Cut::Json = cut {
            let mut split = JsonSplit::new(input.skip_lines);
            let mut text = String::new();
            let mut record = input.skip_lines + 1;
            let mut eof = false;
            while !eof {
                let t = Instant::now();
                let n = read_full(&mut opened.reader, &mut raw).map_err(|e| Error::io(path, e))?;
                eof = n == 0;
                dec.decode(&raw[..n], &mut text, eof);
                split.feed(&text);
                text.clear();
                if eof {
                    split.finish();
                }
                stats.secs += t.elapsed().as_secs_f64();
                if split.complete_len() == 0 || !(eof || split.complete_len() >= block_size) {
                    continue;
                }
                let (block_text, lines) = split.take();
                let records = lines.len() as u64;
                let block = Block {
                    seq,
                    file,
                    first_line: record,
                    end: record + records,
                    lines: Some(lines),
                    text: block_text,
                };
                seq += 1;
                record += records;
                if !send(block) {
                    return Ok(stats);
                }
            }
            stats.replacements += dec.replacements();
            continue;
        }
        let mut text = String::new();
        let mut skip = input.skip_lines;
        let mut line = input.skip_lines + 1;
        let mut eof = false;
        while !eof {
            let t = Instant::now();
            let n = read_full(&mut opened.reader, &mut raw).map_err(|e| Error::io(path, e))?;
            eof = n == 0;
            dec.decode(&raw[..n], &mut text, eof);
            if skip > 0 {
                // Drop whole lines: find the end of the last one to skip, then drain once.
                let mut cut = None;
                for i in memchr::memchr_iter(b'\n', text.as_bytes()) {
                    cut = Some(i + 1);
                    skip -= 1;
                    if skip == 0 {
                        break;
                    }
                }
                if eof && skip > 0 {
                    text.clear();
                    skip = 0;
                } else if let Some(c) = cut {
                    text.drain(..c);
                }
            }
            if skip > 0 {
                stats.secs += t.elapsed().as_secs_f64();
                continue;
            }
            let end = if eof {
                text.len()
            } else {
                match last_boundary(text.as_bytes(), cut) {
                    Some(i) => i,
                    None if text.len() > max_carry => {
                        stats.forced_cuts += 1;
                        memchr::memrchr(b'\n', text.as_bytes()).map_or(text.len(), |i| i + 1)
                    }
                    None => 0,
                }
            };
            stats.secs += t.elapsed().as_secs_f64();
            if end == 0 {
                continue;
            }
            let rest = text.split_off(end);
            let block_text = std::mem::replace(&mut text, rest);
            let mut lines = memchr::memchr_iter(b'\n', block_text.as_bytes()).count() as u64;
            if !block_text.ends_with('\n') {
                lines += 1; // the last line has no line feed
            }
            let block = Block {
                seq,
                file,
                first_line: line,
                end: line + lines,
                lines: None,
                text: block_text,
            };
            seq += 1;
            line += lines;
            if !send(block) {
                return Ok(stats);
            }
        }
        stats.replacements += dec.replacements();
    }
    Ok(stats)
}

/// Rewrites JSON text to one value per line: the elements of a top-level array, or the
/// values of a file that holds several, one after another. Line breaks inside a value become
/// spaces (outside strings they are only whitespace; inside, they are invalid anyway).
#[derive(Debug)]
pub(crate) struct JsonSplit {
    in_array: bool,
    in_record: bool,
    scalar: bool,
    in_str: bool,
    esc: bool,
    depth: u32,
    /// Line of the file being read, 1-based.
    line: u64,
    out: String,
    /// Bytes of `out` that hold whole records.
    complete: usize,
    /// Start line of each record in `out`.
    lines: Vec<u64>,
    /// Start of the record being read, in `out`.
    start: usize,
    /// Records still to drop (resume).
    skip: u64,
}

impl JsonSplit {
    pub(crate) fn new(skip: u64) -> Self {
        Self {
            in_array: false,
            in_record: false,
            scalar: false,
            in_str: false,
            esc: false,
            depth: 0,
            line: 1,
            out: String::new(),
            complete: 0,
            lines: Vec::new(),
            start: 0,
            skip,
        }
    }

    pub(crate) fn feed(&mut self, text: &str) {
        let b = text.as_bytes();
        let mut run = 0;
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if !self.in_record {
                match c {
                    b'\n' => self.line += 1,
                    b' ' | b'\t' | b'\r' | b',' => {}
                    b'[' if !self.in_array => self.in_array = true,
                    b']' if self.in_array => self.in_array = false,
                    _ => {
                        self.in_record = true;
                        self.start = self.out.len();
                        self.lines.push(self.line);
                        run = i;
                        match c {
                            b'{' | b'[' => self.depth = 1,
                            b'"' => {
                                self.scalar = true;
                                self.in_str = true;
                            }
                            _ => self.scalar = true,
                        }
                    }
                }
                i += 1;
                continue;
            }
            if self.in_str {
                if self.esc {
                    self.esc = false;
                } else if c == b'\\' {
                    self.esc = true;
                } else if c == b'"' {
                    self.in_str = false;
                } else if c == b'\n' || c == b'\r' {
                    self.out.push_str(&text[run..i]);
                    self.out.push(' ');
                    run = i + 1;
                    self.line += u64::from(c == b'\n');
                }
                i += 1;
                continue;
            }
            if self.scalar {
                if matches!(c, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'[' | b'{') {
                    self.out.push_str(&text[run..i]);
                    self.end_record();
                    continue; // `c` is read again, outside the record
                }
                if c == b'"' {
                    self.in_str = true;
                }
                i += 1;
                continue;
            }
            match c {
                b'"' => self.in_str = true,
                b'{' | b'[' => self.depth += 1,
                b'}' | b']' => {
                    self.depth -= 1;
                    if self.depth == 0 {
                        self.out.push_str(&text[run..=i]);
                        self.end_record();
                    }
                }
                b'\n' | b'\r' => {
                    self.out.push_str(&text[run..i]);
                    self.out.push(' ');
                    run = i + 1;
                    self.line += u64::from(c == b'\n');
                }
                _ => {}
            }
            i += 1;
        }
        if self.in_record {
            self.out.push_str(&text[run..]);
        }
    }

    /// At the end of the file: a value cut short is still a record (it will be rejected).
    pub(crate) fn finish(&mut self) {
        if self.in_record {
            self.end_record();
        }
    }

    fn end_record(&mut self) {
        self.in_record = false;
        self.scalar = false;
        self.in_str = false;
        self.esc = false;
        self.depth = 0;
        if self.skip > 0 {
            self.skip -= 1;
            self.out.truncate(self.start);
            self.lines.pop();
        } else {
            self.out.push('\n');
            self.complete = self.out.len();
        }
    }

    pub(crate) fn complete_len(&self) -> usize {
        self.complete
    }

    /// The whole records read so far, and their start lines.
    pub(crate) fn take(&mut self) -> (String, Vec<u64>) {
        let rest = self.out.split_off(self.complete);
        let text = std::mem::replace(&mut self.out, rest);
        let n = memchr::memchr_iter(b'\n', text.as_bytes()).count();
        let later = self.lines.split_off(n);
        let lines = std::mem::replace(&mut self.lines, later);
        self.start -= self.complete.min(self.start);
        self.complete = 0;
        (text, lines)
    }
}

/// The end (just past the line feed) of the last complete record in `text`, which starts on
/// a record boundary.
fn last_boundary(text: &[u8], cut: Cut) -> Option<usize> {
    let (delimiter, quote, columns) = match cut {
        Cut::Lines | Cut::Json => return memchr::memrchr(b'\n', text).map(|i| i + 1),
        Cut::Quoted {
            delimiter,
            quote,
            columns,
        } => (delimiter, quote, columns),
    };
    let mut last = None;
    let mut i = 0;
    loop {
        // At the start of a field.
        if text.get(i) == Some(&quote) {
            match quoted_end(text, i, Some(delimiter), quote, columns, false) {
                Quoted::Closed(j) => i = j + 1,
                Quoted::Stray => {}
                Quoted::More => return last,
            }
        }
        match memchr::memchr3(delimiter, b'\n', b'\r', &text[i..]) {
            Some(k) => i += k + 1,
            None => return last,
        }
        if text[i - 1] == b'\n' {
            last = Some(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const Q: Cut = Cut::Quoted {
        delimiter: b',',
        quote: b'"',
        columns: 2,
    };

    #[test]
    fn boundaries() {
        assert_eq!(last_boundary(b"a,b\nc,d\ne", Cut::Lines), Some(8));
        assert_eq!(last_boundary(b"a,b\nc,\"x\ny\"\nz", Q), Some(12));
        // Inside an open quote: the last boundary is before it.
        assert_eq!(last_boundary(b"a,b\nc,\"x\ny", Q), Some(4));
        // A doubled quote stays inside the field.
        assert_eq!(last_boundary(b"\"a\"\"\nb\"\nc", Q), Some(8));
        // A quote inside an unquoted field is a plain character.
        assert_eq!(last_boundary(b"ab\"c\nd", Q), Some(5));
        assert_eq!(last_boundary(b"abc", Q), None);
    }

    fn blocks(data: &[u8], skip: u64, cut: Cut, size: usize) -> Vec<Block> {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.csv");
        std::fs::write(&p, data).unwrap();
        let input = TextInput {
            path: p,
            encoding: sheen_core::encoding::TextEncoding::Utf8,
            skip_lines: skip,
        };
        let mut out = Vec::new();
        read_all(&[input], cut, size, &Arc::default(), |b| {
            out.push(b);
            true
        })
        .unwrap();
        out
    }

    #[test]
    fn small_blocks_never_split_a_record() {
        let mut data = String::from("junk\nmore junk\nh1,h2\n");
        for i in 0..500 {
            data += &format!("{i},\"multi\nline {i}\"\n");
        }
        let b = blocks(data.as_bytes(), 3, Q, 64);
        assert!(b.len() > 10);
        let joined: String = b.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(joined, data.splitn(4, '\n').nth(3).unwrap());
        for (k, blk) in b.iter().enumerate() {
            assert_eq!(blk.seq, k as u64);
            assert!(blk.text.starts_with(|c: char| c.is_ascii_digit()));
            assert!(blk.text.ends_with('\n'));
            // Line numbers: every record takes two lines, and data starts on line 4.
            let first: u64 = blk.text.split(',').next().unwrap().parse().unwrap();
            assert_eq!(blk.first_line, 4 + first * 2);
        }
    }

    fn json(text: &str, skip: u64, pieces: usize) -> (String, Vec<u64>) {
        let mut s = JsonSplit::new(skip);
        let chars: Vec<char> = text.chars().collect();
        let size = chars.len().div_ceil(pieces).max(1);
        let (mut out, mut lines) = (String::new(), Vec::new());
        for c in chars.chunks(size) {
            s.feed(&c.iter().collect::<String>());
            let (t, l) = s.take();
            out += &t;
            lines.extend(l);
        }
        s.finish();
        let (t, l) = s.take();
        out += &t;
        lines.extend(l);
        (out, lines)
    }

    #[test]
    fn json_records_one_per_line() {
        let text = "[\n  {\"a\": 1,\n   \"b\": \"x]}\\\"\"},\n  {\"a\": [2, {\"c\": 3}]}, 7, \"s\" ,\n  null\n]\n";
        let want = "{\"a\": 1,    \"b\": \"x]}\\\"\"}\n{\"a\": [2, {\"c\": 3}]}\n7\n\"s\"\nnull\n";
        for pieces in [1, 3, 7, text.len()] {
            let (out, lines) = json(text, 0, pieces);
            assert_eq!(out, want, "{pieces} pieces");
            assert_eq!(lines, [2, 4, 4, 4, 5]);
        }
        // Concatenated values, pretty-printed, and a resume that skips two records.
        let text = "{\n \"a\": 1\n}\n{\"a\": 2}{\"a\": 3}\n\n{\"a\":\n4}";
        assert_eq!(
            json(text, 0, 4).0,
            "{  \"a\": 1 }\n{\"a\": 2}\n{\"a\": 3}\n{\"a\": 4}\n"
        );
        let (out, lines) = json(text, 2, 5);
        assert_eq!(out, "{\"a\": 3}\n{\"a\": 4}\n");
        assert_eq!(lines, [4, 6]);
        // Cut short: the last value is still handed on, to be rejected.
        assert_eq!(json("[{\"a\": 1}, {\"a\"", 0, 2).0, "{\"a\": 1}\n{\"a\"\n");
    }

    #[test]
    fn block_ends_count_an_unterminated_last_line() {
        let b = blocks(b"a\nb\nc", 0, Cut::Lines, 1024);
        assert_eq!(b.first().unwrap().first_line, 1);
        assert_eq!(b.last().unwrap().end, 4);
        let b = blocks(b"a\nb\n", 1, Cut::Lines, 1024);
        assert_eq!((b[0].first_line, b[0].end), (2, 3));
    }

    #[test]
    fn skip_past_the_end() {
        assert!(blocks(b"a\nb\n", 5, Cut::Lines, 1024).is_empty());
    }

    /// However the text is cut into blocks, dirty quotes are read the same way.
    #[test]
    fn dirty_quotes_dont_depend_on_blocks() {
        use crate::convert::csv::{Counts, Delimited};
        let d = Delimited {
            delimiter: Some(b','),
            quote: Some(b'"'),
            columns: 3,
            header: None,
            comment: None,
            nulls: vec![],
        };
        let parse = |text: &str, out: &mut Vec<Vec<Option<String>>>| {
            d.records(text, &mut Counts::default(), &mut |_, _, f| {
                out.push(
                    f.iter()
                        .map(|v| v.as_ref().map(ToString::to_string))
                        .collect(),
                );
            });
        };
        let cut = Cut::Quoted {
            delimiter: b',',
            quote: b'"',
            columns: 3,
        };
        const LINES: [&str; 10] = [
            "1,\"open,b\n",
            "1,b,\"open\n",
            "\"a\" b,c,d\n",
            "1,24\",x\n",
            "1,x,24\"\n",
            "1,\"two\nlines, here\",x\n",
            "\"q\"\"q\",\"\",\"z\" \n",
            "junk\n",
            "\n",
            "1,2,3,4\r\n",
        ];
        let mut seed = 3u64;
        let mut rnd = |n: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(12345);
            (seed >> 33) as usize % n
        };
        for _ in 0..300 {
            let mut text = String::new();
            for _ in 0..rnd(150) {
                text += if rnd(4) == 0 {
                    LINES[rnd(10)]
                } else {
                    "7,x,y\n"
                };
            }
            let mut want = Vec::new();
            parse(&text, &mut want);
            for size in [1, 40, 333] {
                let mut got = Vec::new();
                for b in blocks(text.as_bytes(), 0, cut, size) {
                    parse(&b.text, &mut got);
                }
                assert_eq!(got, want, "size {size}: {text:?}");
            }
        }
    }
}
