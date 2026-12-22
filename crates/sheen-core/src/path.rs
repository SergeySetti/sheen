//! Path normalization: local paths, UNC, `//server/share`, `smb://` and `file://` URLs.
//!
//! On Windows, `smb://` and `//server/share` become UNC paths (`\\server\share`). Linux and
//! macOS have no built-in SMB client, so there an `smb://` path is an error that names the
//! mount point to use instead. sheen has no SMB client of its own.

use std::path::PathBuf;

use crate::{Error, Result};

/// Turns a path as the user typed it into a path the OS can open.
///
/// Surrounding whitespace and quotes are dropped (paths pasted from Explorer come quoted).
pub fn normalize(raw: &str) -> Result<PathBuf> {
    let p = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    if p.is_empty() {
        return Err(Error::Path("empty path".into()));
    }
    let low = p.to_ascii_lowercase();
    if cfg!(windows) {
        Ok(PathBuf::from(normalize_windows(p, &low)))
    } else {
        normalize_unix(p, &low).map(PathBuf::from)
    }
}

fn normalize_windows(p: &str, low: &str) -> String {
    let unc = |rest: &str| format!(r"\\{}", rest.replace('/', "\\"));
    if low.starts_with("smb://") {
        unc(&p[6..])
    } else if low.starts_with("file:///") {
        p[8..].replace('/', "\\")
    } else if low.starts_with("file://") {
        unc(&p[7..])
    } else if p.starts_with("//") && !p.starts_with("///") {
        unc(&p[2..])
    } else {
        p.replace('/', "\\")
    }
}

fn normalize_unix(p: &str, low: &str) -> Result<String> {
    if low.starts_with("smb://") {
        return Err(no_smb(p, &p[6..]));
    }
    if let Some(rest) = low.strip_prefix("file://") {
        let rest_orig = &p[7..];
        if rest.starts_with('/') {
            return Ok(rest_orig.to_string());
        }
        if let Some(local) = rest.strip_prefix("localhost/") {
            return Ok(format!("/{}", &rest_orig[rest_orig.len() - local.len()..]));
        }
        return Err(no_smb(p, rest_orig));
    }
    Ok(p.to_string())
}

fn no_smb(raw: &str, host_share_path: &str) -> Error {
    let mut parts = host_share_path.splitn(3, '/');
    let _host = parts.next().unwrap_or_default();
    let share = parts.next().unwrap_or("share");
    let rest = parts.next().unwrap_or_default();
    let tail = if rest.is_empty() {
        String::new()
    } else {
        format!("/{rest}")
    };
    Error::Path(format!(
        "{raw}: sheen can't open network shares itself on this OS. Mount the share and use the \
         mounted path, e.g. /mnt/{share}{tail} (Linux) or /Volumes/{share}{tail} (macOS)"
    ))
}

/// A table name as a file name: characters Windows forbids become `_`.
pub fn safe_file_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if "<>:\"/\\|?*".contains(c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim_matches([' ', '.']).to_string();
    if s.is_empty() { "table".into() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> String {
        normalize(s).unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn strips_quotes_and_space() {
        let p = n("  \"data/a b.csv\"  ");
        assert!(p.ends_with("a b.csv"));
        assert!(!p.contains('"'));
    }

    #[test]
    fn empty_is_an_error() {
        assert!(normalize(" \"\" ").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_forms() {
        assert_eq!(n(r"\\nas\share\x.csv"), r"\\nas\share\x.csv");
        assert_eq!(n("//nas/share/x.csv"), r"\\nas\share\x.csv");
        assert_eq!(n("smb://nas/share/dir/x.csv"), r"\\nas\share\dir\x.csv");
        assert_eq!(n("SMB://nas/share/x"), r"\\nas\share\x");
        assert_eq!(n("file:///C:/data/x.csv"), r"C:\data\x.csv");
        assert_eq!(n("file://nas/share/x"), r"\\nas\share\x");
        assert_eq!(n("C:/data/x.csv"), r"C:\data\x.csv");
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_forms() {
        assert_eq!(n("/data/x.csv"), "/data/x.csv");
        assert_eq!(n("file:///home/u/x.csv"), "/home/u/x.csv");
        assert_eq!(n("file://localhost/home/u/x.csv"), "/home/u/x.csv");
        assert_eq!(n("//nas/share/x"), "//nas/share/x");
        let e = normalize("smb://nas/dumps/2024/x.csv")
            .unwrap_err()
            .to_string();
        assert!(e.contains("/mnt/dumps/2024/x.csv"), "{e}");
        assert!(e.contains("/Volumes/dumps/2024/x.csv"), "{e}");
        assert!(normalize("file://nas/share/x").is_err());
    }
}
