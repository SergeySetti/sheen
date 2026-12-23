//! Shared pieces for commands that read text files.

use std::path::{Path, PathBuf};

use anyhow::bail;
use sheen_core::compress::{self, Compression};
use sheen_core::container;
use sheen_core::dialect::{self, DialectOptions};
use sheen_core::encoding::{self, ScanOptions, TextEncoding};
use sheen_core::sniff::{self, FileKind, TextFormat};
use sheen_formats::convert::TextInput;
use sheen_formats::xlsx::SheetOptions;

use crate::cli::{Preamble, TextOpts};

/// Said of an archive that is not opened: inside another one, or an Office document.
pub(crate) const ARCHIVE: &str =
    "an archive inside an archive, or a document in zip form; unpack or export it first";

/// The kind of file at `path`, from its first (decompressed) bytes, and its compression.
pub(crate) fn probe(path: &Path) -> anyhow::Result<(FileKind, Compression)> {
    let (compression, head) = compress::peek(path, 512)?;
    if container::split(path).is_none() && !compression.is_compressed() {
        if container::is_workbook(path) {
            return Ok((FileKind::Xlsx, compression));
        }
        if container::is_ole(&head) {
            bail!(
                "{}: an old Office document (.xls) or one with a password; save it as .xlsx \
                 without a password first",
                crate::ui::show(path)
            );
        }
    }
    if container::is_archive(&head) {
        let ext = path.extension().unwrap_or_default().to_ascii_lowercase();
        if container::split(path).is_none() && (ext == "xlsx" || ext == "xlsm") {
            bail!(
                "{}: not a readable Excel workbook; it may be damaged or cut off",
                crate::ui::show(path)
            );
        }
        bail!("{}: {ARCHIVE}", crate::ui::show(path));
    }
    Ok((FileKind::detect(&head), compression))
}

/// Parquet and SQLite need random access: a compressed one must be unpacked first.
pub(crate) fn require_plain(path: &Path, kind: FileKind, c: Compression) -> anyhow::Result<()> {
    let in_archive = container::split(path).is_some();
    if c.is_compressed() || in_archive {
        let what = match kind {
            FileKind::Parquet => "Parquet file",
            FileKind::Sqlite => "SQLite database",
            FileKind::Xlsx => "Excel workbook",
            FileKind::Text => return Ok(()),
        };
        if in_archive {
            bail!(
                "{}: {what} inside an archive; unpack it first (it needs random access)",
                crate::ui::show(path)
            );
        }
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
        FileKind::Xlsx => bail!(
            "{}: Excel workbook; `{command}` works on text files",
            crate::ui::show(path)
        ),
    }
}

/// `--from`, parsed.
pub(crate) fn encoding(from: Option<&str>) -> anyhow::Result<Option<TextEncoding>> {
    Ok(from.map(TextEncoding::from_label).transpose()?)
}

/// The text file at `path` if it is a MySQL dump: `forced`, or by how it starts. `from`: its
/// encoding, else detected.
pub(crate) fn mysql_input(
    path: &Path,
    forced: bool,
    from: Option<&str>,
) -> anyhow::Result<Option<TextInput>> {
    let (_, start) = compress::peek(path, 64 << 10)?;
    let start = String::from_utf8_lossy(&start);
    if !forced && sniff::text_format(path, &start, false) != TextFormat::Mysql {
        return Ok(None);
    }
    let from = encoding(from)?;
    // Raw bytes of BLOB columns would mislead the detection, and most dumps say what they are.
    let encoding = match from {
        None if start.contains("SET NAMES utf8") => TextEncoding::Utf8,
        _ => {
            let opts = ScanOptions {
                forced: from,
                ..Default::default()
            };
            encoding::scan(path, &opts)?.encoding
        }
    };
    Ok(Some(TextInput {
        path: path.to_path_buf(),
        encoding,
        skip_lines: 0,
    }))
}

/// Where the table of a sheet starts, by the same options as for text: lines are rows.
pub(crate) fn sheet_options(t: &TextOpts, names: &[String]) -> SheetOptions {
    SheetOptions {
        skip_rows: t.skip_lines,
        header_row: t.header_line,
        no_header: t.no_header,
        no_preamble: t.preamble == Preamble::None,
        names: names.to_vec(),
        nulls: t.null.clone(),
    }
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

/// `dump.csv.gz` → `dump.parquet`, next to the input. A member of `a.zip` goes to
/// `a_parquet/`, with its folders.
pub(crate) fn parquet_target(path: &Path) -> PathBuf {
    if let Some((archive, _)) = container::split(path) {
        let name = archive.file_name().unwrap_or_default().to_string_lossy();
        let name = compress::strip_suffix(&name);
        let stem = Path::new(name).file_stem().unwrap_or_default();
        let dir = format!("{}_parquet", stem.to_string_lossy());
        return archive.with_file_name(dir).join(relative_target(path));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = Path::new(compress::strip_suffix(&name)).with_extension("parquet");
    path.with_file_name(base)
}

/// `dump.sql.gz` → the folder `dump_parquet`, next to the input: one file per table.
pub(crate) fn tables_target(path: &Path) -> PathBuf {
    let file = parquet_target(path);
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    file.with_file_name(format!("{stem}_parquet"))
}

/// The same as a path to put under a folder: the name, or a member's path in its archive.
pub(crate) fn relative_target(path: &Path) -> PathBuf {
    match container::split(path) {
        Some((_, member)) => {
            let rel = container::safe_relative(&member);
            let name = rel.file_name().unwrap_or_default().to_string_lossy();
            let name = Path::new(compress::strip_suffix(&name)).with_extension("parquet");
            rel.with_file_name(name)
        }
        None => PathBuf::from(parquet_target(path).file_name().unwrap_or_default()),
    }
}

/// `NAME` → `NAME.part`, written first and renamed when complete.
pub(crate) fn part_path(output: &Path) -> PathBuf {
    let mut s = output.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Are both paths one existing file? For an archive member, its archive counts.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    match (
        dunce::canonicalize(container::physical(a)),
        dunce::canonicalize(b),
    ) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// `dump.csv.gz` → `dump.utf8.csv`, next to the input (or its archive).
pub(crate) fn utf8_target(path: &Path) -> PathBuf {
    if let Some((archive, member)) = container::split(path) {
        let rel = container::safe_relative(&member);
        return utf8_target(&archive.with_file_name(rel.file_name().unwrap_or_default()));
    }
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
