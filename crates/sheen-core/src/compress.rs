//! Decompression by magic bytes (not by extension): gzip (also multi-member, as `pigz`
//! writes), zstd, bzip2 and xz. Input is streamed; nothing is unpacked to disk.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use crate::{Error, Result, container};

/// How a file is compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    /// Plain file.
    None,
    /// gzip, one member or several.
    Gzip,
    /// Zstandard, one frame or several.
    Zstd,
    /// bzip2, one stream or several.
    Bzip2,
    /// xz.
    Xz,
}

impl Compression {
    /// Detects the compression from the first bytes of a file.
    pub fn detect(magic: &[u8]) -> Self {
        match magic {
            [0x1f, 0x8b, ..] => Self::Gzip,
            [0x28, 0xb5, 0x2f, 0xfd, ..] => Self::Zstd,
            [b'B', b'Z', b'h', b'1'..=b'9', ..] => Self::Bzip2,
            [0xfd, b'7', b'z', b'X', b'Z', 0x00, ..] => Self::Xz,
            _ => Self::None,
        }
    }

    /// Short name, as shown in reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Gzip => "gzip",
            Self::Zstd => "zstd",
            Self::Bzip2 => "bzip2",
            Self::Xz => "xz",
        }
    }

    /// `true` unless the file is plain.
    pub fn is_compressed(self) -> bool {
        self != Self::None
    }
}

/// A file opened for reading, decompressed if it was compressed.
pub struct Opened {
    /// The (decompressed) bytes.
    pub reader: Box<dyn Read + Send>,
    /// How the file on disk is compressed.
    pub compression: Compression,
    /// Size on disk, in bytes.
    pub size: u64,
}

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened")
            .field("compression", &self.compression)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Opens `path`, a file or an archive member (`a.zip!/b.txt`); compressed files are decompressed on the fly.
pub fn open(path: &Path) -> Result<Opened> {
    open_counted(path, None)
}

/// Like [`open`], and adds every byte read from disk to `counter` (for progress on
/// compressed inputs, where the decompressed size is unknown).
pub fn open_counted(path: &Path, counter: Option<Arc<AtomicU64>>) -> Result<Opened> {
    let (inner, size): (Box<dyn Read + Send>, u64) = match container::split(path) {
        Some((archive, member)) => container::open(&archive, &member)?,
        None => {
            let file = File::open(path).map_err(|e| Error::io(path, e))?;
            let size = file.metadata().map_err(|e| Error::io(path, e))?.len();
            (Box::new(file), size)
        }
    };
    let (reader, compression) =
        wrap(Counting { inner, counter }).map_err(|e| Error::io(path, e))?;
    Ok(Opened {
        reader,
        compression,
        size,
    })
}

/// Size and time of change of the file at `path`; for an archive member its own size and the
/// time of the archive.
pub fn stat(path: &Path) -> (u64, Option<std::time::SystemTime>) {
    let (file, size) = match container::split(path) {
        Some((a, m)) => {
            let size = container::size(&a, &m);
            (a, Some(size))
        }
        None => (path.to_path_buf(), None),
    };
    match std::fs::metadata(&file) {
        Ok(m) => (size.unwrap_or(m.len()), m.modified().ok()),
        Err(_) => (0, None),
    }
}

/// The compression of the file at `path` and up to `want` of its first (decompressed) bytes.
pub fn peek(path: &Path, want: usize) -> Result<(Compression, Vec<u8>)> {
    if let Some(p) = container::peek(path, want) {
        return Ok(p);
    }
    let mut o = open(path)?;
    let mut buf = vec![0; want];
    let n = read_full(&mut o.reader, &mut buf).map_err(|e| Error::io(path, e))?;
    buf.truncate(n);
    Ok((o.compression, buf))
}

/// Decompresses `inner` if its first bytes say that it is compressed.
pub fn wrap<'a>(
    inner: impl Read + Send + 'a,
) -> std::io::Result<(Box<dyn Read + Send + 'a>, Compression)> {
    let mut buf = BufReader::with_capacity(1 << 20, inner);
    let compression = Compression::detect(buf.fill_buf()?);
    let reader: Box<dyn Read + Send + 'a> = match compression {
        Compression::None => Box::new(buf),
        Compression::Gzip => Box::new(flate2::bufread::MultiGzDecoder::new(buf)),
        Compression::Zstd => Box::new(zstd::stream::read::Decoder::with_buffer(buf)?),
        Compression::Bzip2 => Box::new(bzip2::bufread::MultiBzDecoder::new(buf)),
        Compression::Xz => Box::new(liblzma::bufread::XzDecoder::new_multi_decoder(buf)),
    };
    Ok((reader, compression))
}

struct Counting<R> {
    inner: R,
    counter: Option<Arc<AtomicU64>>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if let Some(c) = &self.counter {
            c.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(n)
    }
}

/// File name without a compression extension: `dump.csv.gz` → `dump.csv`.
pub fn strip_suffix(name: &str) -> &str {
    let low = name.to_ascii_lowercase();
    for ext in [".gz", ".gzip", ".zst", ".zstd", ".bz2", ".xz"] {
        if low.ends_with(ext) && low.len() > ext.len() {
            return &name[..name.len() - ext.len()];
        }
    }
    name
}

/// Reads until `buf` is full or the input ends; returns the bytes read.
pub fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const TEXT: &[u8] = b"id,name\n1,alice\n2,bob\n";

    fn roundtrip(bytes: &[u8], want: Compression) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.bin");
        std::fs::write(&p, bytes).unwrap();
        let mut o = open(&p).unwrap();
        assert_eq!(o.compression, want);
        let mut s = Vec::new();
        o.reader.read_to_end(&mut s).unwrap();
        assert_eq!(s, [TEXT, TEXT].concat());
    }

    fn gz(b: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(b).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn gzip_multi_member() {
        roundtrip(&[gz(TEXT), gz(TEXT)].concat(), Compression::Gzip);
    }

    #[test]
    fn zstd_multi_frame() {
        let f = zstd::encode_all(TEXT, 3).unwrap();
        roundtrip(&[f.clone(), f].concat(), Compression::Zstd);
    }

    #[test]
    fn bzip2_multi_stream() {
        let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        e.write_all(TEXT).unwrap();
        let f = e.finish().unwrap();
        roundtrip(&[f.clone(), f].concat(), Compression::Bzip2);
    }

    #[test]
    fn xz() {
        let mut e = liblzma::write::XzEncoder::new(Vec::new(), 6);
        e.write_all(&[TEXT, TEXT].concat()).unwrap();
        roundtrip(&e.finish().unwrap(), Compression::Xz);
    }

    #[test]
    fn plain() {
        roundtrip(&[TEXT, TEXT].concat(), Compression::None);
    }

    #[test]
    fn truncated_gzip_is_an_error_not_a_panic() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.gz");
        let mut g = gz(&TEXT.repeat(1000));
        g.truncate(g.len() / 2);
        std::fs::write(&p, g).unwrap();
        let mut o = open(&p).unwrap();
        let mut s = Vec::new();
        assert!(o.reader.read_to_end(&mut s).is_err());
    }

    #[test]
    fn suffixes() {
        assert_eq!(strip_suffix("dump.csv.gz"), "dump.csv");
        assert_eq!(strip_suffix("dump.CSV.ZST"), "dump.CSV");
        assert_eq!(strip_suffix("dump.csv"), "dump.csv");
        assert_eq!(strip_suffix(".gz"), ".gz");
    }
}
