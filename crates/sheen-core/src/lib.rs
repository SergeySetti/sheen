//! Input layer of `sheen`: path normalization, input expansion, decompression, encoding
//! detection, the `Source` / `Sink` traits, schema reconciliation and the progress sidecar.
//!
//! M0: only the shared error type exists. See `docs/PLAN.md` §3.

/// Errors shared by all sheen crates.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The feature exists in the interface but has no implementation yet.
    #[error("`{0}` is not implemented yet")]
    NotImplemented(&'static str),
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
}
