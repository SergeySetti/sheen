//! Input expansion: paths, folders and globs become a list of files.
//!
//! sheen expands globs itself, because PowerShell and cmd don't. Folders are walked
//! recursively. Duplicates are removed by canonical path (so `a.csv` and `./A.CSV` on a
//! case-insensitive file system count once). Files found under one folder or glob are put in
//! natural order (`part_2` before `part_10`); the order of the arguments is kept.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};

use crate::{Error, Result, path};

/// The result of [`expand`]: the files found, and one error for each argument that gave none.
#[derive(Debug, Default)]
pub struct Expanded {
    /// Files, in argument order, without duplicates.
    pub files: Vec<PathBuf>,
    /// Arguments that could not be used (missing file, glob without matches, bad path).
    pub errors: Vec<Error>,
}

/// Expands `args` (paths, folders, globs) into files. `filter` is the `--glob` option: a
/// pattern without a path separator matches the file name, otherwise the whole path.
pub fn expand(args: &[String], filter: Option<&str>) -> Result<Expanded> {
    let filter = filter.map(Filter::new).transpose()?;
    let mut out = Expanded::default();
    let mut seen = HashSet::new();
    for arg in args {
        match expand_one(arg) {
            Ok(files) => {
                for f in files {
                    if filter.as_ref().is_some_and(|m| !m.is_match(&f)) {
                        continue;
                    }
                    let key = std::fs::canonicalize(&f).unwrap_or_else(|_| f.clone());
                    if seen.insert(key) {
                        out.files.push(f);
                    }
                }
            }
            Err(e) => out.errors.push(e),
        }
    }
    Ok(out)
}

/// Reads a list of paths, one per line (`-l FILE` or stdin). Blank lines and lines that start
/// with `#` are skipped.
pub fn read_list(reader: impl BufRead) -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let t = line.trim();
        if !t.is_empty() && !t.starts_with('#') {
            out.push(t.to_string());
        }
    }
    Ok(out)
}

fn expand_one(arg: &str) -> Result<Vec<PathBuf>> {
    let p = path::normalize(arg)?;
    let meta = std::fs::metadata(&p);
    if let Ok(m) = &meta {
        if m.is_dir() {
            return Ok(walk(&p, None, None));
        }
        return Ok(vec![p]);
    }
    let s = p.to_string_lossy();
    if has_glob_meta(&s) {
        let files = expand_glob(&s)?;
        if files.is_empty() {
            return Err(Error::NoMatch(arg.trim().to_string()));
        }
        return Ok(files);
    }
    match meta {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::NotFound(p)),
        Err(e) => Err(Error::io(&p, e)),
        Ok(_) => unreachable!("handled above"),
    }
}

fn has_glob_meta(s: &str) -> bool {
    s.contains(['*', '?', '[', '{'])
}

fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

fn expand_glob(pattern: &str) -> Result<Vec<PathBuf>> {
    let meta_at = pattern.find(['*', '?', '[', '{']).unwrap_or(pattern.len());
    // The folder to walk: everything up to the last separator before the first meta char.
    let base_end = pattern[..meta_at].rfind(is_sep);
    let (base, rest) = match base_end {
        Some(0) => (pattern[..1].to_string(), &pattern[1..]),
        Some(i) => (pattern[..i].to_string(), &pattern[i + 1..]),
        None => (String::new(), pattern),
    };
    let depth = if rest.contains("**") {
        None
    } else {
        Some(rest.chars().filter(|&c| is_sep(c)).count() + 1)
    };
    let matcher = glob_matcher(rest)?;
    let root = if base.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(&base)
    };
    Ok(walk(&root, depth, Some(&matcher))
        .into_iter()
        .map(|f| {
            if base.is_empty() {
                // Show `x.csv`, not `./x.csv`, for a pattern without a folder.
                f.strip_prefix(".").map(Path::to_path_buf).unwrap_or(f)
            } else {
                f
            }
        })
        .collect())
}

fn glob_matcher(pattern: &str) -> Result<GlobMatcher> {
    let pat = if cfg!(windows) {
        pattern.replace('\\', "/")
    } else {
        pattern.to_string()
    };
    GlobBuilder::new(&pat)
        .literal_separator(true)
        .backslash_escape(!cfg!(windows))
        .case_insensitive(cfg!(any(windows, target_os = "macos")))
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| Error::Glob {
            pattern: pattern.to_string(),
            reason: e.kind().to_string(),
        })
}

/// All files under `root`, in natural order. With `matcher`, only those whose path relative to
/// `root` matches.
fn walk(root: &Path, max_depth: Option<usize>, matcher: Option<&GlobMatcher>) -> Vec<PathBuf> {
    let mut w = walkdir::WalkDir::new(root);
    if let Some(d) = max_depth {
        w = w.max_depth(d);
    }
    let mut files: Vec<PathBuf> = w
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| {
            matcher.is_none_or(|m| e.path().strip_prefix(root).is_ok_and(|rel| m.is_match(rel)))
        })
        .map(|e| e.into_path())
        .collect();
    files.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    files
}

struct Filter {
    matcher: GlobMatcher,
    whole_path: bool,
}

impl Filter {
    fn new(pattern: &str) -> Result<Self> {
        Ok(Self {
            matcher: glob_matcher(pattern)?,
            whole_path: pattern.contains(is_sep),
        })
    }

    fn is_match(&self, p: &Path) -> bool {
        if self.whole_path {
            self.matcher.is_match(p)
        } else {
            p.file_name().is_some_and(|n| self.matcher.is_match(n))
        }
    }
}

/// Natural order: runs of digits compare by value, the rest case-insensitively.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a, b);
    loop {
        match (a.is_empty(), b.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        let da = a.bytes().take_while(u8::is_ascii_digit).count();
        let db = b.bytes().take_while(u8::is_ascii_digit).count();
        let ord = if da > 0 && db > 0 {
            let (na, nb) = (
                a[..da].trim_start_matches('0'),
                b[..db].trim_start_matches('0'),
            );
            na.len().cmp(&nb.len()).then_with(|| na.cmp(nb))
        } else {
            let ca = a.chars().next().unwrap_or_default();
            let cb = b.chars().next().unwrap_or_default();
            ca.to_lowercase().cmp(cb.to_lowercase())
        };
        if ord != Ordering::Equal {
            return ord;
        }
        if da > 0 && db > 0 {
            a = &a[da..];
            b = &b[db..];
        } else {
            let la = a.chars().next().map_or(0, char::len_utf8);
            let lb = b.chars().next().map_or(0, char::len_utf8);
            a = &a[la..];
            b = &b[lb..];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn names(files: &[PathBuf]) -> Vec<String> {
        files
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for f in [
            "part_10.csv",
            "part_2.csv",
            "part_1.csv",
            "notes.txt",
            "sub/deep.csv",
            "sub/x.gz",
        ] {
            let p = d.path().join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        d
    }

    fn arg(d: &Path, rel: &str) -> String {
        d.join(rel).to_string_lossy().into_owned()
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["part_10", "Part_2", "part_1", "part_02b", "a"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a", "part_1", "Part_2", "part_02b", "part_10"]);
    }

    #[test]
    fn folder_is_walked_in_natural_order() {
        let d = tree();
        let e = expand(&[arg(d.path(), "")], None).unwrap();
        assert!(e.errors.is_empty());
        assert_eq!(
            names(&e.files),
            [
                "notes.txt",
                "part_1.csv",
                "part_2.csv",
                "part_10.csv",
                "deep.csv",
                "x.gz"
            ]
        );
    }

    #[test]
    fn glob_star_stays_in_one_folder() {
        let d = tree();
        let e = expand(&[arg(d.path(), "*.csv")], None).unwrap();
        assert_eq!(names(&e.files), ["part_1.csv", "part_2.csv", "part_10.csv"]);
    }

    #[test]
    fn glob_double_star_recurses() {
        let d = tree();
        let e = expand(&[arg(d.path(), "**/*.csv")], None).unwrap();
        assert_eq!(e.files.len(), 4);
        assert!(names(&e.files).contains(&"deep.csv".to_string()));
    }

    #[test]
    fn glob_in_sub_folder_part() {
        let d = tree();
        let e = expand(&[arg(d.path(), "s*/*.gz")], None).unwrap();
        assert_eq!(names(&e.files), ["x.gz"]);
    }

    #[test]
    fn duplicates_are_removed() {
        let d = tree();
        let a = arg(d.path(), "part_1.csv");
        let e = expand(&[a.clone(), arg(d.path(), "part_*.csv"), a], None).unwrap();
        assert_eq!(names(&e.files), ["part_1.csv", "part_2.csv", "part_10.csv"]);
    }

    #[test]
    fn filter_on_file_name() {
        let d = tree();
        let e = expand(&[arg(d.path(), "")], Some("*.gz")).unwrap();
        assert_eq!(names(&e.files), ["x.gz"]);
    }

    #[test]
    fn missing_file_and_empty_glob_are_errors_but_others_go_on() {
        let d = tree();
        let e = expand(
            &[
                arg(d.path(), "nope.csv"),
                arg(d.path(), "*.parquet"),
                arg(d.path(), "notes.txt"),
            ],
            None,
        )
        .unwrap();
        assert_eq!(names(&e.files), ["notes.txt"]);
        assert_eq!(e.errors.len(), 2);
        assert!(matches!(e.errors[0], Error::NotFound(_)));
        assert!(matches!(e.errors[1], Error::NoMatch(_)));
    }

    #[test]
    fn list_skips_blank_and_comment_lines() {
        let l = read_list(&b"a.csv\n\n  # note\n b.csv \r\n"[..]).unwrap();
        assert_eq!(l, ["a.csv", "b.csv"]);
    }
}
