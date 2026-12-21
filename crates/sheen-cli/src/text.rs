//! Shared pieces for commands that read text files.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::bail;
use sheen_core::compress::{self, Compression, read_full};
use sheen_core::dialect::{self, DialectOptions};
use sheen_core::encoding::TextEncoding;
use sheen_core::sniff::FileKind;

use crate::cli::{Preamble, TextOpts};

/// The kind of file at `path`, from its first (decompressed) bytes, and its compression.
pub(crate) fn probe(path: &Path) -> anyhow::Result<(FileKind, Compression)> {
    let mut o = compress::open(path)?;
    let mut magic = [0u8; 16];
    let n = read_full(&mut o.reader as &mut dyn Read, &mut magic)
        .map_err(|e| sheen_core::Error::io(path, e))?;
    Ok((FileKind::detect(&magic[..n]), o.compression))
}

/// Parquet and SQLite need random access: a compressed one must be unpacked first.
pub(crate) fn require_plain(path: &Path, kind: FileKind, c: Compression) -> anyhow::Result<()> {
    if c.is_compressed() {
        let what = match kind {
            FileKind::Parquet => "Parquet file",
            FileKind::Sqlite => "SQLite database",
            FileKind::Text => return Ok(()),
        };
        bail!(
            "{}: {} compressed with {}; unpack it first (it needs random access)",
            crate::ui::show(path),
            what,
            c.name()
        );
    }
    Ok(())
}

/// Fails unless `path` is a text file.
pub(crate) fn require_text(path: &Path, command: &'static str) -> anyhow::Result<()> {
    match probe(path)?.0 {
        FileKind::Text => Ok(()),
        FileKind::Parquet => bail!(
            "{}: Parquet file; `{command}` works on text files",
            crate::ui::show(path)
        ),
        FileKind::Sqlite => bail!(
            "{}: SQLite database; `{command}` works on text files",
            crate::ui::show(path)
        ),
    }
}

/// `--from`, parsed.
pub(crate) fn encoding(from: Option<&str>) -> anyhow::Result<Option<TextEncoding>> {
    Ok(from.map(TextEncoding::from_label).transpose()?)
}

/// The dialect overrides of `TextOpts`.
pub(crate) fn dialect_options(t: &TextOpts, tsv: bool) -> anyhow::Result<DialectOptions> {
    let delimiter =
        match t.delimiter.as_deref() {
            Some(d) => Some(dialect::parse_delimiter(d).ok_or_else(|| {
                anyhow::anyhow!("-d: one character expected (or '\\t'), got {d:?}")
            })?),
            None if tsv => Some(b'\t'),
            None => None,
        };
    Ok(DialectOptions {
        delimiter,
        skip_lines: t.skip_lines,
        header_line: t.header_line,
        no_header: t.no_header,
        comment: t.comment.clone(),
        no_preamble: t.preamble == Preamble::None,
    })
}

/// `dump.csv.gz` → `dump.parquet`, next to the input.
pub(crate) fn parquet_target(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = Path::new(compress::strip_suffix(&name)).with_extension("parquet");
    path.with_file_name(base)
}

/// `dump.csv.gz` → `dump.utf8.csv`, next to the input.
pub(crate) fn utf8_target(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = Path::new(compress::strip_suffix(&name));
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let new = match base.extension() {
        Some(ext) => format!("{stem}.utf8.{}", ext.to_string_lossy()),
        None => format!("{stem}.utf8"),
    };
    path.with_file_name(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        let p = Path::new("d/dump.csv.gz");
        assert_eq!(parquet_target(p), Path::new("d/dump.parquet"));
        assert_eq!(utf8_target(p), Path::new("d/dump.utf8.csv"));
        assert_eq!(utf8_target(Path::new("README")), Path::new("README.utf8"));
    }
}
