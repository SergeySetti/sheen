//! Encoding detection: byte order marks, UTF-16 without a BOM (by NUL parity), strict UTF-8
//! validation with the offsets of invalid sequences, and a code page guess (`chardetng`) for
//! text that is not UTF-8.
//!
//! Big plain files are sampled: half of the sample from the start, the other half from 8
//! spots spread over the file. Compressed files can't seek, so their sample is the start of
//! the decompressed stream. `full` scans every byte.

use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::path::Path;

use encoding_rs::Encoding;
use serde::Serialize;

use crate::compress::{self, Compression, read_full};
use crate::decode;
use crate::{Error, Result};

/// Default sample size: 8 MiB.
pub const DEFAULT_SAMPLE: u64 = 8 << 20;

/// A text encoding sheen can decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    /// UTF-8 (also plain ASCII).
    Utf8,
    /// UTF-16, little endian.
    Utf16Le,
    /// UTF-16, big endian.
    Utf16Be,
    /// UTF-32, little endian.
    Utf32Le,
    /// UTF-32, big endian.
    Utf32Be,
    /// An 8-bit code page, such as windows-1251 or KOI8-R.
    Legacy(&'static Encoding),
}

impl TextEncoding {
    /// Looks up an encoding by name: WHATWG labels (`utf-8`, `cp1251`, `koi8-r`, `ibm866`,
    /// `latin1`, ...), Python-style names (`koi8_r`, `utf_16_le`) and `utf-32le` / `utf-32be`.
    pub fn from_label(label: &str) -> Result<Self> {
        let norm = label.trim().to_ascii_lowercase().replace('_', "-");
        let by_ours = match norm.as_str() {
            "utf-32" | "utf32" | "utf-32le" | "utf-32-le" | "utf32le" => Some(Self::Utf32Le),
            "utf-32be" | "utf-32-be" | "utf32be" => Some(Self::Utf32Be),
            "utf-16-le" | "utf16le" | "utf16" => Some(Self::Utf16Le),
            "utf-16-be" | "utf16be" => Some(Self::Utf16Be),
            "utf8" | "utf-8-sig" | "ascii" | "us-ascii" => Some(Self::Utf8),
            _ => None,
        };
        if let Some(e) = by_ours {
            return Ok(e);
        }
        let rs = Encoding::for_label(norm.as_bytes())
            .ok_or_else(|| Error::UnknownEncoding(label.trim().to_string()))?;
        Ok(Self::from_rs(rs))
    }

    fn from_rs(rs: &'static Encoding) -> Self {
        if rs == encoding_rs::UTF_8 {
            Self::Utf8
        } else if rs == encoding_rs::UTF_16LE {
            Self::Utf16Le
        } else if rs == encoding_rs::UTF_16BE {
            Self::Utf16Be
        } else {
            Self::Legacy(rs)
        }
    }

    /// The encoding_rs encoding (UTF-32 has none and maps to UTF-8; it is decoded by sheen).
    pub(crate) fn rs(self) -> &'static Encoding {
        match self {
            Self::Utf8 | Self::Utf32Le | Self::Utf32Be => encoding_rs::UTF_8,
            Self::Utf16Le => encoding_rs::UTF_16LE,
            Self::Utf16Be => encoding_rs::UTF_16BE,
            Self::Legacy(e) => e,
        }
    }

    /// Canonical lower-case name, accepted back by [`TextEncoding::from_label`] and `--from`.
    pub fn name(self) -> String {
        match self {
            Self::Utf8 => "utf-8".into(),
            Self::Utf16Le => "utf-16le".into(),
            Self::Utf16Be => "utf-16be".into(),
            Self::Utf32Le => "utf-32le".into(),
            Self::Utf32Be => "utf-32be".into(),
            Self::Legacy(e) => e.name().to_ascii_lowercase(),
        }
    }

    /// Bytes per code unit: 1, 2 or 4.
    pub fn unit(self) -> usize {
        match self {
            Self::Utf16Le | Self::Utf16Be => 2,
            Self::Utf32Le | Self::Utf32Be => 4,
            _ => 1,
        }
    }

    fn little_endian(self) -> bool {
        matches!(self, Self::Utf16Le | Self::Utf32Le)
    }

    /// `true` for UTF-8, UTF-16 and UTF-32.
    pub fn is_unicode(self) -> bool {
        !matches!(self, Self::Legacy(_))
    }
}

impl Serialize for TextEncoding {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.name())
    }
}

/// A byte order mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Bom {
    /// EF BB BF
    #[serde(rename = "utf-8")]
    Utf8,
    /// FF FE
    #[serde(rename = "utf-16le")]
    Utf16Le,
    /// FE FF
    #[serde(rename = "utf-16be")]
    Utf16Be,
    /// FF FE 00 00
    #[serde(rename = "utf-32le")]
    Utf32Le,
    /// 00 00 FE FF
    #[serde(rename = "utf-32be")]
    Utf32Be,
}

impl Bom {
    /// The BOM at the start of `b`, if any.
    pub fn detect(b: &[u8]) -> Option<Self> {
        match b {
            [0xff, 0xfe, 0, 0, ..] => Some(Self::Utf32Le),
            [0, 0, 0xfe, 0xff, ..] => Some(Self::Utf32Be),
            [0xef, 0xbb, 0xbf, ..] => Some(Self::Utf8),
            [0xff, 0xfe, ..] => Some(Self::Utf16Le),
            [0xfe, 0xff, ..] => Some(Self::Utf16Be),
            _ => None,
        }
    }

    /// The encoding this BOM announces.
    pub fn encoding(self) -> TextEncoding {
        match self {
            Self::Utf8 => TextEncoding::Utf8,
            Self::Utf16Le => TextEncoding::Utf16Le,
            Self::Utf16Be => TextEncoding::Utf16Be,
            Self::Utf32Le => TextEncoding::Utf32Le,
            Self::Utf32Be => TextEncoding::Utf32Be,
        }
    }

    /// Name for reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::Utf32Le => "UTF-32 LE",
            Self::Utf32Be => "UTF-32 BE",
        }
    }
}

/// Options for [`scan`].
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Bytes to look at, unless `full`.
    pub sample: u64,
    /// Look at every byte.
    pub full: bool,
    /// Use this encoding instead of detecting one (`--from`); the bytes are still checked.
    pub forced: Option<TextEncoding>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            sample: DEFAULT_SAMPLE,
            full: false,
            forced: None,
        }
    }
}

/// What [`scan`] found out about a text file.
#[derive(Debug, Clone, Serialize)]
pub struct TextScan {
    /// Size on disk (compressed size for compressed files).
    pub size: u64,
    /// How the file is compressed.
    pub compression: Compression,
    /// Bytes looked at (decompressed bytes for compressed files).
    pub scanned: u64,
    /// Every byte was looked at.
    pub full: bool,
    /// Byte order mark at the start.
    pub bom: Option<Bom>,
    /// The encoding to decode the file with.
    pub encoding: TextEncoding,
    /// `false` when the encoding is a guess (no BOM for UTF-16, or a code page).
    pub sure: bool,
    /// `true` when `--from` chose the encoding.
    pub forced: bool,
    /// Invalid UTF-8 sequences in the scanned bytes (only counted for UTF-8 text).
    pub invalid: u64,
    /// Offset of the first invalid sequence (in decompressed bytes).
    pub first_invalid: Option<u64>,
    /// Bytes around the first invalid sequence, escaped.
    pub invalid_context: Option<String>,
    /// Bytes ≥ 0x80.
    pub non_ascii: u64,
    /// Valid non-ASCII UTF-8 characters.
    pub multibyte: u64,
    /// NUL bytes (for 8-bit text, a sign of binary junk).
    pub nul: u64,
    /// LF line ends (also those in CRLF).
    pub lf: u64,
    /// CRLF line ends.
    pub crlf: u64,
    /// CR characters (also those in CRLF).
    pub cr: u64,
    /// The start of the file, decoded (at most 256 KiB of text, BOM removed).
    #[serde(skip)]
    pub head: String,
    /// The decoded head is the whole file.
    #[serde(skip)]
    pub head_is_all: bool,
    /// The last byte scanned ends a line.
    #[serde(skip)]
    pub ends_with_eol: bool,
}

impl TextScan {
    fn new(size: u64, compression: Compression, forced: bool) -> Self {
        Self {
            size,
            compression,
            scanned: 0,
            full: false,
            bom: None,
            encoding: TextEncoding::Utf8,
            sure: true,
            forced,
            invalid: 0,
            first_invalid: None,
            invalid_context: None,
            non_ascii: 0,
            multibyte: 0,
            nul: 0,
            lf: 0,
            crlf: 0,
            cr: 0,
            head: String::new(),
            head_is_all: false,
            ends_with_eol: false,
        }
    }

    /// Only ASCII bytes and no BOM.
    pub fn is_ascii(&self) -> bool {
        self.encoding == TextEncoding::Utf8 && self.non_ascii == 0 && self.bom.is_none()
    }

    /// Valid UTF-8 (or ASCII), with or without BOM: usable as is.
    pub fn is_clean_utf8(&self) -> bool {
        self.encoding == TextEncoding::Utf8 && self.invalid == 0
    }

    /// Encoding for reports, e.g. `UTF-8 with 3 invalid byte sequences` or
    /// `windows-1251 (best guess)`.
    pub fn label(&self) -> String {
        let mut s = match self.encoding {
            _ if self.is_ascii() => "ASCII (so also valid UTF-8)".to_string(),
            TextEncoding::Utf8 if self.bom == Some(Bom::Utf8) => "UTF-8 with BOM".into(),
            TextEncoding::Utf8 => "UTF-8".into(),
            TextEncoding::Utf16Le => "UTF-16 LE".into(),
            TextEncoding::Utf16Be => "UTF-16 BE".into(),
            TextEncoding::Utf32Le => "UTF-32 LE".into(),
            TextEncoding::Utf32Be => "UTF-32 BE".into(),
            TextEncoding::Legacy(e) => e.name().to_string(),
        };
        if self.encoding == TextEncoding::Utf8 && self.invalid > 0 {
            let n = self.invalid;
            s += &format!(
                " with {} invalid byte sequence{}",
                crate::fmt::thousands(n),
                if n == 1 { "" } else { "s" }
            );
        }
        if self.forced {
            s += " (from --from)";
        } else if !self.sure {
            s += " (best guess)";
        }
        s
    }

    /// `CRLF`, `LF`, `CR`, `none`, or `mixed CRLF/LF`.
    pub fn line_endings(&self) -> String {
        let lf_only = self.lf.saturating_sub(self.crlf);
        let cr_only = self.cr.saturating_sub(self.crlf);
        let kinds: Vec<&str> = [("CRLF", self.crlf), ("LF", lf_only), ("CR", cr_only)]
            .into_iter()
            .filter(|&(_, n)| n > 0)
            .map(|(k, _)| k)
            .collect();
        match kinds.as_slice() {
            [] => "none".into(),
            [one] => (*one).into(),
            many => format!("mixed {}", many.join("/")),
        }
    }

    /// Lines in the file: exact after a full scan, otherwise estimated from the sample
    /// (plain files only; `None` for compressed files that weren't read to the end).
    /// Returns `(lines, estimated)`.
    pub fn lines(&self) -> Option<(u64, bool)> {
        let ends = if self.lf > 0 { self.lf } else { self.cr };
        if self.full {
            let unterminated = u64::from(self.scanned > 0 && !self.ends_with_eol);
            return Some((ends + unterminated, false));
        }
        if self.compression.is_compressed() || self.scanned == 0 {
            return None;
        }
        let est = (ends as f64 * self.size as f64 / self.scanned as f64).round() as u64;
        Some((est, true))
    }
}

/// Scans the text file at `path`.
pub fn scan(path: &Path, opts: &ScanOptions) -> Result<TextScan> {
    let mut opened = compress::open(path)?;
    let sample = opts.sample.max(1);
    let mut st = TextScan::new(opened.size, opened.compression, opts.forced.is_some());
    let mut sc = Scanner::new(opts.forced);
    let spots = !opts.full
        && !st.compression.is_compressed()
        && st.size > sample
        // Archive members are read from the start only.
        && crate::container::split(path).is_none();
    if spots {
        drop(opened);
        let mut f = File::open(path).map_err(|e| Error::io(path, e))?;
        let head = (sample / 2) as usize;
        let mut buf = vec![0; head];
        let n = read_full(&mut f, &mut buf).map_err(|e| Error::io(path, e))?;
        buf.truncate(n);
        sc.block(&mut st, 0, &buf, false);
        let piece = ((sample - head as u64) / 8) as usize;
        let unit = sc.wide.map_or(1, TextEncoding::unit) as u64;
        for k in 1..=8u64 {
            let mut pos = head as u64 + (st.size - head as u64 - piece as u64) * k / 8;
            pos -= pos % unit;
            f.seek(SeekFrom::Start(pos))
                .map_err(|e| Error::io(path, e))?;
            let mut buf = vec![0; piece];
            let n = read_full(&mut f, &mut buf).map_err(|e| Error::io(path, e))?;
            buf.truncate(n);
            sc.block(&mut st, pos, &buf, false);
        }
    } else {
        let limit = if opts.full { u64::MAX } else { sample };
        let mut off = 0u64;
        let mut buf = vec![0; 4 << 20];
        while off < limit {
            let want = (limit - off).min(buf.len() as u64) as usize;
            let n =
                read_full(&mut *opened.reader, &mut buf[..want]).map_err(|e| Error::io(path, e))?;
            if n == 0 {
                break;
            }
            sc.block(&mut st, off, &buf[..n], off > 0);
            off += n as u64;
            if n < want {
                break;
            }
        }
        st.full = opts.full
            || (!st.compression.is_compressed() && st.size <= sample)
            || (st.compression.is_compressed() && st.scanned < sample);
    }
    sc.finish(&mut st);
    Ok(st)
}

/// Scans text that is already in memory: the start of a stream, or (`complete`) all of it.
pub fn scan_bytes(b: &[u8], complete: bool, forced: Option<TextEncoding>) -> TextScan {
    let mut st = TextScan::new(b.len() as u64, Compression::None, forced.is_some());
    let mut sc = Scanner::new(forced);
    sc.block(&mut st, 0, b, false);
    st.full = complete;
    sc.finish(&mut st);
    st
}

struct Scanner {
    forced: Option<TextEncoding>,
    wide: Option<TextEncoding>,
    head_raw: Vec<u8>,
    keep: Vec<u8>,
    carry: Vec<u8>,
    carry_base: u64,
    prev_cr: bool,
}

impl Scanner {
    fn new(forced: Option<TextEncoding>) -> Self {
        let wide = forced.filter(|e| e.unit() > 1);
        Self {
            forced,
            wide,
            head_raw: Vec::new(),
            keep: Vec::new(),
            carry: Vec::new(),
            carry_base: 0,
            prev_cr: false,
        }
    }

    fn block(&mut self, st: &mut TextScan, off: u64, b: &[u8], follows: bool) {
        if b.is_empty() {
            return;
        }
        if off == 0 {
            self.head_raw = b[..b.len().min(1 << 20)].to_vec();
            st.bom = Bom::detect(b);
            if self.forced.is_none() {
                if let Some(bom) = st.bom.filter(|&m| m != Bom::Utf8) {
                    self.wide = Some(bom.encoding());
                } else if st.bom.is_none() {
                    self.wide = utf16_by_nul_parity(&b[..b.len().min(4096)]);
                }
            }
        }
        st.scanned += b.len() as u64;
        st.non_ascii += b.iter().filter(|&&c| c >= 0x80).count() as u64;
        st.nul += memchr::memchr_iter(0, b).count() as u64;
        if self.keep.len() < 2 << 20 {
            self.keep.extend_from_slice(&b[..b.len().min(256 << 10)]);
        }
        let unit = self.wide.map_or(1, TextEncoding::unit);
        st.ends_with_eol = b.len() >= unit && {
            let last = &b[b.len() - unit..];
            let nl = |c: u8| c == b'\n' || c == b'\r';
            match (unit, self.wide.is_some_and(TextEncoding::little_endian)) {
                (1, _) => nl(last[0]),
                (_, true) => nl(last[0]) && last[1..].iter().all(|&z| z == 0),
                (_, false) => nl(last[unit - 1]) && last[..unit - 1].iter().all(|&z| z == 0),
            }
        };
        match self.wide {
            Some(w) => count_eol_wide(st, b, w),
            None => {
                st.lf += memchr::memchr_iter(b'\n', b).count() as u64;
                st.cr += memchr::memchr_iter(b'\r', b).count() as u64;
                st.crlf += memchr::memmem::find_iter(b, b"\r\n").count() as u64;
                if follows && self.prev_cr && b[0] == b'\n' {
                    st.crlf += 1;
                }
                self.prev_cr = b.last() == Some(&b'\r');
            }
        }
        if self.wide.is_some()
            || self
                .forced
                .is_some_and(|e| !matches!(e, TextEncoding::Utf8))
        {
            return;
        }
        let (data, base) = if follows {
            let mut d = std::mem::take(&mut self.carry);
            d.extend_from_slice(b);
            (d, self.carry_base)
        } else {
            // A spot in the middle of the file may start inside a character.
            let skip = if off > 0 {
                b.iter()
                    .take(3)
                    .take_while(|&&c| (0x80..0xc0).contains(&c))
                    .count()
            } else {
                0
            };
            (b[skip..].to_vec(), off + skip as u64)
        };
        let cut = utf8_cut(&data);
        validate_utf8(&data[..cut], base, st);
        self.carry = data[cut..].to_vec();
        self.carry_base = base + cut as u64;
    }

    fn finish(self, st: &mut TextScan) {
        if !self.carry.is_empty() && st.full && self.wide.is_none() {
            validate_utf8(&self.carry, self.carry_base, st);
        }
        let (enc, sure) = if let Some(f) = self.forced {
            (f, true)
        } else if let Some(w) = self.wide {
            (w, st.bom.is_some())
        } else if st.invalid == 0 || st.multibyte >= 10 * st.invalid {
            (TextEncoding::Utf8, true)
        } else {
            (guess_legacy(&self.keep), false)
        };
        st.encoding = enc;
        st.sure = sure;
        let (mut text, _) = decode::decode_all(enc, &self.head_raw);
        if text.starts_with('\u{FEFF}') {
            text.remove(0);
        }
        st.head_is_all = st.full && st.scanned == self.head_raw.len() as u64;
        if text.len() > 256 << 10 {
            let mut end = 256 << 10;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            st.head_is_all = false;
        }
        st.head = text;
    }
}

/// UTF-16 without BOM: in mostly-ASCII text every other byte is 0. More zeros at odd offsets
/// means little endian.
fn utf16_by_nul_parity(b: &[u8]) -> Option<TextEncoding> {
    let zeros = b.iter().filter(|&&c| c == 0).count();
    if b.len() < 4 || zeros <= b.len() / 4 {
        return None;
    }
    let odd = b.iter().skip(1).step_by(2).filter(|&&c| c == 0).count();
    let even = zeros - odd;
    Some(if odd > even {
        TextEncoding::Utf16Le
    } else {
        TextEncoding::Utf16Be
    })
}

fn count_eol_wide(st: &mut TextScan, b: &[u8], enc: TextEncoding) {
    let unit = enc.unit();
    let le = enc.little_endian();
    let mut prev_cr = false;
    for u in b.chunks_exact(unit) {
        let v = match (unit, le) {
            (2, true) => u32::from(u16::from_le_bytes([u[0], u[1]])),
            (2, false) => u32::from(u16::from_be_bytes([u[0], u[1]])),
            (_, true) => u32::from_le_bytes([u[0], u[1], u[2], u[3]]),
            (_, false) => u32::from_be_bytes([u[0], u[1], u[2], u[3]]),
        };
        match v {
            0x0a => {
                st.lf += 1;
                if prev_cr {
                    st.crlf += 1;
                }
            }
            0x0d => st.cr += 1,
            _ => {}
        }
        prev_cr = v == 0x0d;
    }
}

/// Length of `b` without a trailing, incomplete UTF-8 sequence (it continues in the next block).
fn utf8_cut(b: &[u8]) -> usize {
    for back in 1..=b.len().min(4) {
        let c = b[b.len() - back];
        if c < 0x80 {
            return b.len();
        }
        if c >= 0xc0 {
            let need = if c < 0xe0 {
                2
            } else if c < 0xf0 {
                3
            } else {
                4
            };
            return if back < need { b.len() - back } else { b.len() };
        }
    }
    b.len()
}

fn validate_utf8(data: &[u8], base: u64, st: &mut TextScan) {
    // The fast check always reads to the end, so it runs only once: in a code page nearly
    // every letter is invalid, and one such check for each would take minutes.
    if simdutf8::basic::from_utf8(data).is_ok() {
        st.multibyte += count_leads(data);
        return;
    }
    let mut pos = 0;
    while pos < data.len() {
        let rest = &data[pos..];
        // Stops at the first invalid sequence.
        let Err(e) = simdutf8::compat::from_utf8(rest) else {
            st.multibyte += count_leads(rest);
            return;
        };
        let valid = e.valid_up_to();
        st.multibyte += count_leads(&rest[..valid]);
        let bad_at = pos + valid;
        let bad_len = e.error_len().unwrap_or(rest.len() - valid);
        if st.first_invalid.is_none() {
            st.first_invalid = Some(base + bad_at as u64);
            let from = bad_at.saturating_sub(24);
            let to = (bad_at + 24).min(data.len());
            st.invalid_context = Some(escape_bytes(&data[from..to]));
        }
        st.invalid += 1;
        pos = bad_at + bad_len;
    }
}

fn count_leads(b: &[u8]) -> u64 {
    b.iter().filter(|&&c| c >= 0xc0).count() as u64
}

/// Printable ASCII as is, everything else as `\xNN` (and `\t`, `\r`, `\n`).
pub fn escape_bytes(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for &c in b {
        match c {
            b'\t' => s.push_str("\\t"),
            b'\r' => s.push_str("\\r"),
            b'\n' => s.push_str("\\n"),
            b'\\' => s.push_str("\\\\"),
            0x20..=0x7e => s.push(c as char),
            _ => s.push_str(&format!("\\x{c:02x}")),
        }
    }
    s
}

fn guess_legacy(raw: &[u8]) -> TextEncoding {
    let mut d = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
    d.feed(raw, true);
    let e = d.guess(None, chardetng::Utf8Detection::Deny);
    TextEncoding::from_rs(e)
}

/// Encodes text in a Unicode encoding (UTF-8, UTF-16, UTF-32), without BOM. For tests.
#[doc(hidden)]
pub fn encode_for_tests(enc: TextEncoding, text: &str) -> Vec<u8> {
    match enc {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf16Le => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        TextEncoding::Utf16Be => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        TextEncoding::Utf32Le => text
            .chars()
            .flat_map(|c| (c as u32).to_le_bytes())
            .collect(),
        TextEncoding::Utf32Be => text
            .chars()
            .flat_map(|c| (c as u32).to_be_bytes())
            .collect(),
        TextEncoding::Legacy(e) => e.encode(text).0.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_bytes(b: &[u8], opts: &ScanOptions) -> TextScan {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.txt");
        std::fs::write(&p, b).unwrap();
        scan(&p, opts).unwrap()
    }

    fn s(b: &[u8]) -> TextScan {
        scan_bytes(b, &ScanOptions::default())
    }

    const RU: &str = "Иванов Иван Иванович,Москва,улица Ленина 5\n\
                      Петров Пётр Сергеевич,Санкт-Петербург,Невский проспект 10\n\
                      Сидорова Анна Павловна,Казань,улица Баумана 7\n";

    #[test]
    fn ascii() {
        let t = s(b"a,b\r\n1,2\r\n");
        assert!(t.is_ascii());
        assert_eq!(t.label(), "ASCII (so also valid UTF-8)");
        assert_eq!(t.line_endings(), "CRLF");
        assert!(t.full);
    }

    #[test]
    fn utf8_and_bom() {
        let t = s(RU.as_bytes());
        assert_eq!(t.label(), "UTF-8");
        assert_eq!(t.line_endings(), "LF");
        let t = s(&[b"\xef\xbb\xbf", RU.as_bytes()].concat());
        assert_eq!(t.label(), "UTF-8 with BOM");
        assert!(!t.head.starts_with('\u{FEFF}'));
        assert!(t.head.starts_with("Иванов"));
    }

    #[test]
    fn broken_utf8_is_still_utf8() {
        let mut b = RU.repeat(5).into_bytes();
        b.insert(30, 0xff);
        b.insert(200, 0xc3);
        let t = s(&b);
        assert_eq!(t.encoding, TextEncoding::Utf8);
        assert_eq!(t.invalid, 2);
        assert_eq!(t.first_invalid, Some(30));
        assert!(t.invalid_context.as_deref().unwrap().contains("\\xff"));
        assert_eq!(t.label(), "UTF-8 with 2 invalid byte sequences");
    }

    #[test]
    fn utf16_with_and_without_bom() {
        for (enc, bom) in [
            (TextEncoding::Utf16Le, &b"\xff\xfe"[..]),
            (TextEncoding::Utf16Be, &b"\xfe\xff"[..]),
        ] {
            let body = encode_for_tests(enc, "id,name\r\n1,Олена\r\n2,bob\r\n");
            let t = s(&[bom, &body].concat());
            assert_eq!((t.encoding, t.sure), (enc, true));
            assert_eq!(t.line_endings(), "CRLF");
            assert!(t.head.starts_with("id,name"));
            let t = s(&body);
            assert_eq!((t.encoding, t.sure), (enc, false));
            assert_eq!(t.lf, 3);
        }
    }

    #[test]
    fn utf32_bom() {
        let body = encode_for_tests(TextEncoding::Utf32Le, "a\nб\n");
        let t = s(&[&b"\xff\xfe\x00\x00"[..], &body].concat());
        assert_eq!(t.encoding, TextEncoding::Utf32Le);
        assert_eq!(t.head, "a\nб\n");
        assert_eq!(t.lf, 2);
    }

    #[test]
    fn cp1251_and_koi8() {
        let text = RU.repeat(20);
        let cp = TextEncoding::from_label("cp1251").unwrap();
        let t = s(&encode_for_tests(cp, &text));
        assert_eq!(t.encoding, cp);
        assert!(!t.sure);
        assert!(t.head.starts_with("Иванов"));
        let koi = TextEncoding::from_label("koi8-r").unwrap();
        let t = s(&encode_for_tests(koi, &text));
        assert!(
            t.encoding.name().starts_with("koi8"),
            "{}",
            t.encoding.name()
        );
    }

    #[test]
    fn forced_encoding() {
        let cp = TextEncoding::from_label("windows-1251").unwrap();
        let t = scan_bytes(
            &encode_for_tests(cp, RU),
            &ScanOptions {
                forced: Some(cp),
                ..Default::default()
            },
        );
        assert_eq!(t.encoding, cp);
        assert!(t.label().ends_with("(from --from)"));
        assert_eq!(t.invalid, 0);
    }

    #[test]
    fn big_file_is_sampled_and_bad_bytes_found_in_spots() {
        let mut b = "abcdefghij\n".repeat(20_000).into_bytes();
        let mid = b.len() * 3 / 4;
        b[mid] = 0xff;
        let opts = ScanOptions {
            sample: 64 << 10,
            ..Default::default()
        };
        let t = scan_bytes(&b, &opts);
        assert!(!t.full);
        assert!(t.scanned <= 64 << 10);
        let (n, est) = t.lines().unwrap();
        assert!(est);
        assert!((19_000..=21_000).contains(&n), "{n}");
        let t = scan_bytes(&b, &ScanOptions { full: true, ..opts });
        assert!(t.full);
        assert_eq!(t.invalid, 1);
        assert_eq!(t.first_invalid, Some(mid as u64));
        assert_eq!(t.lines(), Some((20_000, false)));
    }

    #[test]
    fn character_split_across_read_blocks() {
        // 4 MiB read blocks: put a 2-byte character right on the boundary.
        let mut b = vec![b'a'; (4 << 20) - 1];
        b.extend_from_slice("ё\n".as_bytes());
        let t = scan_bytes(
            &b,
            &ScanOptions {
                full: true,
                ..Default::default()
            },
        );
        assert_eq!(t.invalid, 0);
        assert_eq!(t.multibyte, 1);
    }

    #[test]
    fn incomplete_sequence_at_the_end_counts_after_a_full_read() {
        let t = s(b"abc\xd0");
        assert_eq!(t.invalid, 1);
    }

    #[test]
    fn mixed_line_endings() {
        assert_eq!(s(b"a\r\nb\nc\rd").line_endings(), "mixed CRLF/LF/CR");
        assert_eq!(s(b"abc").line_endings(), "none");
    }

    #[test]
    fn labels() {
        assert_eq!(
            TextEncoding::from_label("cp1251").unwrap().name(),
            "windows-1251"
        );
        assert_eq!(TextEncoding::from_label("KOI8_R").unwrap().name(), "koi8-r");
        assert_eq!(TextEncoding::from_label("cp866").unwrap().name(), "ibm866");
        assert_eq!(
            TextEncoding::from_label("utf-32").unwrap(),
            TextEncoding::Utf32Le
        );
        assert!(TextEncoding::from_label("klingon").is_err());
        for e in [
            "utf-8", "utf-16le", "utf-16be", "utf-32le", "utf-32be", "koi8-u",
        ] {
            let t = TextEncoding::from_label(e).unwrap();
            assert_eq!(TextEncoding::from_label(&t.name()).unwrap(), t);
        }
    }

    /// Millions of bytes that aren't UTF-8 once took minutes: each one started a new check of
    /// all that followed.
    #[test]
    fn big_code_page_files_are_quick() {
        let text = "1;Зоряна Коваль;Київ\n".repeat(100_000);
        let raw = TextEncoding::from_label("cp1251").unwrap();
        let raw = encode_for_tests(raw, &text);
        let t = std::time::Instant::now();
        let st = super::scan_bytes(&raw, true, None);
        assert_eq!(st.encoding.name(), "windows-1251");
        assert!(st.invalid > 300_000);
        assert!(t.elapsed().as_secs() < 20, "{:?}", t.elapsed());
    }
}
