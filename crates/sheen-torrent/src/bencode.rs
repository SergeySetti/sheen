//! Bencode: integers `i5e`, strings `3:abc`, lists `l...e` and dictionaries `d...e`.

use crate::{Error, err};

/// Nesting allowed. Real torrents need about as much as their deepest folder.
const MAX_DEPTH: usize = 200;

#[derive(Debug)]
pub(crate) enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Value<'a>>),
    Dict(Vec<(&'a [u8], Value<'a>)>),
}

impl<'a> Value<'a> {
    /// The value under `key`; the last one if the key is repeated.
    pub(crate) fn get(&self, key: &[u8]) -> Option<&Self> {
        self.entries()
            .iter()
            .rev()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    }

    /// The entries of a dictionary (none for other values).
    pub(crate) fn entries(&self) -> &[(&'a [u8], Self)] {
        match self {
            Self::Dict(d) => d,
            _ => &[],
        }
    }

    pub(crate) fn is_dict(&self) -> bool {
        matches!(self, Self::Dict(_))
    }

    pub(crate) fn int(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub(crate) fn bytes(&self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub(crate) fn list(&self) -> Option<&[Self]> {
        match self {
            Self::List(l) => Some(l),
            _ => None,
        }
    }
}

struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
    /// Where the value of the outermost `info` key lies.
    info: (usize, usize),
}

/// Parses a torrent: the whole value, and the raw bytes of its `info` value, which the
/// info-hash is made of. Bytes after the value are ignored, as clients do.
pub(crate) fn parse_torrent(data: &[u8]) -> Result<(Value<'_>, &[u8]), Error> {
    let mut p = Parser {
        data,
        pos: 0,
        info: (0, 0),
    };
    let v = p.value(0)?;
    Ok((v, &data[p.info.0..p.info.1]))
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Result<u8, Error> {
        match self.data.get(self.pos) {
            Some(b) => Ok(*b),
            None => err("the data ends too early"),
        }
    }

    /// The bytes up to `end`, which is consumed too.
    fn until(&mut self, end: u8) -> Result<&'a str, Error> {
        let rest = &self.data[self.pos..];
        // Numbers are short: don't search the whole file for the end of a broken one.
        let Some(n) = rest.iter().take(24).position(|&b| b == end) else {
            return err(format!("bad number at byte {}", self.pos));
        };
        self.pos += n + 1;
        std::str::from_utf8(&rest[..n]).or_else(|_| err("bad number"))
    }

    fn string(&mut self) -> Result<&'a [u8], Error> {
        let at = self.pos;
        let len = self.until(b':')?;
        let end = len
            .parse::<usize>()
            .ok()
            .and_then(|n| self.pos.checked_add(n))
            .filter(|&e| e <= self.data.len());
        let Some(end) = end else {
            return err(format!("the string at byte {at} runs past the end"));
        };
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn value(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        if depth > MAX_DEPTH {
            return err("nested too deeply");
        }
        match self.peek()? {
            b'i' => {
                self.pos += 1;
                match self.until(b'e')?.parse() {
                    Ok(n) => Ok(Value::Int(n)),
                    Err(_) => err(format!("bad number before byte {}", self.pos)),
                }
            }
            b'l' => {
                self.pos += 1;
                let mut l = Vec::new();
                while self.peek()? != b'e' {
                    l.push(self.value(depth + 1)?);
                }
                self.pos += 1;
                Ok(Value::List(l))
            }
            b'd' => {
                self.pos += 1;
                let mut d = Vec::new();
                while self.peek()? != b'e' {
                    let k = self.string()?;
                    let start = self.pos;
                    let v = self.value(depth + 1)?;
                    if depth == 0 && k == b"info" {
                        self.info = (start, self.pos);
                    }
                    d.push((k, v));
                }
                self.pos += 1;
                Ok(Value::Dict(d))
            }
            b'0'..=b'9' => Ok(Value::Bytes(self.string()?)),
            b => err(format!("unexpected byte 0x{b:02x} at byte {}", self.pos)),
        }
    }
}
