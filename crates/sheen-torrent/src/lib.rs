//! Bencode parser and `.torrent` file listing (v1, v2 and hybrid), with info-hashes.
//! Has no dependency on the other sheen crates.

mod bencode;

use std::fmt;

use sha1::Sha1;
use sha2::{Digest, Sha256};

use bencode::Value;

/// Why a file is not a usable torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub(crate) String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a valid torrent: {}", self.0)
    }
}

impl std::error::Error for Error {}

fn err<T>(msg: impl Into<String>) -> Result<T, Error> {
    Err(Error(msg.into()))
}

/// One file of a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// Path with `/`, starting with the torrent's name.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// Padding, which only aligns the next file to a piece.
    pub padding: bool,
}

/// What a `.torrent` file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Torrent {
    /// The suggested name of the file or folder; empty if there is none.
    pub name: String,
    /// v1 info-hash (SHA-1 of the raw `info` bytes), for v1 and hybrid torrents.
    pub hash_v1: Option<String>,
    /// v2 info-hash (SHA-256 of the raw `info` bytes), for v2 and hybrid torrents.
    pub hash_v2: Option<String>,
    /// Tracker URLs, without duplicates.
    pub trackers: Vec<String>,
    /// All files, padding included.
    pub files: Vec<File>,
}

impl Torrent {
    /// Parses the bytes of a `.torrent` file. `fallback_name` is used when it holds no name.
    /// `decode(bytes, encoding)` turns names that are not UTF-8 into text, for the encoding
    /// the torrent claims; `None` if it can't.
    pub fn parse(
        data: &[u8],
        fallback_name: &str,
        decode: &dyn Fn(&[u8], &str) -> Option<String>,
    ) -> Result<Self, Error> {
        let (meta, raw_info) = bencode::parse_torrent(data)?;
        let claimed = meta
            .get(b"encoding")
            .and_then(Value::bytes)
            .map(lossy)
            .unwrap_or_default();
        let text = &|b: &[u8]| match std::str::from_utf8(b) {
            Ok(s) => s.to_string(),
            Err(_) => decode(b, &claimed).unwrap_or_else(|| lossy(b)),
        };
        let Some(info) = meta.get(b"info").filter(|i| i.is_dict()) else {
            return err("no info dictionary");
        };
        let name = info
            .get(b"name.utf-8")
            .or_else(|| info.get(b"name"))
            .and_then(Value::bytes)
            .map_or_else(|| fallback_name.to_string(), text);

        let has_v1 = info.get(b"files").is_some() || info.get(b"length").is_some();
        let tree = info
            .get(b"file tree")
            .filter(|t| t.is_dict() && info.get(b"meta version").and_then(Value::int) == Some(2));

        let mut files = Vec::new();
        if let Some(list) = info.get(b"files") {
            let Some(list) = list.list() else {
                return err("`files` is not a list");
            };
            for f in list {
                let parts = f
                    .get(b"path.utf-8")
                    .and_then(Value::list)
                    .filter(|p| !p.is_empty())
                    .or_else(|| f.get(b"path").and_then(Value::list))
                    .unwrap_or_default();
                let mut path = name.clone();
                for p in parts {
                    path.push('/');
                    path += &p.bytes().map(text).unwrap_or_default();
                }
                files.push(File {
                    path,
                    size: size(f)?,
                    padding: is_padding(f),
                });
            }
        } else if info.get(b"length").is_some() {
            files.push(File {
                path: name.clone(),
                size: size(info)?,
                padding: false,
            });
        } else if let Some(tree) = tree {
            walk(tree, &name, text, &mut files)?;
            // A single file: the tree has one entry, named like the torrent.
            if let [one] = &mut files[..]
                && one.path == format!("{name}/{name}")
            {
                one.path.clone_from(&name);
            }
        } else {
            return err("the info dictionary has no files, length or file tree");
        }

        Ok(Self {
            hash_v1: has_v1.then(|| hex(&Sha1::digest(raw_info))),
            hash_v2: tree.map(|_| hex(&Sha256::digest(raw_info))),
            trackers: trackers(&meta),
            name,
            files,
        })
    }

    /// The hash that names the torrent: v1 if it has one, else v2.
    pub fn info_hash(&self) -> &str {
        self.hash_v1
            .as_deref()
            .or(self.hash_v2.as_deref())
            .unwrap_or_default()
    }

    /// A magnet link with the hashes, the name and the trackers.
    pub fn magnet(&self) -> String {
        let mut xt = Vec::new();
        if let Some(h) = &self.hash_v1 {
            xt.push(format!("xt=urn:btih:{h}"));
        }
        if let Some(h) = &self.hash_v2 {
            // 12 20: multihash prefix for a 32-byte SHA-256.
            xt.push(format!("xt=urn:btmh:1220{h}"));
        }
        let mut s = format!("magnet:?{}", xt.join("&"));
        if !self.name.is_empty() {
            s += &format!("&dn={}", percent(&self.name));
        }
        for t in &self.trackers {
            s += &format!("&tr={}", percent(t));
        }
        s
    }
}

/// `1536` → `1.5 KiB`.
pub fn human_size(n: u64) -> String {
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    for unit in ["KiB", "MiB", "GiB", "TiB"] {
        if v < 1024.0 {
            return format!("{v:.1} {unit}");
        }
        v /= 1024.0;
    }
    format!("{v:.1} PiB")
}

/// Bytes as text: UTF-8, bad bytes replaced.
fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn size(f: &Value<'_>) -> Result<u64, Error> {
    match f.get(b"length") {
        None => Ok(0),
        Some(v) => match v.int().map(u64::try_from) {
            Some(Ok(n)) => Ok(n),
            _ => err("a file length is not a size"),
        },
    }
}

fn is_padding(f: &Value<'_>) -> bool {
    f.get(b"attr")
        .and_then(Value::bytes)
        .is_some_and(|a| a.contains(&b'p'))
}

/// Files of a v2 `file tree`: folders are dictionaries, and a file holds its facts under "".
fn walk(
    tree: &Value<'_>,
    prefix: &str,
    text: &dyn Fn(&[u8]) -> String,
    out: &mut Vec<File>,
) -> Result<(), Error> {
    for (name, node) in tree.entries() {
        if !node.is_dict() {
            continue;
        }
        let path = format!("{prefix}/{}", text(name));
        match node.get(b"").filter(|l| l.is_dict()) {
            Some(leaf) => out.push(File {
                path,
                size: size(leaf)?,
                padding: is_padding(leaf),
            }),
            None => walk(node, &path, text, out)?,
        }
    }
    Ok(())
}

fn trackers(meta: &Value<'_>) -> Vec<String> {
    let tiers = meta
        .get(b"announce-list")
        .and_then(Value::list)
        .unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for t in meta
        .get(b"announce")
        .into_iter()
        .chain(tiers.iter().flat_map(|t| t.list().unwrap_or_default()))
        .filter_map(Value::bytes)
        .filter(|t| !t.is_empty())
        .map(lossy)
    {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn percent(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(b: &[u8]) -> Result<Torrent, Error> {
        Torrent::parse(b, "x", &|_, _| None)
    }

    #[test]
    fn single_file_and_magnet() {
        let info = b"d6:lengthi1536e4:name5:a b.t12:piece lengthi1ee";
        let t = [b"d8:announce7:http://4:info".as_slice(), info, b"e"].concat();
        let t = parse(&t).unwrap();
        assert_eq!(t.files.len(), 1);
        assert_eq!((t.files[0].path.as_str(), t.files[0].size), ("a b.t", 1536));
        assert_eq!(t.info_hash(), hex(&Sha1::digest(info)));
        assert_eq!(
            t.magnet(),
            format!(
                "magnet:?xt=urn:btih:{}&dn=a%20b.t&tr=http%3A%2F%2F",
                t.info_hash()
            )
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(5 << 40), "5.0 TiB");
    }

    #[test]
    fn broken_input_is_an_error_not_a_panic() {
        let good: &[u8] = b"d4:infod5:filesld6:lengthi5e4:pathl1:a1:beed4:attr1:p6:lengthi3e4:pathl1:peee4:name1:nee";
        assert_eq!(parse(good).unwrap().files.len(), 2);
        for bad in [
            &b""[..],
            b"i5e",
            b"d4:infoi1ee",
            b"d4:infodee",
            b"d4:infod6:lengthi-1eee",
            b"99999999999999999999:x",
            b"5:abc",
            b"d1:a",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        // Deep nesting must not overflow the stack.
        assert!(parse(&b"l".repeat(1 << 20)).is_err());
        assert!(parse(&b"d0:".repeat(1 << 20)).is_err());
        // Random damage: any result, but no panic.
        let mut seed = 1u64;
        let mut rnd = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..50_000 {
            let mut b = good.to_vec();
            for _ in 0..=rnd(3) {
                let i = rnd(b.len());
                match rnd(3) {
                    0 => b[i] = b"dlie0123456789:-"[rnd(16)],
                    1 => b.truncate(i + 1),
                    _ => b.insert(i, rnd(256) as u8),
                }
            }
            let _ = parse(&b);
        }
    }
}
