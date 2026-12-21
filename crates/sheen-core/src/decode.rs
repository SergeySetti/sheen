//! Streaming decoder from any supported encoding to UTF-8. Bytes that don't decode become
//! U+FFFD, and each one added is counted.

use encoding_rs::DecoderResult;

use crate::encoding::TextEncoding;

/// Decodes chunks of bytes into UTF-8 text.
pub struct Decoder {
    inner: Inner,
    replacements: u64,
}

enum Inner {
    Rs(encoding_rs::Decoder),
    Utf32 {
        le: bool,
        pending: Vec<u8>,
        at_start: bool,
    },
}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder")
            .field("replacements", &self.replacements)
            .finish_non_exhaustive()
    }
}

impl Decoder {
    /// A decoder for `enc`. A byte order mark that matches `enc` is dropped.
    pub fn new(enc: TextEncoding) -> Self {
        let inner = match enc {
            TextEncoding::Utf32Le | TextEncoding::Utf32Be => Inner::Utf32 {
                le: enc == TextEncoding::Utf32Le,
                pending: Vec::new(),
                at_start: true,
            },
            TextEncoding::Legacy(e) => Inner::Rs(e.new_decoder_without_bom_handling()),
            _ => Inner::Rs(enc.rs().new_decoder_with_bom_removal()),
        };
        Self {
            inner,
            replacements: 0,
        }
    }

    /// U+FFFD characters this decoder put in for bytes that didn't decode.
    pub fn replacements(&self) -> u64 {
        self.replacements
    }

    /// Decodes `src` and appends the text to `dst`. Pass `last = true` with the final chunk
    /// (it may be empty) so that a sequence cut off at the end is reported.
    pub fn decode(&mut self, src: &[u8], dst: &mut String, last: bool) {
        match &mut self.inner {
            Inner::Rs(d) => {
                let mut src = src;
                loop {
                    let need = d
                        .max_utf8_buffer_length_without_replacement(src.len())
                        .unwrap_or(src.len() * 3 + 16);
                    dst.reserve(need.max(16));
                    let (res, read) = d.decode_to_string_without_replacement(src, dst, last);
                    src = &src[read..];
                    match res {
                        DecoderResult::InputEmpty => break,
                        DecoderResult::OutputFull => {}
                        DecoderResult::Malformed(_, _) => {
                            dst.push('\u{FFFD}');
                            self.replacements += 1;
                        }
                    }
                }
            }
            Inner::Utf32 {
                le,
                pending,
                at_start,
            } => {
                pending.extend_from_slice(src);
                let whole = pending.len() / 4 * 4;
                dst.reserve(whole);
                for &b in pending[..whole].as_chunks::<4>().0 {
                    let v = if *le {
                        u32::from_le_bytes(b)
                    } else {
                        u32::from_be_bytes(b)
                    };
                    if std::mem::take(at_start) && v == 0xFEFF {
                        continue;
                    }
                    match char::from_u32(v) {
                        Some(c) => dst.push(c),
                        None => {
                            dst.push('\u{FFFD}');
                            self.replacements += 1;
                        }
                    }
                }
                pending.drain(..whole);
                if last && !pending.is_empty() {
                    pending.clear();
                    dst.push('\u{FFFD}');
                    self.replacements += 1;
                }
            }
        }
    }
}

/// Decoded lines of a byte stream. Lines end at LF, CRLF or a lone CR; the line ends are
/// not part of the lines.
pub struct Lines<R> {
    reader: R,
    dec: Decoder,
    buf: String,
    chunk: Vec<u8>,
    eof: bool,
}

impl<R> std::fmt::Debug for Lines<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lines")
            .field("eof", &self.eof)
            .finish_non_exhaustive()
    }
}

impl<R: std::io::Read> Lines<R> {
    /// Lines of `reader`, decoded from `enc`.
    pub fn new(reader: R, enc: TextEncoding) -> Self {
        Self {
            reader,
            dec: Decoder::new(enc),
            buf: String::new(),
            chunk: vec![0; 64 << 10],
            eof: false,
        }
    }

    /// U+FFFD characters put in so far.
    pub fn replacements(&self) -> u64 {
        self.dec.replacements()
    }

    fn take_line(&mut self) -> Option<String> {
        let i = self.buf.find(['\n', '\r'])?;
        let (end, skip) = if self.buf.as_bytes()[i] == b'\r' {
            match self.buf.as_bytes().get(i + 1) {
                Some(b'\n') => (i, 2),
                Some(_) => (i, 1),
                // A CR at the end of the buffer: wait to see whether LF follows.
                None if !self.eof => return None,
                None => (i, 1),
            }
        } else {
            (i, 1)
        };
        let line = self.buf[..end].to_string();
        self.buf.drain(..end + skip);
        Some(line)
    }
}

impl<R: std::io::Read> Iterator for Lines<R> {
    type Item = std::io::Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(l) = self.take_line() {
                return Some(Ok(l));
            }
            if self.eof {
                if self.buf.is_empty() {
                    return None;
                }
                return Some(Ok(std::mem::take(&mut self.buf)));
            }
            let n = match self.reader.read(&mut self.chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Some(Err(e)),
            };
            self.eof = n == 0;
            let (chunk, buf) = (&self.chunk[..n], &mut self.buf);
            self.dec.decode(chunk, buf, n == 0);
        }
    }
}

/// Decodes a whole byte slice; returns the text and the number of U+FFFD put in.
pub fn decode_all(enc: TextEncoding, bytes: &[u8]) -> (String, u64) {
    let mut d = Decoder::new(enc);
    let mut s = String::new();
    d.decode(bytes, &mut s, true);
    (s, d.replacements())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_bad_bytes_are_counted() {
        let (s, n) = decode_all(TextEncoding::Utf8, b"a\xffb\xe2\x82c\xc3");
        assert_eq!(s, "a\u{FFFD}b\u{FFFD}c\u{FFFD}");
        assert_eq!(n, 3);
    }

    #[test]
    fn utf8_bom_is_dropped() {
        assert_eq!(
            decode_all(TextEncoding::Utf8, b"\xef\xbb\xbfhi"),
            ("hi".into(), 0)
        );
    }

    #[test]
    fn chunk_boundaries_inside_a_character() {
        let text = "Привіт, світ\n".repeat(50);
        for enc in [
            TextEncoding::Utf8,
            TextEncoding::Utf16Le,
            TextEncoding::Utf16Be,
            TextEncoding::Utf32Le,
            TextEncoding::Utf32Be,
        ] {
            let bytes = crate::encoding::encode_for_tests(enc, &text);
            for chunk in [1, 3, 7, 64] {
                let mut d = Decoder::new(enc);
                let mut s = String::new();
                for c in bytes.chunks(chunk) {
                    d.decode(c, &mut s, false);
                }
                d.decode(&[], &mut s, true);
                assert_eq!(s, text, "{enc:?} chunk {chunk}");
                assert_eq!(d.replacements(), 0);
            }
        }
    }

    #[test]
    fn utf16_bom_dropped_and_odd_tail_reported() {
        let (s, n) = decode_all(TextEncoding::Utf16Le, b"\xff\xfeh\x00i\x00x");
        assert_eq!(s, "hi\u{FFFD}");
        assert_eq!(n, 1);
    }

    #[test]
    fn utf32() {
        let (s, n) = decode_all(
            TextEncoding::Utf32Le,
            b"\xff\xfe\x00\x00h\x00\x00\x00\x00\x00\x11\x00z",
        );
        assert_eq!(s, "h\u{FFFD}\u{FFFD}");
        assert_eq!(n, 2);
    }

    #[test]
    fn lines_split_on_every_line_end() {
        let src = "a\r\nб\nc\rd\r\n\re".repeat(3);
        let bytes = crate::encoding::encode_for_tests(TextEncoding::Utf16Le, &src);
        // A tiny reader that returns one byte at a time, to cut CRLF and characters apart.
        struct OneByte<'a>(&'a [u8]);
        impl std::io::Read for OneByte<'_> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                let Some((&first, rest)) = self.0.split_first() else {
                    return Ok(0);
                };
                b[0] = first;
                self.0 = rest;
                Ok(1)
            }
        }
        let got: Vec<String> = Lines::new(OneByte(&bytes), TextEncoding::Utf16Le)
            .map(Result::unwrap)
            .collect();
        let want: Vec<&str> = "a,б,c,d,,ea,б,c,d,,ea,б,c,d,,e".split(',').collect();
        assert_eq!(got, want);
    }

    #[test]
    fn legacy() {
        let enc = TextEncoding::from_label("cp1251").unwrap();
        assert_eq!(
            decode_all(enc, b"\xcf\xf0\xe8\xe2\xe5\xf2"),
            ("Привет".into(), 0)
        );
    }
}
