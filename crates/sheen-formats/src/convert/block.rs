//! The reader side of the pipeline: reads each input (decompressing it), decodes it to UTF-8,
//! drops the preamble, and cuts the text into blocks that end on a record boundary.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use sheen_core::compress::{self, read_full};
use sheen_core::decode::Decoder;
use sheen_core::{Error, Result};

use super::TextInput;

/// A piece of decoded text that starts and ends on a record boundary.
#[derive(Debug)]
pub(crate) struct Block {
    /// Position in the stream of blocks, from 0.
    pub(crate) seq: u64,
    /// Index of the input it came from.
    pub(crate) file: usize,
    /// 1-based line number of its first line in that input.
    pub(crate) first_line: u64,
    pub(crate) text: String,
}

/// Where a record may end.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Cut {
    /// At any line feed.
    Lines,
    /// At a line feed outside a quoted field.
    Quoted { delimiter: u8, quote: u8 },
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
        let mut text = String::new();
        let mut skip = input.skip_lines;
        let mut line = input.skip_lines + 1;
        let mut eof = false;
        while !eof {
            let t = Instant::now();
            let n = read_full(&mut opened.reader, &mut raw).map_err(|e| Error::io(path, e))?;
            eof = n == 0;
            dec.decode(&raw[..n], &mut text, eof);
            while skip > 0 {
                match memchr::memchr(b'\n', text.as_bytes()) {
                    Some(i) => {
                        text.drain(..=i);
                        skip -= 1;
                    }
                    None if eof => {
                        text.clear();
                        skip = 0;
                    }
                    None => break,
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
            let lines = memchr::memchr_iter(b'\n', block_text.as_bytes()).count() as u64;
            let block = Block {
                seq,
                file,
                first_line: line,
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

/// The end (just past the line feed) of the last complete record in `text`, which starts on
/// a record boundary.
fn last_boundary(text: &[u8], cut: Cut) -> Option<usize> {
    let (delimiter, quote) = match cut {
        Cut::Lines => return memchr::memrchr(b'\n', text).map(|i| i + 1),
        Cut::Quoted { delimiter, quote } => (delimiter, quote),
    };
    #[derive(Clone, Copy, PartialEq)]
    enum S {
        Start,
        Field,
        Quoted,
        AfterQuote,
    }
    let mut s = S::Start;
    let mut last = None;
    let mut i = 0;
    while i < text.len() {
        let b = text[i];
        match s {
            S::Quoted => {
                // Jump to the next quote.
                match memchr::memchr(quote, &text[i..]) {
                    Some(k) => {
                        i += k + 1;
                        s = S::AfterQuote;
                    }
                    None => return last,
                }
                continue;
            }
            S::Start if b == quote => s = S::Quoted,
            S::AfterQuote if b == quote => s = S::Quoted,
            _ if b == delimiter => s = S::Start,
            _ if b == b'\n' => {
                s = S::Start;
                last = Some(i + 1);
            }
            _ => s = S::Field,
        }
        i += 1;
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    const Q: Cut = Cut::Quoted {
        delimiter: b',',
        quote: b'"',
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

    #[test]
    fn skip_past_the_end() {
        assert!(blocks(b"a\nb\n", 5, Cut::Lines, 1024).is_empty());
    }
}
