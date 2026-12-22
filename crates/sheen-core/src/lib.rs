//! Input layer of `sheen`: path normalization, input expansion, archives, decompression, encoding
//! detection and decoding, text format and dialect sniffing. Later milestones add the
//! `Source` / `Sink` traits, schema reconciliation and the progress sidecar. See `docs/PLAN.md` §3.

pub mod compress;
pub mod container;
pub mod decode;
pub mod dialect;
pub mod encoding;
pub mod expand;
pub mod fmt;
pub mod path;
pub mod sniff;

use std::io;
use std::path::{Path, PathBuf};

/// Errors shared by all sheen crates.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The feature exists in the interface but has no implementation yet.
    #[error("`{0}` is not implemented yet")]
    NotImplemented(&'static str),

    /// An I/O error on a named file.
    #[error("{}: {source}", .path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },

    /// A path that sheen can't use, with the reason.
    #[error("{0}")]
    Path(String),

    /// A glob that matched no file.
    #[error("nothing matches {0}")]
    NoMatch(String),

    /// A path that doesn't exist.
    #[error("{}: no such file or folder", .0.display())]
    NotFound(PathBuf),

    /// An encoding name that sheen doesn't know.
    #[error("unknown encoding `{0}` (examples: utf-8, utf-16le, cp1251, koi8-r, cp866)")]
    UnknownEncoding(String),

    /// A file that is not what it should be (damaged, wrong format, ...).
    #[error("{}: {reason}", .path.display())]
    Invalid {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        reason: String,
    },

    /// A bad glob pattern.
    #[error("bad glob `{pattern}`: {reason}")]
    Glob {
        /// The pattern as given.
        pattern: String,
        /// Why it is bad.
        reason: String,
    },
}

impl Error {
    /// Wraps an I/O error with the path it happened on.
    pub fn io(path: impl AsRef<Path>, source: io::Error) -> Self {
        Self::Io {
            path: path.as_ref().to_path_buf(),
            source,
        }
    }
}

/// Result with [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_implemented_message() {
        let e = Error::NotImplemented("search");
        assert_eq!(e.to_string(), "`search` is not implemented yet");
    }

    #[test]
    fn io_message_names_the_path() {
        let e = Error::io("a/b.csv", io::Error::new(io::ErrorKind::NotFound, "gone"));
        assert!(e.to_string().contains("b.csv: gone"));
    }
}
